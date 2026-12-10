//! Keeping one NT's model fresh: an initial full read, on-demand checks when
//! MCP tools read or edit the model, targeted re-reads when the NT sends a CC
//! or a tunnel/remote-control write lands, and change events with a revision
//! number. No background polling: USB traffic can be heard as noise on the
//! NT's analog outputs.

use crate::codec::MidiMessage;
use crate::edit::{Edit, EditRequest};
use crate::model::{
    Change, Changes, EventLog, NtInfo, NtModel, PROGRAM_PARAMETER, Preset, Slot, Source, diff,
    diff_settings, has_dynamic_shape,
};
use crate::protocol::SlotHeader;
use crate::reader::{ReadError, Reader, ShapeCache};
use crate::session::{Health, Priority, Request, Session, SessionError, SessionState};
use crate::view::ToolError;
use fresh::Freshness;
use serde_json::Value as Json;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, sleep, sleep_until};
use tracing::{debug, info, warn};

#[derive(Debug, Clone)]
pub struct TrackerConfig {
    /// How long an on-demand read stays fresh across MCP read tools so one
    /// agent turn shares one check (and `changes_since` is rate-limited).
    pub fresh_for: Duration,
    /// Wait after a CC before reading, so a burst coalesces.
    pub hint_delay: Duration,
    pub history: usize,
    /// Wait between attempts at the initial read.
    pub retry_delay: Duration,
}

impl Default for TrackerConfig {
    fn default() -> Self {
        TrackerConfig {
            fresh_for: Duration::from_secs(1),
            hint_delay: Duration::from_millis(20),
            history: 1000,
            retry_delay: Duration::from_secs(2),
        }
    }
}

type RefreshReply = oneshot::Sender<Result<u64, ReadError>>;
type EditReply = oneshot::Sender<Result<Json, ToolError>>;

enum Command {
    Refresh(RefreshReply),
    Fresh(Fresh, oneshot::Sender<()>),
    Edit(Box<EditRequest>, EditReply),
    /// A tunnel client wrote this (spec §10).
    Tunnel(Scope),
}

impl Command {
    /// Answer without doing the work: the tracker has stopped or could not
    /// read the NT. Edits and tunnel writes no longer wait, so background
    /// reads need not give way to them.
    fn fail(self, e: ReadError, waiting: &AtomicUsize) {
        match self {
            Command::Refresh(r) => {
                let _ = r.send(Err(e));
            }
            Command::Fresh(_, r) => {
                let _ = r.send(());
            }
            Command::Edit(_, r) => {
                waiting.fetch_sub(1, Ordering::SeqCst);
                let _ = r.send(Err(ToolError::from_read(&e)));
            }
            Command::Tunnel(_) => {
                waiting.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }
}

/// Maximum queued commands waiting for one NT's tracker.
const COMMAND_QUEUE: usize = 256;

/// A handle to one NT's model. Cheap to clone.
#[derive(Clone)]
pub struct ModelHandle {
    model: watch::Receiver<Option<Arc<NtModel>>>,
    log: Arc<Mutex<EventLog>>,
    commands: mpsc::Sender<Command>,
    /// Edits and tunnel writes sent but not yet taken; background reads
    /// give way to them.
    edits_waiting: Arc<AtomicUsize>,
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
        self.log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .since(revision)
    }

    /// A handle to a fixed model, with no tracker behind it.
    #[cfg(test)]
    pub(crate) fn fixed(model: NtModel) -> ModelHandle {
        let (_, model_rx) = watch::channel(Some(Arc::new(model)));
        let (commands, _) = mpsc::channel(1);
        ModelHandle {
            model: model_rx,
            log: Arc::new(Mutex::new(EventLog::new(10))),
            commands,
            edits_waiting: Arc::default(),
        }
    }

    /// A handle whose initial read has not finished.
    #[cfg(test)]
    pub(crate) fn pending() -> ModelHandle {
        let (_, model_rx) = watch::channel(None);
        let (commands, _) = mpsc::channel(1);
        ModelHandle {
            model: model_rx,
            log: Arc::new(Mutex::new(EventLog::new(10))),
            commands,
            edits_waiting: Arc::default(),
        }
    }

    /// A tunnel client sent this request: if it is a write, what it can
    /// have changed is read back once the client's burst is over.
    pub fn tunnel_wrote(&self, cmd: u8, payload: &[u8]) {
        if let Some(s) = readback::scope(cmd, payload) {
            self.tunnel_changed(s);
        }
    }

    /// A tunnel write of this scope has been sent to the NT.
    pub fn tunnel_changed(&self, s: Scope) {
        self.edits_waiting.fetch_add(1, Ordering::SeqCst);
        if let Err(e) = self.commands.try_send(Command::Tunnel(s)) {
            self.edits_waiting.fetch_sub(1, Ordering::SeqCst);
            if matches!(e, mpsc::error::TrySendError::Full(_)) {
                warn!("tracker command queue full; tunnel readback dropped");
            }
        }
    }

    /// Make `want` fresh against the NT before reading from the model, within
    /// the tracker's freshness window. Returns immediately if there is no live
    /// tracker behind this handle (e.g. a fixed model in tests) or while the
    /// NT is absent, unresponsive, or busy downloading.
    pub async fn ensure_fresh(&self, want: Fresh) {
        let (tx, rx) = oneshot::channel();
        if self.commands.try_send(Command::Fresh(want, tx)).is_ok() {
            let _ = rx.await;
        }
    }

    /// Re-read everything now. Returns the revision afterwards.
    pub async fn refresh(&self) -> Result<u64, ReadError> {
        let (tx, rx) = oneshot::channel();
        self.commands.try_send(Command::Refresh(tx)).map_err(|e| {
            ReadError::Session(match e {
                mpsc::error::TrySendError::Full(_) => SessionError::Timeout,
                mpsc::error::TrySendError::Closed(_) => SessionError::Closed,
            })
        })?;
        rx.await.unwrap_or(Err(ReadError::Session(
            crate::session::SessionError::Closed,
        )))
    }

    /// Make a confirmed change (spec §6). Returns what the NT now holds.
    pub async fn edit(&self, req: EditRequest) -> Result<Json, ToolError> {
        let closed =
            || ToolError::from_read(&ReadError::Session(crate::session::SessionError::Closed));
        let (tx, rx) = oneshot::channel();
        self.edits_waiting.fetch_add(1, Ordering::SeqCst);
        if let Err(e) = self.commands.try_send(Command::Edit(Box::new(req), tx)) {
            self.edits_waiting.fetch_sub(1, Ordering::SeqCst);
            return Err(match e {
                mpsc::error::TrySendError::Full(_) => ToolError::new(
                    crate::view::code::NT_UNRESPONSIVE,
                    "too many commands queued for this NT; try again shortly",
                ),
                mpsc::error::TrySendError::Closed(_) => closed(),
            });
        }
        rx.await.unwrap_or_else(|_| Err(closed()))
    }
}

/// Start tracking the NT behind `session`.
pub fn spawn(session: Session, info: NtInfo, cfg: TrackerConfig) -> ModelHandle {
    let (model_tx, model) = watch::channel(None);
    let log = Arc::new(Mutex::new(EventLog::new(cfg.history)));
    let (commands, commands_rx) = mpsc::channel(COMMAND_QUEUE);
    let edits_waiting = Arc::new(AtomicUsize::new(0));
    let tracker = Tracker {
        edits_waiting: edits_waiting.clone(),
        structure_due: false,
        settings_due: false,
        buses_due: false,
        last_save: None,
        clock_due: true,
        session,
        info,
        cfg,
        cache: ShapeCache::new(),
        model: None,
        model_tx,
        log: log.clone(),
        needs_full_read: false,
        tunnel: BTreeSet::new(),
        tunnel_due: None,
        readback_source: Source::Tunnel,
        fresh: Freshness::default(),
        cc_burst: HashMap::new(),
        echoes: HashMap::new(),
    };
    tokio::spawn(tracker.run(commands_rx));
    ModelHandle {
        model,
        log,
        commands,
        edits_waiting,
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
    /// The next read must be a full one (after recovery from an outage).
    needs_full_read: bool,
    edits_waiting: Arc<AtomicUsize>,
    /// A full structure read gave way or failed; the next read does it.
    structure_due: bool,
    /// Settings values need re-reading on the next full sync (e.g. after reconnect).
    settings_due: bool,
    /// A prior bus-use (`0x61`) read failed; force re-reading buses on the next sync.
    buses_due: bool,
    /// What tunnel or remote-control writes can have changed, read back at
    /// `tunnel_due`.
    tunnel: BTreeSet<Scope>,
    tunnel_due: Option<Instant>,
    readback_source: Source,
    /// When each part of the model was last checked against the NT.
    fresh: Freshness,
    /// Recent mapped `(slot, param)` CCs within `CC_BURST_WINDOW`, for preset-load detection.
    cc_burst: HashMap<(usize, u16), Instant>,
    /// Edits the NT answers with CCs of its own (`fresh::ECHO_WINDOW`): latest
    /// timestamp per slot (or `None` for any slot). Bounded to ≤129 entries.
    echoes: HashMap<Option<usize>, Instant>,
    /// When the Bridge last saw a preset save land on the SD card.
    last_save: Option<Instant>,
    /// The NT's clock is to be set, once it answers (at the start, and
    /// back from an absence: it may have rebooted).
    clock_due: bool,
}

/// How a model sync ended.
#[derive(Debug, PartialEq)]
enum SyncOutcome {
    /// Applied; these are the changes it recorded.
    Done(Vec<Change>),
    /// Stopped early to let a waiting edit or tunnel write go first; nothing applied.
    GaveWay,
}

impl Tracker {
    async fn run(mut self, mut commands: mpsc::Receiver<Command>) {
        let mut state = self.session.watch_state();
        let mut other = self.session.subscribe();
        // Commands that arrive during the initial read wait for it.
        let mut waiting: Vec<Command> = Vec::new();
        let mut seen = loop {
            let start = *state.borrow_and_update();
            let result = {
                let read = self.initial();
                tokio::pin!(read);
                loop {
                    tokio::select! {
                        r = &mut read => break r,
                        req = commands.recv() => match req {
                            Some(c) => waiting.push(c),
                            // Every handle is gone: nobody wants this model.
                            None => return,
                        },
                    }
                }
            };
            match result {
                Ok(()) => break start,
                Err(e) => {
                    warn!(error = %e, "initial read of the NT failed; retrying");
                    if self.session.health() == Health::Closed {
                        // Whatever went wrong first, the NT is now absent.
                        let absent = ReadError::Session(SessionError::Closed);
                        for c in std::mem::take(&mut waiting) {
                            c.fail(absent.clone(), &self.edits_waiting);
                        }
                        // Gone before it was read: wait for it to come back.
                        loop {
                            tokio::select! {
                                r = state.wait_for(|s| s.health != Health::Closed) => {
                                    if r.is_err() {
                                        return;
                                    }
                                    break;
                                }
                                req = commands.recv() => match req {
                                    Some(c) => c.fail(absent.clone(), &self.edits_waiting),
                                    None => return,
                                },
                            }
                        }
                        continue;
                    }
                    let pause = sleep(self.cfg.retry_delay);
                    tokio::pin!(pause);
                    loop {
                        tokio::select! {
                            () = &mut pause => break,
                            req = commands.recv() => match req {
                                Some(c) => waiting.push(c),
                                None => return,
                            },
                        }
                    }
                }
            }
        };
        for c in waiting {
            self.command(c).await;
        }
        // The initial read just worked: anything else since is news.
        seen.health = Health::Responsive;
        loop {
            tokio::select! {
                // Commands and pending read-backs go before incoming CC hints.
                biased;
                req = commands.recv() => match req {
                    Some(c) => self.command(c).await,
                    None => return,
                },
                () = sleep_until(self.tunnel_due.unwrap_or_else(Instant::now)),
                    if self.tunnel_due.is_some() => self.tunnel_readback().await,
                msg = other.recv() => match msg {
                    Ok(MidiMessage::Short(m)) if m.len() >= 2 && m[0] & 0xF0 == 0xB0 => {
                        self.handle_ccs((m[0] & 0x0F, m[1] & 0x7F), &mut other).await;
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
                changed = state.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    let now = *state.borrow_and_update();
                    self.state_changed(now, &mut seen).await;
                }
            }
        }
    }

    /// Record a change in session connection state. Handles rapid reboots
    /// (`ports` bumped without observing `Closed`) and brief outages that
    /// recovered while a command was running (`transition` bumped while both
    /// old and new health are `Responsive`).
    async fn state_changed(&mut self, now: SessionState, seen: &mut SessionState) {
        if now.ports != seen.ports {
            if seen.health != Health::Closed {
                self.health_now(Health::Closed, &mut seen.health).await;
            }
            seen.ports = now.ports;
            seen.transition = now.transition;
            self.health_now(now.health, &mut seen.health).await;
            return;
        }
        if now.health != seen.health {
            seen.transition = now.transition;
            self.health_now(now.health, &mut seen.health).await;
            return;
        }
        if now.transition != seen.transition && now.health == Health::Responsive {
            seen.transition = now.transition;
            // Coalesced Responsive -> Unresponsive -> Responsive round-trip.
            self.health_now(Health::Unresponsive, &mut seen.health)
                .await;
            self.health_now(Health::Responsive, &mut seen.health).await;
        }
    }

    /// Record a change of health. Back from silence or from being unplugged,
    /// anything may have changed meanwhile (spec §11): read it all and report
    /// the differences.
    async fn health_now(&mut self, now: Health, last: &mut Health) {
        if now == *last {
            return;
        }
        let state = match now {
            Health::Responsive => "responsive",
            Health::Unresponsive => "unresponsive",
            Health::Closed => "absent",
        };
        self.record(
            Source::Outside,
            vec![Change::Health {
                state: state.into(),
            }],
        );
        let back = *last != Health::Responsive && now == Health::Responsive;
        *last = now;
        self.fresh.invalidate();
        if back {
            self.needs_full_read = true;
            self.settings_due = true;
            self.clock_due = true;
            self.sync_background(true).await;
        }
    }

    async fn command(&mut self, c: Command) {
        // A pending read-back goes first so an edit, refresh, or read does not
        // misattribute its change — except when another write of the same
        // source extends the burst.
        let coalesce = match &c {
            Command::Tunnel(_) => self.readback_source == Source::Tunnel,
            Command::Edit(req, _) => {
                matches!(req.edit, Edit::RemoteControl { .. })
                    && matches!(self.readback_source, Source::Client { .. })
            }
            _ => false,
        };
        if let Some(due) = self.tunnel_due
            && !coalesce
        {
            sleep_until(due).await;
            self.tunnel_readback().await;
        }
        match c {
            Command::Refresh(reply) => {
                let mut r = self
                    .sync_preset(true, Source::Outside, Priority::Client, false)
                    .await
                    .map(|_| ());
                if r.is_ok() {
                    r = self
                        .sync_settings(Source::Outside, Priority::Client, false)
                        .await
                        .map(|_| ());
                }
                let r = r.map(|_| self.revision());
                let _ = reply.send(r);
            }
            Command::Fresh(want, reply) => {
                self.ensure_fresh(want).await;
                let _ = reply.send(());
            }
            Command::Tunnel(s) => {
                self.edits_waiting.fetch_sub(1, Ordering::SeqCst);
                self.tunnel_wrote(s);
            }
            Command::Edit(req, reply) => {
                self.edits_waiting.fetch_sub(1, Ordering::SeqCst);
                // Its client has gone (the request was cancelled): nobody
                // would learn what the edit did, so it is not made.
                if reply.is_closed() {
                    debug!(request = %req.request, "edit dropped: its client went away");
                    return;
                }
                // The NT sends a CC for each mapped parameter an edit changes
                // (about 1 ms after a value write, about 80 ms after a load).
                let echo = match &req.edit {
                    Edit::SetParameter { slot, .. } => Some(Some(*slot)),
                    Edit::AddAlgorithm { .. }
                    | Edit::RemoveAlgorithm { .. }
                    | Edit::MoveAlgorithm { .. }
                    | Edit::RespecifyAlgorithm { .. }
                    | Edit::LoadPreset { .. }
                    | Edit::NewPreset => Some(None),
                    _ => None,
                };
                let r = self.apply(*req).await;
                if r.is_ok()
                    && let Some(slot) = echo
                {
                    self.echoes.insert(slot, Instant::now());
                }
                let _ = reply.send(r);
            }
        }
    }

    fn revision(&self) -> u64 {
        self.log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .revision()
    }

    fn record(&mut self, source: Source, changes: Vec<Change>) {
        let revision = self
            .log
            .lock()
            .unwrap_or_else(|e| e.into_inner())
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
        let settings = reader.settings().await?;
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
            settings,
            preset,
            revision: self.revision(),
        };
        self.model_tx.send_replace(Some(Arc::new(model.clone())));
        self.model = Some(model);
        let now = Instant::now();
        self.fresh.mark_full(now);
        self.fresh.mark_settings(now);
        self.set_clock().await;
        Ok(())
    }

    /// Set the NT's clock to local time, as nt_helper does when it
    /// connects, so the files it writes carry the right date. Sent only
    /// once the NT has answered: a write gets no reply, so one sent while
    /// it boots would be lost unseen.
    async fn set_clock(&mut self) {
        if !self.clock_due {
            return;
        }
        let secs = crate::edit::wire::local_now();
        let (cmd, p) = crate::edit::wire::set_clock(secs);
        match self
            .session
            .request(Request::new(cmd, &p), Priority::Background)
            .await
        {
            Ok(_) => {
                self.clock_due = false;
                info!("set the NT's clock");
            }
            Err(e) => warn!(error = %e, "setting the NT's clock failed; trying again later"),
        }
    }

    async fn sync_background(&mut self, structure: bool) {
        if self.session.health() != Health::Responsive {
            return;
        }
        // A write read-back is pending: syncing now would misattribute its change to `outside`.
        if self.tunnel_due.is_some() {
            self.structure_due |= structure;
            return;
        }
        // An SD download holds the NT: defer rather than queue behind it.
        if self.session.busy_since().is_some() {
            self.structure_due |= structure;
            return;
        }
        match self
            .sync_preset(structure, Source::Outside, Priority::Background, true)
            .await
        {
            Ok(SyncOutcome::GaveWay) => self.structure_due |= structure,
            Ok(SyncOutcome::Done(_)) if self.settings_due => {
                match self
                    .sync_settings(Source::Outside, Priority::Background, true)
                    .await
                {
                    Ok(SyncOutcome::Done(_)) => self.settings_due = false,
                    Ok(SyncOutcome::GaveWay) => {}
                    Err(e) => warn!(error = %e, "settings read failed"),
                }
            }
            Ok(SyncOutcome::Done(_)) => {}
            Err(e) => {
                warn!(error = %e, structure, "background read failed; checking structure next");
                self.structure_due = true;
            }
        }
    }

    /// Give each slot of `new` its bus use (spec §9): that of a slot of
    /// `old` holding the same algorithm with the same values and mappings
    /// (wherever it was), else read from the NT (`0x61`). What a slot reads
    /// and writes follows from those alone.
    pub(super) async fn with_buses(
        &self,
        old: Option<&Preset>,
        new: &mut Preset,
        prio: Priority,
    ) -> Result<(), ReadError> {
        let reader = Reader::new(&self.session, prio);
        let mut need = Vec::new();
        for (i, s) in new.slots.iter_mut().enumerate() {
            let same = old.and_then(|o| {
                o.slots.iter().find(|p| {
                    p.guid == s.guid
                        && p.specifications == s.specifications
                        && p.values == s.values
                        && p.mappings == s.mappings
                        && Arc::ptr_eq(&p.shape, &s.shape)
                })
            });
            match same {
                Some(p) => s.buses = p.buses,
                None => need.push(i as u8),
            }
        }
        if !need.is_empty() {
            for (slot, buses) in need.iter().copied().zip(reader.bus_uses(&need).await?) {
                new.slots[slot as usize].buses = buses;
            }
        }
        Ok(())
    }

    /// Publish the model as it now stands.
    fn publish(&self) {
        if let Some(m) = &self.model {
            self.model_tx.send_replace(Some(Arc::new(m.clone())));
        }
    }

    /// Re-read the preset and record differences under `source`.
    /// When `structure` is false, reads slot headers, values, and incremental
    /// value strings; when `structure` is true (or the preset name or slot
    /// layout changed), also reads mappings, bus names, and perf items.
    /// With `give_way`, stops early without applying if an edit or tunnel
    /// write is waiting.
    async fn sync_preset(
        &mut self,
        structure: bool,
        source: Source,
        prio: Priority,
        give_way: bool,
    ) -> Result<SyncOutcome, ReadError> {
        let Some(model) = self.model.as_ref() else {
            return Ok(SyncOutcome::Done(vec![]));
        };
        let old = model.preset.clone();
        let session = self.session.clone();
        let reader = Reader::new(&session, prio);
        let waiting = self.edits_waiting.clone();
        let yield_now = move || give_way && waiting.load(Ordering::SeqCst) > 0;
        let stop: &(dyn Fn() -> bool + Send + Sync) = &yield_now;
        if stop() {
            return Ok(SyncOutcome::GaveWay);
        }
        let count = reader.slot_count().await?;
        let name = reader.preset_name().await?;
        let headers = reader.slot_headers(count.slots).await?;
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
            if yield_now() {
                return Ok(SyncOutcome::GaveWay);
            }
            let prev = if rearranged { None } else { old.slots.get(s) };
            match self
                .sync_slot(&reader, s as u8, header, prev, structure, stop)
                .await?
            {
                Some(slot) => slots.push(slot),
                None => return Ok(SyncOutcome::GaveWay),
            }
        }
        let (bus_names, perf_items) = if structure {
            (reader.bus_names().await?, reader.perf_items().await?)
        } else {
            (old.bus_names.clone(), old.perf_items.clone())
        };
        if yield_now() {
            return Ok(SyncOutcome::GaveWay);
        }
        if bus_names != old.bus_names && !old.bus_names.is_empty() {
            self.refresh_bus_enums(&reader, &mut slots).await?;
        }
        let new = Preset {
            name,
            bus_names,
            slots,
            perf_items,
        };
        let changes = diff(&old, &new);
        let buses_changed = old.slots.len() != new.slots.len()
            || old
                .slots
                .iter()
                .zip(&new.slots)
                .any(|(a, b)| a.buses != b.buses);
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
        self.buses_due = false;
        if structure {
            self.structure_due = false;
        }
        self.set_clock().await;
        if !changes.is_empty() {
            self.record(source, changes.clone());
        }
        if info_changed || (buses_changed && changes.is_empty()) {
            self.publish();
        }
        let done = SyncOutcome::Done(changes);
        fresh::mark_synced(&mut self.fresh, structure, &done);
        Ok(done)
    }

    /// Re-read every setting's value and record differences under `source`.
    /// With `give_way`, stops early without applying when an edit is waiting.
    async fn sync_settings(
        &mut self,
        source: Source,
        prio: Priority,
        give_way: bool,
    ) -> Result<SyncOutcome, ReadError> {
        let Some(model) = self.model.as_ref() else {
            return Ok(SyncOutcome::Done(vec![]));
        };
        let old = model.settings.clone();
        let session = self.session.clone();
        let reader = Reader::new(&session, prio);
        let t = Instant::now();
        let mut new = old.clone();
        let chunk_size = session.pipeline_window();
        for chunk in new.chunks_mut(chunk_size) {
            if give_way && self.edits_waiting.load(Ordering::SeqCst) > 0 {
                return Ok(SyncOutcome::GaveWay);
            }
            let items: Vec<(u16, u8)> = chunk.iter().map(|s| (s.info.id, s.info.kind)).collect();
            for (s, value) in chunk.iter_mut().zip(reader.setting_values(&items).await?) {
                s.value = value;
            }
        }
        let changes = diff_settings(&old, &new);
        debug!(
            settings = new.len(),
            ms = t.elapsed().as_millis() as u64,
            "settings read"
        );
        if let Some(m) = self.model.as_mut() {
            m.settings = new;
        }
        if !changes.is_empty() {
            self.record(source, changes.clone());
        }
        self.fresh.mark_settings(Instant::now());
        Ok(SyncOutcome::Done(changes))
    }

    /// A bus rename changes the enum strings of bus parameters (spec §5.1).
    async fn refresh_bus_enums(
        &mut self,
        reader: &Reader<'_>,
        slots: &mut [Slot],
    ) -> Result<(), ReadError> {
        self.cache.clear();
        for (s, slot) in slots.iter_mut().enumerate() {
            let key = (slot.guid.clone(), slot.specifications.clone());
            if let Some(shape) = self.cache.get(&key).cloned() {
                slot.shape = reader.own_names(s as u8, &shape).await?;
                continue;
            }
            slot.shape = reader.refresh_enums(s as u8, &slot.shape).await?;
            if !has_dynamic_shape(&slot.guid) {
                self.cache.insert(key, slot.shape.clone());
            }
        }
        Ok(())
    }

    /// One slot. `prev` is the same slot as last read, if it still holds the
    /// same algorithm with the same specifications. `None` if it stopped for
    /// `stop` (an edit is waiting).
    async fn sync_slot(
        &mut self,
        reader: &Reader<'_>,
        s: u8,
        header: SlotHeader,
        prev: Option<&Slot>,
        structure: bool,
        stop: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<Option<Slot>, ReadError> {
        let specs = header.specifications.clone().unwrap_or_default();
        let Some(prev) = prev.filter(|p| p.guid == header.guid && p.specifications == specs) else {
            return reader
                .slot_from_header(s, header, &mut self.cache)
                .await
                .map(Some);
        };
        let values = reader.values(s).await?;
        let prev_strings = (!structure).then_some((prev.values.as_slice(), &prev.value_strings));
        let (value_strings, shape) = reader
            .read_value_strings(s, &prev.shape, &values, prev_strings)
            .await?;
        // A different parameter count under the same algorithm, or a new
        // program in Lua Script or Three Pot: the parameter list changed.
        // A program loads ~1 s after it is chosen, and the slot then takes
        // its name.
        let reshaped = values.len() != prev.shape.parameters.len()
            || (has_dynamic_shape(&header.guid)
                && (structure
                    || program_changed(prev, &values, &value_strings)
                    || header.name != prev.name));
        if reshaped {
            self.cache.remove(&(header.guid.clone(), specs));
            return reader
                .slot_from_header(s, header, &mut self.cache)
                .await
                .map(Some);
        }
        let mappings = if structure {
            // Nearly all of a structure check is these reads.
            match reader
                .mappings_until(s, prev.shape.parameters.len() as u16, stop)
                .await?
            {
                Some(m) => m,
                None => return Ok(None),
            }
        } else {
            prev.mappings.clone()
        };
        let buses = if !self.buses_due
            && values == prev.values
            && mappings == prev.mappings
            && Arc::ptr_eq(&shape, &prev.shape)
        {
            prev.buses
        } else {
            reader.bus_use(s).await?
        };
        Ok(Some(Slot {
            guid: header.guid,
            name: header.name,
            specifications: specs,
            style: header.style,
            shape,
            values,
            value_strings,
            mappings,
            buses,
        }))
    }
}

pub(super) fn program_changed(
    prev: &Slot,
    values: &[crate::protocol::Value],
    value_strings: &BTreeMap<u16, String>,
) -> bool {
    prev.shape
        .parameters
        .iter()
        .filter(|p| p.info.name == PROGRAM_PARAMETER)
        .any(|p| {
            let n = p.info.number;
            prev.values.get(n as usize) != values.get(n as usize)
                || prev.value_strings.get(&n) != value_strings.get(&n)
        })
}

mod edits;
mod fresh;
mod readback;

pub use fresh::Fresh;
pub use readback::{Scope, scope as tunnel_scope};

#[cfg(test)]
mod tests;
