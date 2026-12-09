//! Keeping one NT's model fresh (spec §7): an initial full read, a value
//! sweep (1 Hz), a structure check (every 10 s), an immediate sweep when the
//! NT sends a CC, and change events with a revision number. Read-only.

use crate::codec::MidiMessage;
use crate::model::{Change, Changes, EventLog, NtInfo, NtModel, Preset, Slot, Source, diff};
use crate::reader::{ReadError, Reader, ShapeCache};
use crate::session::{Health, Priority, Session};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, MissedTickBehavior, interval_at, sleep};
use tracing::{info, warn};

#[derive(Debug, Clone)]
pub struct TrackerConfig {
    pub sweep_interval: Duration,
    pub structure_interval: Duration,
    /// Wait after a CC before sweeping, so a burst gives one sweep.
    pub hint_delay: Duration,
    pub history: usize,
    /// Wait between attempts at the initial read.
    pub retry_delay: Duration,
}

impl Default for TrackerConfig {
    fn default() -> Self {
        TrackerConfig {
            sweep_interval: Duration::from_secs(1),
            structure_interval: Duration::from_secs(10),
            hint_delay: Duration::from_millis(20),
            history: 1000,
            retry_delay: Duration::from_secs(2),
        }
    }
}

type RefreshReply = oneshot::Sender<Result<u64, ReadError>>;

/// A handle to one NT's model. Cheap to clone.
#[derive(Clone)]
pub struct ModelHandle {
    model: watch::Receiver<Option<Arc<NtModel>>>,
    log: Arc<Mutex<EventLog>>,
    refresh: mpsc::UnboundedSender<RefreshReply>,
}

impl ModelHandle {
    /// The model as last observed; `None` until the initial read is done.
    pub fn current(&self) -> Option<Arc<NtModel>> {
        self.model.borrow().clone()
    }

    pub fn watch(&self) -> watch::Receiver<Option<Arc<NtModel>>> {
        self.model.clone()
    }

    /// Wait for the initial read.
    pub async fn ready(&self) -> Option<Arc<NtModel>> {
        let mut w = self.model.clone();
        w.wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|m| m.clone())
    }

    pub fn changes_since(&self, revision: u64) -> Changes {
        self.log.lock().expect("event log poisoned").since(revision)
    }

    /// Re-read everything now. Returns the revision afterwards.
    pub async fn refresh(&self) -> Result<u64, ReadError> {
        let (tx, rx) = oneshot::channel();
        self.refresh
            .send(tx)
            .map_err(|_| ReadError::Session(crate::session::SessionError::Closed))?;
        rx.await.unwrap_or(Err(ReadError::Session(
            crate::session::SessionError::Closed,
        )))
    }
}

/// Start tracking the NT behind `session`.
pub fn spawn(session: Session, info: NtInfo, cfg: TrackerConfig) -> ModelHandle {
    let (model_tx, model) = watch::channel(None);
    let log = Arc::new(Mutex::new(EventLog::new(cfg.history)));
    let (refresh, refresh_rx) = mpsc::unbounded_channel();
    let tracker = Tracker {
        session,
        info,
        cfg,
        cache: ShapeCache::new(),
        model: None,
        model_tx,
        log: log.clone(),
    };
    tokio::spawn(tracker.run(refresh_rx));
    ModelHandle {
        model,
        log,
        refresh,
    }
}

struct Tracker {
    session: Session,
    info: NtInfo,
    cfg: TrackerConfig,
    cache: ShapeCache,
    model: Option<NtModel>,
    model_tx: watch::Sender<Option<Arc<NtModel>>>,
    log: Arc<Mutex<EventLog>>,
}

impl Tracker {
    async fn run(mut self, mut refresh: mpsc::UnboundedReceiver<RefreshReply>) {
        let mut health = self.session.watch_health();
        let mut other = self.session.subscribe();
        loop {
            match self.initial().await {
                Ok(()) => break,
                Err(e) => {
                    warn!(error = %e, "initial read of the NT failed; retrying");
                    if self.session.health() == Health::Closed {
                        return;
                    }
                    sleep(self.cfg.retry_delay).await;
                }
            }
        }
        let start = Instant::now();
        let mut sweep = interval_at(start + self.cfg.sweep_interval, self.cfg.sweep_interval);
        let mut structure = interval_at(
            start + self.cfg.structure_interval,
            self.cfg.structure_interval,
        );
        sweep.set_missed_tick_behavior(MissedTickBehavior::Delay);
        structure.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut last = *health.borrow();
        loop {
            tokio::select! {
                _ = sweep.tick() => self.sweep_logged(false).await,
                _ = structure.tick() => self.sweep_logged(true).await,
                msg = other.recv() => match msg {
                    Ok(MidiMessage::Short(m)) if m.first().is_some_and(|s| s & 0xF0 == 0xB0) => {
                        sleep(self.cfg.hint_delay).await;
                        while other.try_recv().is_ok() {}
                        self.sweep_logged(false).await;
                        sweep.reset();
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
                changed = health.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    let now = *health.borrow_and_update();
                    if now != last {
                        let state = match now {
                            Health::Responsive => "responsive",
                            Health::Unresponsive => "unresponsive",
                            Health::Closed => "absent",
                        };
                        self.record(Source::Outside, vec![Change::Health { state: state.into() }]);
                        if last == Health::Unresponsive && now == Health::Responsive {
                            self.sweep_logged(true).await;
                        }
                        last = now;
                    }
                }
                req = refresh.recv() => match req {
                    Some(reply) => {
                        let r = self.sweep(true).await.map(|()| self.revision());
                        let _ = reply.send(r);
                    }
                    None => return,
                },
            }
        }
    }

    fn revision(&self) -> u64 {
        self.log.lock().expect("event log poisoned").revision()
    }

    fn record(&mut self, source: Source, changes: Vec<Change>) {
        let revision = self
            .log
            .lock()
            .expect("event log poisoned")
            .record(source, changes);
        if let Some(m) = self.model.as_mut()
            && m.revision != revision
        {
            m.revision = revision;
            self.model_tx.send_replace(Some(Arc::new(m.clone())));
        }
    }

    async fn initial(&mut self) -> Result<(), ReadError> {
        let t = Instant::now();
        let reader = Reader::new(&self.session, Priority::Background);
        let unit_strings = reader.unit_strings().await?;
        let library = reader.library().await?;
        let (preset, count) = reader.preset(&mut self.cache).await?;
        self.info.io = count.io;
        info!(
            slots = preset.slots.len(),
            algorithms = library.len(),
            ms = t.elapsed().as_millis() as u64,
            "initial read of the NT done"
        );
        let model = NtModel {
            info: self.info.clone(),
            unit_strings,
            library,
            preset,
            revision: self.revision(),
        };
        self.model_tx.send_replace(Some(Arc::new(model.clone())));
        self.model = Some(model);
        Ok(())
    }

    async fn sweep_logged(&mut self, structure: bool) {
        if self.session.health() != Health::Responsive {
            return;
        }
        if let Err(e) = self.sweep(structure).await {
            warn!(error = %e, structure, "sweep failed");
        }
    }

    /// Re-read and report differences. A value sweep reads slot headers and
    /// values; `structure` also reads mappings, bus names and perf items.
    async fn sweep(&mut self, structure: bool) -> Result<(), ReadError> {
        let Some(model) = self.model.as_ref() else {
            return Ok(());
        };
        let old = model.preset.clone();
        let session = self.session.clone();
        let reader = Reader::new(&session, Priority::Background);
        let count = reader.slot_count().await?;
        let name = reader.preset_name().await?;
        let renamed = name != old.name;
        let structure = structure || renamed;
        let mut slots = Vec::with_capacity(count.slots as usize);
        for s in 0..count.slots {
            let prev = old.slots.get(s as usize);
            slots.push(self.sweep_slot(&reader, s, prev, structure).await?);
        }
        let (mut bus_names, perf_items) = if structure {
            (reader.bus_names().await?, reader.perf_items().await?)
        } else {
            (old.bus_names.clone(), old.perf_items.clone())
        };
        if bus_names != old.bus_names && !old.bus_names.is_empty() {
            // A bus rename changes the NT's enum strings for bus parameters.
            self.cache.clear();
            for s in 0..count.slots {
                let header = reader.slot_header(s).await?;
                slots[s as usize].shape = reader.shape(s, &header, &mut self.cache).await?;
            }
            bus_names = reader.bus_names().await?;
        }
        let new = Preset {
            name,
            bus_names,
            slots,
            perf_items,
        };
        let changes = diff(&old, &new);
        if let Some(m) = self.model.as_mut() {
            m.preset = new;
            m.info.io = count.io.or(m.info.io);
        }
        if changes.is_empty() {
            return Ok(());
        }
        self.record(Source::Outside, changes);
        Ok(())
    }

    async fn sweep_slot(
        &mut self,
        reader: &Reader<'_>,
        s: u8,
        prev: Option<&Slot>,
        structure: bool,
    ) -> Result<Slot, ReadError> {
        let header = reader.slot_header(s).await?;
        let specs = header.specifications.clone().unwrap_or_default();
        let same = prev.filter(|p| p.guid == header.guid && p.specifications == specs);
        let Some(prev) = same else {
            return reader.slot(s, &mut self.cache, None, true).await;
        };
        let values = reader.values(s).await?;
        if values.len() != prev.shape.parameters.len() {
            // The parameter list changed under the same algorithm (e.g. a
            // Lua or Three Pot "Program" change): read the shape again.
            self.cache.remove(&(header.guid.clone(), specs));
            return reader.slot(s, &mut self.cache, None, true).await;
        }
        let value_strings = reader.value_strings(s, &prev.shape).await?;
        let mappings = if structure {
            reader
                .mappings(s, prev.shape.parameters.len() as u16)
                .await?
        } else {
            prev.mappings.clone()
        };
        Ok(Slot {
            guid: header.guid,
            name: header.name,
            specifications: specs,
            style: header.style,
            shape: prev.shape.clone(),
            values,
            value_strings,
            mappings,
        })
    }
}

#[cfg(test)]
mod tests;
