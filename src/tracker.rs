//! Keeping one NT's model fresh (spec §7): an initial full read, a value
//! sweep (1 Hz), a structure check (every 10 s), an immediate sweep when the
//! NT sends a CC, and change events with a revision number. Read-only.

use crate::codec::MidiMessage;
use crate::model::{Change, Changes, EventLog, NtInfo, NtModel, Preset, Slot, Source, diff};
use crate::protocol::SlotHeader;
use crate::reader::{PROGRAM_PARAMETER, ReadError, Reader, ShapeCache, has_dynamic_shape};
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

    /// A handle to a fixed model, with no tracker behind it.
    #[cfg(test)]
    pub(crate) fn fixed(model: NtModel) -> ModelHandle {
        let (_, model_rx) = watch::channel(Some(Arc::new(model)));
        let (refresh, _) = mpsc::unbounded_channel();
        ModelHandle {
            model: model_rx,
            log: Arc::new(Mutex::new(EventLog::new(10))),
            refresh,
        }
    }

    /// A handle whose initial read has not finished.
    #[cfg(test)]
    pub(crate) fn pending() -> ModelHandle {
        let (_, model_rx) = watch::channel(None);
        let (refresh, _) = mpsc::unbounded_channel();
        ModelHandle {
            model: model_rx,
            log: Arc::new(Mutex::new(EventLog::new(10))),
            refresh,
        }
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
        needs_full_read: false,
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
    /// The next sweep must be a full one (after recovery from an outage).
    needs_full_read: bool,
}

impl Tracker {
    async fn run(mut self, mut refresh: mpsc::UnboundedReceiver<RefreshReply>) {
        let mut health = self.session.watch_health();
        let mut other = self.session.subscribe();
        // Refresh requests that arrive during the initial read wait for it.
        let mut waiting: Vec<RefreshReply> = Vec::new();
        loop {
            let result = {
                let read = self.initial();
                tokio::pin!(read);
                loop {
                    tokio::select! {
                        r = &mut read => break r,
                        req = refresh.recv() => match req {
                            Some(reply) => waiting.push(reply),
                            // Every handle is gone: nobody wants this model.
                            None => return,
                        },
                    }
                }
            };
            match result {
                Ok(()) => break,
                Err(e) => {
                    warn!(error = %e, "initial read of the NT failed; retrying");
                    if self.session.health() == Health::Closed {
                        return;
                    }
                    let pause = sleep(self.cfg.retry_delay);
                    tokio::pin!(pause);
                    loop {
                        tokio::select! {
                            () = &mut pause => break,
                            req = refresh.recv() => match req {
                                Some(reply) => waiting.push(reply),
                                None => return,
                            },
                        }
                    }
                }
            }
        }
        let revision = self.revision();
        for reply in waiting {
            let _ = reply.send(Ok(revision));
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
                        if now == Health::Closed {
                            return;
                        }
                        if last == Health::Unresponsive && now == Health::Responsive {
                            // Anything may have changed meanwhile, and the
                            // NT may have a new SysEx ID.
                            self.needs_full_read = true;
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

    /// Publish the model as it now stands.
    fn publish(&self) {
        if let Some(m) = &self.model {
            self.model_tx.send_replace(Some(Arc::new(m.clone())));
        }
    }

    /// Re-read and report differences. A value sweep reads slot headers,
    /// values and value strings; a structure check (`structure`, or any
    /// change to the preset's name or list of algorithms) also reads
    /// mappings, bus names and perf items.
    async fn sweep(&mut self, structure: bool) -> Result<(), ReadError> {
        let Some(model) = self.model.as_ref() else {
            return Ok(());
        };
        let old = model.preset.clone();
        let session = self.session.clone();
        let reader = Reader::new(&session, Priority::Background);
        let count = reader.slot_count().await?;
        let name = reader.preset_name().await?;
        let mut headers = Vec::with_capacity(count.slots as usize);
        for s in 0..count.slots {
            headers.push(reader.slot_header(s).await?);
        }
        // Moving, adding or removing an algorithm moves mappings and perf
        // items with it, and loading a preset replaces them.
        let rearranged = headers.len() != old.slots.len()
            || headers.iter().zip(&old.slots).any(|(h, p)| {
                h.guid != p.guid
                    || h.specifications.as_deref().unwrap_or_default() != p.specifications
            });
        let structure = structure || self.needs_full_read || rearranged || name != old.name;
        let mut slots = Vec::with_capacity(headers.len());
        for (s, header) in headers.into_iter().enumerate() {
            let prev = if rearranged { None } else { old.slots.get(s) };
            slots.push(
                self.sweep_slot(&reader, s as u8, header, prev, structure)
                    .await?,
            );
        }
        let (bus_names, perf_items) = if structure {
            (reader.bus_names().await?, reader.perf_items().await?)
        } else {
            (old.bus_names.clone(), old.perf_items.clone())
        };
        if bus_names != old.bus_names && !old.bus_names.is_empty() {
            // A bus rename changes the enum strings of bus parameters.
            self.cache.clear();
            for (s, slot) in slots.iter_mut().enumerate() {
                let key = (slot.guid.clone(), slot.specifications.clone());
                if let Some(shape) = self.cache.get(&key) {
                    slot.shape = shape.clone();
                    continue;
                }
                slot.shape = reader.refresh_enums(s as u8, &slot.shape).await?;
                if !has_dynamic_shape(&slot.guid) {
                    self.cache.insert(key, slot.shape.clone());
                }
            }
        }
        let new = Preset {
            name,
            bus_names,
            slots,
            perf_items,
        };
        let changes = diff(&old, &new);
        let mut info_changed = false;
        if let Some(m) = self.model.as_mut() {
            m.preset = new;
            let info = NtInfo {
                sysex_id: session.sysex_id(),
                io: count.io.or(m.info.io),
                ..m.info.clone()
            };
            info_changed = info != m.info;
            m.info = info;
        }
        self.needs_full_read = false;
        if changes.is_empty() {
            if info_changed {
                self.publish();
            }
            return Ok(());
        }
        self.record(Source::Outside, changes);
        if info_changed {
            self.publish();
        }
        Ok(())
    }

    /// One slot. `prev` is the same slot as last read, if it still holds the
    /// same algorithm with the same specifications.
    async fn sweep_slot(
        &mut self,
        reader: &Reader<'_>,
        s: u8,
        header: SlotHeader,
        prev: Option<&Slot>,
        structure: bool,
    ) -> Result<Slot, ReadError> {
        let specs = header.specifications.clone().unwrap_or_default();
        let Some(prev) = prev.filter(|p| p.guid == header.guid && p.specifications == specs) else {
            return self.read_slot(reader, s, header).await;
        };
        let values = reader.values(s).await?;
        let value_strings = reader.value_strings(s, &prev.shape).await?;
        let program_changed = || {
            prev.shape
                .parameters
                .iter()
                .filter(|p| p.info.name == PROGRAM_PARAMETER)
                .any(|p| {
                    let n = p.info.number;
                    prev.values.get(n as usize) != values.get(n as usize)
                        || prev.value_strings.get(&n) != value_strings.get(&n)
                })
        };
        // A different parameter count under the same algorithm, or a new
        // program in Lua Script or Three Pot: the parameter list changed.
        let reshaped = values.len() != prev.shape.parameters.len()
            || (has_dynamic_shape(&header.guid) && (structure || program_changed()));
        if reshaped {
            self.cache.remove(&(header.guid.clone(), specs));
            return self.read_slot(reader, s, header).await;
        }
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

    /// Everything about one slot, its mappings included.
    async fn read_slot(
        &mut self,
        reader: &Reader<'_>,
        s: u8,
        header: SlotHeader,
    ) -> Result<Slot, ReadError> {
        let shape = reader.shape(s, &header, &mut self.cache).await?;
        let values = reader.values(s).await?;
        let value_strings = reader.value_strings(s, &shape).await?;
        let mappings = reader.mappings(s, shape.parameters.len() as u16).await?;
        Ok(Slot {
            guid: header.guid,
            name: header.name,
            specifications: header.specifications.unwrap_or_default(),
            style: header.style,
            shape,
            values,
            value_strings,
            mappings,
        })
    }
}

#[cfg(test)]
mod tests;
