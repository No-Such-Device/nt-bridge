//! The NT session: one queue per NT, one request awaiting a reply at a time,
//! reply matching by the reply table, timeouts, settling, write pacing, and
//! silence handling.

use crate::codec::{self, Discard, Expect, Framer, MidiMessage, ReplyClass};
use crate::sd;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::time::{Instant, sleep_until, timeout_at};
use tracing::{debug, info, trace, warn};

/// Where the session writes bytes: a USB MIDI output, or a fake in tests.
pub(crate) trait MidiOut: Send + 'static {
    fn send(&mut self, bytes: &[u8]) -> Result<(), String>;
}

/// An NT's MIDI ports: where to send, the raw bytes it sends, and an
/// optional platform handle keeping the input port open.
struct Port {
    out: Box<dyn MidiOut>,
    input: mpsc::UnboundedReceiver<Vec<u8>>,
    guard: Option<Box<dyn Send + 'static>>,
}

enum PortAction {
    Attach(Port),
    Detach,
}

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub reply_timeout: Duration,
    /// For the first request after a structural write.
    pub structural_timeout: Duration,
    /// SysEx-quiet time that ends settling after a timeout.
    pub settle_quiet: Duration,
    /// Longest settling can last, even while SysEx keeps arriving.
    pub settle_max: Duration,
    /// Minimum time between writes.
    pub write_gap: Duration,
    pub ping_interval: Duration,
    /// Failed pings before the session rescans SysEx IDs.
    pub pings_before_rescan: u32,
    /// How long a discovery probe waits at one SysEx ID.
    pub probe_timeout: Duration,
    /// Other SD requests (upload chunks, deletes, listings, plug-in rescans)
    /// may take this long, and so may a download's first byte. After a
    /// remount the card can be busy for over 30 s, and a request given up
    /// on then is answered late or lost (spec §4.3).
    pub sd_timeout: Duration,
    /// SD download: no bytes for this long, once they have started, is a
    /// timeout.
    pub download_idle: Duration,
    pub download_total: Duration,
    /// After an SD remount, nothing is sent for this long: a write sent
    /// within about 100 ms of the remount's reply stalls the card for 12 s,
    /// and one sent while it stalls may be lost (spec §4.3).
    pub remount_settle: Duration,
    /// Maximum pipelined read requests kept in flight at once during bulk
    /// reads (`Session::read_batch`). Set to 1 to disable pipelining.
    pub pipeline_window: usize,
}

impl Default for SessionConfig {
    fn default() -> Self {
        SessionConfig {
            reply_timeout: Duration::from_secs(1),
            structural_timeout: Duration::from_secs(5),
            settle_quiet: Duration::from_millis(100),
            settle_max: Duration::from_secs(2),
            write_gap: Duration::from_millis(2),
            ping_interval: Duration::from_secs(2),
            pings_before_rescan: 3,
            probe_timeout: Duration::from_millis(20),
            sd_timeout: Duration::from_secs(60),
            download_idle: Duration::from_secs(10),
            download_total: Duration::from_secs(30 * 60),
            remount_settle: Duration::from_secs(1),
            pipeline_window: 12,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Priority {
    /// Work for a Remote client; goes first.
    Client,
    /// The Bridge's own re-reads.
    Background,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    Normal {
        cmd: u8,
        payload: Vec<u8>,
        /// From a tunnel client (spec §10): see `Request::tunnel`.
        tunnel: bool,
    },
    /// `0x22` at a given SysEx ID: no retry, no health effect. Waits
    /// `timeout`, or the configured probe timeout.
    Probe {
        id: u8,
        timeout: Option<Duration>,
    },
    SetId(u8),
    /// Bytes sent as they are, with no reply expected: short messages and
    /// SysEx not for the NT, from tunnel clients.
    Raw(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    kind: Kind,
}

impl Request {
    pub fn new(cmd: u8, payload: &[u8]) -> Request {
        Request {
            kind: Kind::Normal {
                cmd,
                payload: payload.to_vec(),
                tunnel: false,
            },
        }
    }

    /// A tunnel client's request. Its reply comes back as the NT sent it:
    /// an SD-card error (`7A 01 <message>`) is a reply, not an error.
    /// Replies that may not come are waited for as nt_helper waits for them
    /// (`codec::tunnel_reply_class`), so silence does not hold the queue
    /// longer than it would hold nt_helper on USB.
    pub fn tunnel(cmd: u8, payload: &[u8]) -> Request {
        Request {
            kind: Kind::Normal {
                cmd,
                payload: payload.to_vec(),
                tunnel: true,
            },
        }
    }

    /// Ask whether an NT answers at SysEx ID `id`. With no `timeout`,
    /// waits only the short discovery probe time.
    pub(crate) fn probe(id: u8, timeout: Option<Duration>) -> Request {
        Request {
            kind: Kind::Probe { id, timeout },
        }
    }

    /// Send `bytes` as they are: paced like a write, no reply.
    pub(crate) fn raw(bytes: &[u8]) -> Request {
        Request {
            kind: Kind::Raw(bytes.to_vec()),
        }
    }

    fn set_id(id: u8) -> Request {
        Request {
            kind: Kind::SetId(id),
        }
    }
}

/// The NT's reply: zero or more complete SysEx messages.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reply {
    pub messages: Vec<Vec<u8>>,
}

impl Reply {
    /// Payload (after the command byte) of the first message.
    pub fn payload(&self) -> Option<&[u8]> {
        self.messages
            .first()
            .and_then(|m| codec::parse(m))
            .map(|p| p.payload)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SessionError {
    #[error("no reply from the NT")]
    Timeout,
    #[error("NT not responding")]
    Unresponsive,
    /// The NT answers its version but not this read: what it asked about
    /// has probably gone (a slot, as the preset changed).
    #[error("the NT did not answer this read (its preset may have just changed)")]
    NoReply,
    #[error("NT port closed")]
    Closed,
    #[error("refused: {0}")]
    Refused(&'static str),
    #[error("NT error: {0}")]
    Nt(String),
    #[error("MIDI send failed: {0}")]
    Send(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Health {
    Responsive,
    Unresponsive,
    Closed,
}

/// Snapshot of a session's connection state, updated atomically so watchers
/// never miss a rapid `Responsive -> Unresponsive -> Responsive` round-trip or
/// a reboot that attaches new ports before the old input closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SessionState {
    pub health: Health,
    /// Bumped on every health transition and port reattachment.
    pub transition: u64,
    /// Bumped each time new ports are attached.
    pub ports: u64,
}

type Done = oneshot::Sender<Result<Reply, SessionError>>;
type BatchDone = oneshot::Sender<Result<Vec<Reply>, SessionError>>;
type OnSent = Box<dyn FnOnce() + Send>;

enum JobKind {
    Single {
        req: Request,
        done: Done,
        on_sent: Option<OnSent>,
    },
    Batch {
        reqs: Vec<(u8, Vec<u8>)>,
        done: BatchDone,
    },
}

struct Job {
    prio: Priority,
    kind: JobKind,
}

impl Job {
    fn is_normal(&self) -> bool {
        match &self.kind {
            JobKind::Single { req, .. } => matches!(req.kind, Kind::Normal { .. } | Kind::Raw(_)),
            JobKind::Batch { .. } => true,
        }
    }

    fn is_closed(&self) -> bool {
        match &self.kind {
            JobKind::Single { done, .. } => done.is_closed(),
            JobKind::Batch { done, .. } => done.is_closed(),
        }
    }

    fn fail(self, err: SessionError) {
        match self.kind {
            JobKind::Single { done, .. } => {
                let _ = done.send(Err(err));
            }
            JobKind::Batch { done, .. } => {
                let _ = done.send(Err(err));
            }
        }
    }
}

/// A handle to one NT's session. Cheap to clone.
#[derive(Clone)]
pub struct Session {
    jobs: mpsc::UnboundedSender<Job>,
    /// Hotplug port attach/detach notifications.
    attach: mpsc::UnboundedSender<PortAction>,
    state: watch::Receiver<SessionState>,
    /// Since when a long operation (an SD download) has held the queue.
    busy: watch::Receiver<Option<std::time::SystemTime>>,
    id: watch::Receiver<u8>,
    other: broadcast::Sender<MidiMessage>,
    /// Counts requests that may change the SD card, whoever sent them.
    card: Arc<AtomicU64>,
    pipeline_window: usize,
}

impl Session {
    /// Start a session without an external port guard (for tests).
    #[cfg(test)]
    pub(crate) fn spawn(
        out: Box<dyn MidiOut>,
        input: mpsc::UnboundedReceiver<Vec<u8>>,
        sysex_id: u8,
        cfg: SessionConfig,
    ) -> Session {
        Session::spawn_guarded(out, input, None, sysex_id, cfg)
    }

    /// Start a session owning an optional platform input guard.
    pub(crate) fn spawn_guarded(
        out: Box<dyn MidiOut>,
        input: mpsc::UnboundedReceiver<Vec<u8>>,
        guard: Option<Box<dyn Send + 'static>>,
        sysex_id: u8,
        cfg: SessionConfig,
    ) -> Session {
        let sysex_id = sysex_id & 0x7F;
        let (jobs, jobs_rx) = mpsc::unbounded_channel();
        let (attach, attach_rx) = mpsc::unbounded_channel();
        let (state_tx, state) = watch::channel(SessionState {
            health: Health::Responsive,
            transition: 0,
            ports: 0,
        });
        let (id_tx, id) = watch::channel(sysex_id);
        let (busy_tx, busy) = watch::channel(None);
        let (other, _) = broadcast::channel(1024);
        let card = Arc::new(AtomicU64::new(0));
        let pipeline_window = cfg.pipeline_window.max(1);
        let task = Task {
            card: card.clone(),
            out,
            input,
            _guard: guard,
            input_closed: false,
            pending_attach: None,
            framer: Framer::default(),
            pending: VecDeque::new(),
            last_sysex_rx: Instant::now(),
            jobs_rx,
            attach_rx,
            client: VecDeque::new(),
            background: VecDeque::new(),
            cfg,
            id: sysex_id,
            id_tx,
            state_tx,
            busy_tx,
            other: other.clone(),
            last_write: None,
            long_next: false,
            hold_until: None,
            last_ping: Instant::now(),
            failed_pings: 0,
        };
        tokio::spawn(task.run());
        Session {
            jobs,
            attach,
            state,
            busy,
            id,
            other,
            card,
            pipeline_window,
        }
    }

    /// Counts the requests sent so far that may change the SD card (saves,
    /// uploads, deletes, renames, remounts, reboots) from any client, and
    /// the NT's returns. A file read with no change since is current: the
    /// queue runs one request at a time.
    pub(crate) fn card_changes(&self) -> u64 {
        self.card.load(Ordering::SeqCst)
    }

    /// Give a session whose NT went away the ports of its return. Requests
    /// sent while it was gone have failed; new ones go to the new ports.
    #[cfg(test)]
    pub(crate) fn attach(&self, out: Box<dyn MidiOut>, input: mpsc::UnboundedReceiver<Vec<u8>>) {
        self.attach_guarded(out, input, None);
    }

    pub(crate) fn attach_guarded(
        &self,
        out: Box<dyn MidiOut>,
        input: mpsc::UnboundedReceiver<Vec<u8>>,
        guard: Option<Box<dyn Send + 'static>>,
    ) {
        let _ = self
            .attach
            .send(PortAction::Attach(Port { out, input, guard }));
    }

    /// Close this session's current MIDI ports and mark the NT absent until
    /// `platform::reopen` attaches new ones.
    pub fn detach(&self) {
        let _ = self.attach.send(PortAction::Detach);
    }

    /// Since when a long operation has held the NT's queue: until it ends,
    /// nothing else reaches the NT and the model is not kept fresh.
    pub(crate) fn busy_since(&self) -> Option<std::time::SystemTime> {
        *self.busy.borrow()
    }

    pub async fn request(&self, req: Request, prio: Priority) -> Result<Reply, SessionError> {
        self.submit(req, prio)
            .await
            .unwrap_or(Err(SessionError::Closed))
    }

    /// Queue a request now and wait for its reply later: requests submitted
    /// one after another are sent in that order. Dropping the receiver
    /// before the request is sent cancels it.
    pub(crate) fn submit(
        &self,
        req: Request,
        prio: Priority,
    ) -> oneshot::Receiver<Result<Reply, SessionError>> {
        self.submit_notifying(req, prio, None)
    }

    /// Maximum pipelined reads kept in flight per batch.
    pub(crate) fn pipeline_window(&self) -> usize {
        self.pipeline_window
    }

    /// Execute a batch of idempotent read requests pipelined in flight (up to
    /// `SessionConfig::pipeline_window`), returning one `Reply` per request in
    /// the original order. For `ReplyClass::Maybe` reads (`0x50`, `0x55`),
    /// appends a `0x22` sentinel so silent replies finish in one round-trip
    /// instead of waiting out the `MAYBE_WINDOW` timeout. Falls back to
    /// sequential `run_normal` (with retry and ping) if the pipeline stalls.
    pub(crate) async fn read_batch(
        &self,
        reqs: Vec<(u8, Vec<u8>)>,
        prio: Priority,
    ) -> Result<Vec<Reply>, SessionError> {
        if reqs.is_empty() {
            return Ok(Vec::new());
        }
        let (done, rx) = oneshot::channel();
        if let Err(e) = self.jobs.send(Job {
            prio,
            kind: JobKind::Batch { reqs, done },
        }) {
            e.0.fail(SessionError::Closed);
        }
        rx.await.unwrap_or(Err(SessionError::Closed))
    }

    /// Like `submit`, but runs `on_sent` once the request has been written on
    /// the MIDI output even if the caller drops the reply receiver afterwards.
    pub(crate) fn submit_notifying(
        &self,
        req: Request,
        prio: Priority,
        on_sent: Option<OnSent>,
    ) -> oneshot::Receiver<Result<Reply, SessionError>> {
        let (done, rx) = oneshot::channel();
        if let Err(e) = self.jobs.send(Job {
            prio,
            kind: JobKind::Single { req, done, on_sent },
        }) {
            e.0.fail(SessionError::Closed);
        }
        rx
    }

    /// Change the SysEx ID the session addresses (after discovery).
    pub async fn set_sysex_id(&self, id: u8) -> Result<(), SessionError> {
        self.request(Request::set_id(id & 0x7F), Priority::Client)
            .await
            .map(|_| ())
    }

    pub fn sysex_id(&self) -> u8 {
        *self.id.borrow()
    }

    pub fn health(&self) -> Health {
        self.state.borrow().health
    }

    pub(crate) fn watch_state(&self) -> watch::Receiver<SessionState> {
        self.state.clone()
    }

    /// Messages from the NT that answered no request: CCs, notes, clock, and
    /// Lua output that arrived late.
    pub(crate) fn subscribe(&self) -> broadcast::Receiver<MidiMessage> {
        self.other.subscribe()
    }
}

enum Step {
    Msg(MidiMessage),
    Progress,
    Timeout,
    Closed,
}

enum Wait {
    Fixed(Duration),
    /// Up to `first` for the first bytes; then the deadline moves while
    /// bytes keep arriving, up to `total`.
    Idle {
        first: Duration,
        idle: Duration,
        total: Duration,
    },
}

struct Task {
    card: Arc<AtomicU64>,
    out: Box<dyn MidiOut>,
    input: mpsc::UnboundedReceiver<Vec<u8>>,
    _guard: Option<Box<dyn Send + 'static>>,
    input_closed: bool,
    /// New ports received while an in-flight request was still cancelling.
    pending_attach: Option<Port>,
    framer: Framer,
    pending: VecDeque<MidiMessage>,
    last_sysex_rx: Instant,
    jobs_rx: mpsc::UnboundedReceiver<Job>,
    attach_rx: mpsc::UnboundedReceiver<PortAction>,
    client: VecDeque<Job>,
    background: VecDeque<Job>,
    cfg: SessionConfig,
    id: u8,
    id_tx: watch::Sender<u8>,
    busy_tx: watch::Sender<Option<std::time::SystemTime>>,
    state_tx: watch::Sender<SessionState>,
    other: broadcast::Sender<MidiMessage>,
    last_write: Option<Instant>,
    long_next: bool,
    /// Nothing is sent before this (after an SD remount).
    hold_until: Option<Instant>,
    last_ping: Instant,
    failed_pings: u32,
}

impl Task {
    async fn run(mut self) {
        loop {
            if let Some(port) = self.pending_attach.take() {
                self.reattach(port);
                continue;
            }
            if let Ok(action) = self.attach_rx.try_recv() {
                self.apply_port_action(action);
                continue;
            }
            if self.input_closed {
                self.set_health(Health::Closed);
                self.fail_queued(SessionError::Closed, true);
                tokio::select! {
                    job = self.jobs_rx.recv() => match job {
                        Some(job) => {
                            job.fail(SessionError::Closed);
                            continue;
                        }
                        None => return,
                    },
                    Some(action) = self.attach_rx.recv() => self.apply_port_action(action),
                }
                continue;
            }
            while let Ok(job) = self.jobs_rx.try_recv() {
                self.enqueue(job);
            }
            if let Some(job) = self.next_job() {
                self.run_job(job).await;
                continue;
            }
            // Deliver any messages that arrived in the same USB chunk after
            // the last job's reply before going idle.
            while let Some(m) = self.pending.pop_front() {
                self.unsolicited(m);
            }
            let unresponsive = self.health() == Health::Unresponsive;
            let ping_at = self.last_ping + self.cfg.ping_interval;
            tokio::select! {
                job = self.jobs_rx.recv() => match job {
                    Some(job) => self.enqueue(job),
                    None => return,
                },
                bytes = self.input.recv() => match bytes {
                    Some(bytes) => {
                        self.frame(&bytes);
                        while let Some(m) = self.pending.pop_front() {
                            self.unsolicited(m);
                        }
                    }
                    None => self.close_input(),
                },
                Some(action) = self.attach_rx.recv() => self.apply_port_action(action),
                _ = sleep_until(ping_at), if unresponsive => self.ping().await,
            }
        }
    }

    fn apply_port_action(&mut self, action: PortAction) {
        match action {
            PortAction::Attach(port) => self.reattach(port),
            PortAction::Detach => self.detach_port(),
        }
    }

    fn detach_port(&mut self) {
        self._guard = None;
        self.close_input();
    }

    fn health(&self) -> Health {
        self.state_tx.borrow().health
    }

    /// New ports: whatever was waiting on the old ones fails as absent, and
    /// watchers of `state` learn of the new connection atomically even if they
    /// never saw the session closed (a reboot takes the NT away for ~250 ms).
    fn reattach(&mut self, port: Port) {
        self.fail_queued(SessionError::Closed, true);
        // Away, the card may have changed (USB storage, another host).
        self.card.fetch_add(1, Ordering::SeqCst);
        self.out = port.out;
        self.input = port.input;
        self._guard = port.guard;
        self.input_closed = false;
        self.framer = Framer::default();
        self.pending.clear();
        self.failed_pings = 0;
        self.last_write = None;
        self.long_next = false;
        self.hold_until = None;
        self.last_ping = Instant::now();
        self.busy_tx.send_replace(None);
        info!(sysex_id = self.id, "NT ports attached again");
        self.state_tx.send_modify(|cur| {
            if cur.health != Health::Responsive {
                info!(
                    from = ?cur.health,
                    to = ?Health::Responsive,
                    sysex_id = self.id,
                    "NT health changed"
                );
            }
            cur.health = Health::Responsive;
            cur.transition += 1;
            cur.ports += 1;
        });
    }

    fn set_health(&self, h: Health) {
        self.state_tx.send_if_modified(|cur| {
            if cur.health == h {
                return false;
            }
            info!(from = ?cur.health, to = ?h, sysex_id = self.id, "NT health changed");
            cur.health = h;
            cur.transition += 1;
            true
        });
    }

    fn enqueue(&mut self, job: Job) {
        // Raw messages too: a stream of them (clock from a tunnel client)
        // would keep the session from ever pinging.
        if job.is_normal() && self.health() == Health::Unresponsive {
            job.fail(SessionError::Unresponsive);
            return;
        }
        match job.prio {
            Priority::Client => self.client.push_back(job),
            Priority::Background => self.background.push_back(job),
        }
    }

    fn next_job(&mut self) -> Option<Job> {
        self.client
            .pop_front()
            .or_else(|| self.background.pop_front())
    }

    /// Fail queued jobs; with `all`, probes and ID changes too.
    fn fail_queued(&mut self, err: SessionError, all: bool) {
        while let Ok(job) = self.jobs_rx.try_recv() {
            match job.prio {
                Priority::Client => self.client.push_back(job),
                Priority::Background => self.background.push_back(job),
            }
        }
        for q in [&mut self.client, &mut self.background] {
            let mut keep = VecDeque::new();
            for job in q.drain(..) {
                if all || job.is_normal() {
                    job.fail(err.clone());
                } else {
                    keep.push_back(job);
                }
            }
            *q = keep;
        }
    }

    fn close_input(&mut self) {
        self.input_closed = true;
        if let Some(d) = self.framer.reset() {
            warn!(?d, "partial SysEx discarded: port closed");
        }
    }

    fn frame(&mut self, bytes: &[u8]) {
        let before = self.framer.sysex_bytes();
        let pending = &mut self.pending;
        self.framer.push_with(
            bytes,
            |m| pending.push_back(m),
            |d| match d {
                Discard::Aborted { len } => {
                    warn!(len, "partial SysEx discarded: status byte arrived first")
                }
                Discard::Oversize { len } => warn!(len, "SysEx over the size limit discarded"),
            },
        );
        // Only SysEx bytes count as activity: MIDI clock or CCs (even mid-SysEx)
        // must not hold off a timeout or settling.
        if self.framer.sysex_bytes() != before {
            self.last_sysex_rx = Instant::now();
        }
    }

    /// A message that answers no request.
    fn unsolicited(&self, m: MidiMessage) {
        if let MidiMessage::Sysex(bytes) = &m
            && let Some(p) = codec::parse(bytes)
            && p.cmd != 0x09
        {
            debug!(cmd = p.cmd, len = bytes.len(), "stray NT reply dropped");
            return;
        }
        // Every short message from the NT, but clock and active sensing
        // (RUST_LOG=nt_bridge::session=trace).
        if let MidiMessage::Short(b) = &m
            && !matches!(b.first(), Some(0xF8 | 0xFE))
        {
            trace!(bytes = format_args!("{b:02X?}"), "received");
        }
        let _ = self.other.send(m);
    }

    async fn step(&mut self, deadline: Instant) -> Step {
        if let Some(m) = self.pending.pop_front() {
            return Step::Msg(m);
        }
        if self.input_closed {
            return Step::Closed;
        }
        tokio::select! {
            biased;
            Some(action) = self.attach_rx.recv() => {
                match action {
                    PortAction::Detach => self.detach_port(),
                    PortAction::Attach(port) => {
                        self.pending_attach = Some(port);
                        self.detach_port();
                    }
                }
                Step::Closed
            }
            r = timeout_at(deadline, self.input.recv()) => match r {
                Err(_) => Step::Timeout,
                Ok(None) => {
                    self.close_input();
                    Step::Closed
                }
                Ok(Some(bytes)) => {
                    self.frame(&bytes);
                    Step::Progress
                }
            }
        }
    }

    /// Wait for a reply from SysEx ID `id` matching `expect`.
    async fn await_match(&mut self, id: u8, expect: &Expect, wait: Wait) -> Option<Vec<u8>> {
        let start = Instant::now();
        let sysex_at_start = self.framer.sysex_bytes();
        loop {
            let deadline = match wait {
                Wait::Fixed(d) => start + d,
                // The download is one SysEx: while bytes of a new frame are
                // arriving, the gap limit applies; until then, the first-bytes
                // limit applies (even if a stale partial SysEx predates `start`).
                Wait::Idle { first, idle, total } => {
                    let by = if self.framer.in_sysex() && self.framer.sysex_bytes() > sysex_at_start
                    {
                        self.last_sysex_rx.max(start) + idle
                    } else {
                        start + first
                    };
                    by.min(start + total)
                }
            };
            match self.step(deadline).await {
                Step::Msg(MidiMessage::Sysex(bytes)) => {
                    if codec::parse(&bytes).is_some_and(|p| p.id == id && expect.matches(&p)) {
                        return Some(bytes);
                    }
                    self.unsolicited(MidiMessage::Sysex(bytes));
                }
                Step::Msg(m) => self.unsolicited(m),
                Step::Progress => {}
                Step::Timeout | Step::Closed => return None,
            }
        }
    }

    /// Hand everything already received to subscribers (stray NT replies are
    /// dropped), so nothing that arrived earlier can answer the next request.
    fn flush(&mut self) {
        loop {
            match self.input.try_recv() {
                Ok(bytes) => self.frame(&bytes),
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    self.close_input();
                    break;
                }
            }
        }
        while let Some(m) = self.pending.pop_front() {
            self.unsolicited(m);
        }
    }

    /// After a timeout: wait until no SysEx has arrived for `settle_quiet`
    /// (at most `settle_max`), discarding late replies (spec §4.3).
    async fn settle(&mut self) {
        let start = Instant::now();
        let cap = start + self.cfg.settle_max;
        loop {
            let deadline = (self.last_sysex_rx.max(start) + self.cfg.settle_quiet).min(cap);
            match self.step(deadline).await {
                Step::Msg(MidiMessage::Sysex(bytes)) if codec::parse(&bytes).is_some() => {
                    debug!(len = bytes.len(), "late reply discarded while settling");
                }
                Step::Msg(m) => self.unsolicited(m),
                Step::Progress => {}
                Step::Timeout | Step::Closed => return,
            }
        }
    }

    async fn send_bytes(
        &mut self,
        cmd: Option<u8>,
        bytes: &[u8],
        paced: bool,
    ) -> Result<(), SessionError> {
        self.hold().await;
        if paced && let Some(t) = self.last_write {
            sleep_until(t + self.cfg.write_gap).await;
        }
        self.flush();
        if self.input_closed {
            return Err(SessionError::Closed);
        }
        // Every message on the wire (RUST_LOG=nt_bridge::session=trace).
        match cmd {
            Some(c) => trace!(cmd = format_args!("{c:#04x}"), len = bytes.len(), "sent"),
            None => trace!(len = bytes.len(), "sent raw"),
        }
        self.out.send(bytes).map_err(SessionError::Send)?;
        if paced {
            self.last_write = Some(Instant::now());
        }
        Ok(())
    }

    async fn send(
        &mut self,
        id: u8,
        cmd: u8,
        payload: &[u8],
        is_write: bool,
    ) -> Result<(), SessionError> {
        let m = codec::build(id, cmd, payload);
        self.send_bytes(Some(cmd), &m, is_write).await
    }

    /// Wait out a hold (after an SD remount), passing on what arrives
    /// meanwhile.
    async fn hold(&mut self) {
        let Some(t) = self.hold_until.take() else {
            return;
        };
        while !self.input_closed {
            match self.step(t).await {
                Step::Msg(m) => self.unsolicited(m),
                Step::Progress => {}
                Step::Timeout | Step::Closed => return,
            }
        }
    }

    async fn send_raw(&mut self, bytes: &[u8]) -> Result<(), SessionError> {
        self.send_bytes(None, bytes, true).await
    }

    /// Write one framed SysEx directly to the MIDI output without flushing
    /// incoming replies (used inside a pipelined read batch after the initial
    /// hold + flush).
    fn send_pipelined(&mut self, id: u8, cmd: u8, payload: &[u8]) -> Result<(), SessionError> {
        if self.input_closed {
            return Err(SessionError::Closed);
        }
        let m = codec::build(id, cmd, payload);
        trace!(cmd = format_args!("{cmd:#04x}"), len = m.len(), "sent");
        self.out.send(&m).map_err(SessionError::Send)
    }

    async fn run_job(&mut self, job: Job) {
        if job.is_closed() {
            debug!("request dropped by its client before it was sent");
            return;
        }
        match job.kind {
            JobKind::Single {
                req,
                done,
                mut on_sent,
            } => {
                let result = match req.kind {
                    Kind::SetId(id) => {
                        let id = id & 0x7F;
                        if self.health() == Health::Unresponsive {
                            self.recovered(id);
                        } else {
                            self.id = id;
                            self.id_tx.send_replace(id);
                        }
                        Ok(Reply::default())
                    }
                    Kind::Probe { id, timeout } => {
                        let t = timeout.unwrap_or(self.cfg.probe_timeout);
                        match self.probe(id, t).await {
                            Some(r) => Ok(r),
                            None if self.input_closed => Err(SessionError::Closed),
                            None => Err(SessionError::Timeout),
                        }
                    }
                    Kind::Normal {
                        cmd,
                        payload,
                        tunnel,
                    } => {
                        let mut sent = false;
                        let r = self.run_normal(cmd, &payload, tunnel, &mut sent).await;
                        if sent && let Some(f) = on_sent.take() {
                            f();
                        }
                        if sd::is_remount_ok(
                            cmd,
                            &payload,
                            r.as_ref().ok().and_then(Reply::payload),
                        ) {
                            self.hold_until = Some(Instant::now() + self.cfg.remount_settle);
                        }
                        r
                    }
                    Kind::Raw(bytes) => {
                        let r = self.send_raw(&bytes).await.map(|_| Reply::default());
                        if r.is_ok()
                            && let Some(f) = on_sent.take()
                        {
                            f();
                        }
                        r
                    }
                };
                let _ = done.send(result);
            }
            JobKind::Batch { reqs, done } => {
                let result = self.run_batch(&reqs).await;
                let _ = done.send(result);
            }
        }
    }

    /// Run a batch of read requests (`Single` or `Maybe`) using a bounded
    /// in-flight sliding window. If any request is `Maybe`, frames chunks with
    /// a trailing `0x22` sentinel so silent replies finish immediately instead
    /// of waiting out `MAYBE_WINDOW`. On any timeout, settles and falls back
    /// to sequential `run_normal` for unanswered requests so retry / `NoReply`
    /// / `Unresponsive` semantics remain exact.
    async fn run_batch(&mut self, reqs: &[(u8, Vec<u8>)]) -> Result<Vec<Reply>, SessionError> {
        let window = self.cfg.pipeline_window.max(1);
        let mut expects: Vec<(Expect, bool)> = Vec::with_capacity(reqs.len());
        let mut has_maybe = false;
        let mut all_pipelinable = true;
        for (cmd, payload) in reqs {
            if *cmd == 0x7A || *cmd == 0x22 || codec::is_forbidden(*cmd, payload) {
                all_pipelinable = false;
                break;
            }
            match codec::reply_class(*cmd, payload) {
                ReplyClass::Single(e) => expects.push((e, false)),
                ReplyClass::Maybe { expect, .. } => {
                    has_maybe = true;
                    expects.push((expect, true));
                }
                _ => {
                    all_pipelinable = false;
                    break;
                }
            }
        }
        if !all_pipelinable || (window <= 1 && !has_maybe) {
            let mut out = Vec::with_capacity(reqs.len());
            for (cmd, payload) in reqs {
                let mut sent = false;
                out.push(self.run_normal(*cmd, payload, false, &mut sent).await?);
            }
            return Ok(out);
        }

        self.hold().await;
        self.flush();
        if self.input_closed {
            return Err(SessionError::Closed);
        }

        let id = self.id;
        let mut results: Vec<Option<Reply>> = vec![None; reqs.len()];
        let mut timed_out = false;

        if has_maybe {
            // Sentinel-framed chunks: every answering Maybe replies before
            // the trailing 0x22 version reply (0x32), so silent items return
            // empty in ~1-2 ms instead of waiting 200 ms each.
            let chunk_size = window.saturating_sub(1).max(1);
            let sentinel = Expect::new(0x32, &[]);
            for chunk_start in (0..reqs.len()).step_by(chunk_size) {
                let chunk_end = (chunk_start + chunk_size).min(reqs.len());
                let mut in_flight: VecDeque<(usize, &Expect)> =
                    VecDeque::with_capacity(chunk_end - chunk_start);
                for i in chunk_start..chunk_end {
                    let (cmd, payload) = &reqs[i];
                    self.send_pipelined(id, *cmd, payload)?;
                    in_flight.push_back((i, &expects[i].0));
                }
                self.send_pipelined(id, 0x22, &[])?;

                let mut timeout = if self.long_next {
                    self.cfg.structural_timeout
                } else {
                    self.cfg.reply_timeout
                };
                let mut last_progress = Instant::now();
                let mut sentinel_seen = false;
                while !sentinel_seen {
                    match self.step(last_progress + timeout).await {
                        Step::Msg(MidiMessage::Sysex(bytes)) => {
                            if let Some(p) = codec::parse(&bytes)
                                && p.id == id
                            {
                                if sentinel.matches(&p) {
                                    sentinel_seen = true;
                                    self.long_next = false;
                                    continue;
                                }
                                if let Some(pos) = in_flight.iter().position(|(_, e)| e.matches(&p))
                                {
                                    let (idx, _) = in_flight.remove(pos).unwrap();
                                    results[idx] = Some(Reply {
                                        messages: vec![bytes],
                                    });
                                    self.long_next = false;
                                    timeout = self.cfg.reply_timeout;
                                    last_progress = Instant::now();
                                    continue;
                                }
                            }
                            self.unsolicited(MidiMessage::Sysex(bytes));
                        }
                        Step::Msg(m) => self.unsolicited(m),
                        Step::Progress => {}
                        Step::Closed => return Err(SessionError::Closed),
                        Step::Timeout => {
                            timed_out = true;
                            break;
                        }
                    }
                }
                if timed_out {
                    break;
                }
                // Any Maybe still in flight before the sentinel is confirmed silent.
                for (idx, _) in in_flight {
                    if expects[idx].1 {
                        results[idx] = Some(Reply::default());
                    }
                }
            }
        } else {
            let mut in_flight: VecDeque<(usize, &Expect)> = VecDeque::with_capacity(window);
            let mut next_send = 0usize;
            let mut received = 0usize;
            let mut timeout = if self.long_next {
                self.cfg.structural_timeout
            } else {
                self.cfg.reply_timeout
            };
            let mut last_progress = Instant::now();

            while received < reqs.len() {
                while in_flight.len() < window && next_send < reqs.len() {
                    let (cmd, payload) = &reqs[next_send];
                    self.send_pipelined(id, *cmd, payload)?;
                    in_flight.push_back((next_send, &expects[next_send].0));
                    next_send += 1;
                }
                match self.step(last_progress + timeout).await {
                    Step::Msg(MidiMessage::Sysex(bytes)) => {
                        if let Some(p) = codec::parse(&bytes)
                            && p.id == id
                            && let Some(pos) = in_flight.iter().position(|(_, e)| e.matches(&p))
                        {
                            let (idx, _) = in_flight.remove(pos).unwrap();
                            results[idx] = Some(Reply {
                                messages: vec![bytes],
                            });
                            received += 1;
                            self.long_next = false;
                            timeout = self.cfg.reply_timeout;
                            last_progress = Instant::now();
                            continue;
                        }
                        self.unsolicited(MidiMessage::Sysex(bytes));
                    }
                    Step::Msg(m) => self.unsolicited(m),
                    Step::Progress => {}
                    Step::Closed => return Err(SessionError::Closed),
                    Step::Timeout => {
                        timed_out = true;
                        break;
                    }
                }
            }
        }

        // Fall back to sequential run_normal for any remaining unanswered items
        // so retry, NoReply, and Unresponsive health transitions are exact.
        if timed_out || results.iter().any(Option::is_none) {
            if timed_out {
                warn!(
                    got = results.iter().filter(|r| r.is_some()).count(),
                    total = reqs.len(),
                    "pipelined read batch timed out; falling back to sequential"
                );
                self.settle().await;
            }
            for (idx, (cmd, payload)) in reqs.iter().enumerate() {
                if results[idx].is_none() {
                    let mut sent = false;
                    results[idx] = Some(self.run_normal(*cmd, payload, false, &mut sent).await?);
                }
            }
        }

        Ok(results.into_iter().map(Option::unwrap).collect())
    }

    async fn probe(&mut self, id: u8, timeout: Duration) -> Option<Reply> {
        self.send(id, 0x22, &[], false).await.ok()?;
        let m = self
            .await_match(id, &Expect::new(0x32, &[]), Wait::Fixed(timeout))
            .await?;
        Some(Reply { messages: vec![m] })
    }

    async fn run_normal(
        &mut self,
        cmd: u8,
        payload: &[u8],
        tunnel: bool,
        sent: &mut bool,
    ) -> Result<Reply, SessionError> {
        if codec::is_forbidden(cmd, payload) {
            return Err(SessionError::Refused("reboot to bootloader"));
        }
        let id = self.id;
        let class = if tunnel {
            codec::tunnel_reply_class(cmd, payload)
        } else {
            codec::reply_class(cmd, payload)
        };
        let waits = matches!(class, ReplyClass::Single(_));
        let read = waits && cmd != 0x7A;
        let timeout = if waits && self.long_next {
            self.cfg.structural_timeout
        } else {
            self.cfg.reply_timeout
        };
        let mut card_bumped = false;
        let attempts = if read { 2 } else { 1 };
        for attempt in 1..=attempts {
            self.send(id, cmd, payload, class == ReplyClass::None)
                .await?;
            *sent = true;
            if !card_bumped && sd::changes_card(cmd, payload) {
                self.card.fetch_add(1, Ordering::SeqCst);
                card_bumped = true;
            }
            if waits {
                self.long_next = false;
            }
            if codec::is_structural_write(cmd) {
                self.long_next = true;
            }
            let got = match &class {
                ReplyClass::None => return Ok(Reply::default()),
                ReplyClass::Single(expect) => {
                    let download = cmd == 0x7A && payload.first() == Some(&sd::op::DOWNLOAD);
                    let wait = if download {
                        self.busy_tx
                            .send_replace(Some(std::time::SystemTime::now()));
                        Wait::Idle {
                            first: self.cfg.sd_timeout,
                            idle: self.cfg.download_idle,
                            total: self.cfg.download_total,
                        }
                    } else if cmd == 0x7A {
                        Wait::Fixed(self.cfg.sd_timeout)
                    } else {
                        Wait::Fixed(timeout)
                    };
                    let m = self.await_match(id, expect, wait).await;
                    if download {
                        self.busy_tx.send_replace(None);
                    }
                    m.map(|m| Reply { messages: vec![m] })
                }
                ReplyClass::Maybe { expect, window } => {
                    let m = self.await_match(id, expect, Wait::Fixed(*window)).await;
                    return self.at_most_one(m);
                }
                ReplyClass::Optional {
                    cmd: out_cmd,
                    window,
                } => {
                    let reply = self.collect(id, *out_cmd, *window).await;
                    if reply.messages.is_empty() && self.input_closed {
                        return Err(SessionError::Closed);
                    }
                    return Ok(reply);
                }
                ReplyClass::Unknown { window } => {
                    let m = self
                        .await_match(id, &Expect::new(cmd, &[]), Wait::Fixed(*window))
                        .await;
                    return self.at_most_one(m);
                }
            };
            if let Some(reply) = got {
                return if tunnel {
                    Ok(reply)
                } else {
                    sd_error(cmd, reply)
                };
            }
            if self.input_closed {
                return Err(SessionError::Closed);
            }
            warn!(cmd, attempt, "no reply from NT");
            self.settle().await;
        }
        if read {
            // Unresponsive means not answering at all; a read about a slot
            // that has just gone is not answered either.
            if self.answers_ping(id).await {
                return Err(SessionError::NoReply);
            }
            if self.input_closed {
                return Err(SessionError::Closed);
            }
            self.mark_unresponsive();
            Err(SessionError::Unresponsive)
        } else {
            Err(SessionError::Timeout)
        }
    }

    /// A reply that may be absent; absence because the port closed is an error.
    fn at_most_one(&self, m: Option<Vec<u8>>) -> Result<Reply, SessionError> {
        match m {
            None if self.input_closed => Err(SessionError::Closed),
            m => Ok(Reply {
                messages: m.into_iter().collect(),
            }),
        }
    }

    async fn collect(&mut self, id: u8, cmd: u8, window: Duration) -> Reply {
        let deadline = Instant::now() + window;
        let mut messages = Vec::new();
        loop {
            match self.step(deadline).await {
                Step::Msg(MidiMessage::Sysex(bytes)) => {
                    if codec::parse(&bytes).is_some_and(|p| p.id == id && p.cmd == cmd) {
                        messages.push(bytes);
                    } else {
                        self.unsolicited(MidiMessage::Sysex(bytes));
                    }
                }
                Step::Msg(m) => self.unsolicited(m),
                Step::Progress => {}
                Step::Timeout | Step::Closed => return Reply { messages },
            }
        }
    }

    fn mark_unresponsive(&mut self) {
        self.set_health(Health::Unresponsive);
        self.fail_queued(SessionError::Unresponsive, false);
        self.last_ping = Instant::now();
        self.failed_pings = 0;
    }

    async fn answers_ping(&mut self, id: u8) -> bool {
        self.probe(id, self.cfg.reply_timeout).await.is_some()
    }

    /// While unresponsive: ping, and rescan SysEx IDs after repeated failures.
    async fn ping(&mut self) {
        self.last_ping = Instant::now();
        let id = self.id;
        if self.answers_ping(id).await {
            self.recovered(id);
            return;
        }
        self.failed_pings += 1;
        if self.failed_pings < self.cfg.pings_before_rescan {
            return;
        }
        self.failed_pings = 0;
        for candidate in codec::sysex_id_scan_order(Some(id)) {
            if self.input_closed {
                return;
            }
            if candidate != id
                && self
                    .probe(candidate, self.cfg.probe_timeout)
                    .await
                    .is_some()
            {
                info!(
                    old = id,
                    new = candidate,
                    "NT answers at a different SysEx ID"
                );
                self.recovered(candidate);
                return;
            }
        }
        self.last_ping = Instant::now();
    }

    fn recovered(&mut self, id: u8) {
        if id != self.id {
            self.id = id;
            self.id_tx.send_replace(id);
        }
        self.failed_pings = 0;
        self.set_health(Health::Responsive);
    }
}

/// `7A 01 <message>` completes an SD request as an error.
fn sd_error(cmd: u8, reply: Reply) -> Result<Reply, SessionError> {
    if cmd == 0x7A
        && let Some(p) = reply.payload()
        && p.first() == Some(&0x01)
    {
        return Err(SessionError::Nt(codec::cstr(&p[1..]).0));
    }
    Ok(reply)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    type Log = Arc<Mutex<Vec<(Instant, Vec<u8>)>>>;

    /// A fake NT: answers requests with `respond`, recording what it got.
    pub(crate) struct FakeNt {
        pub log: Log,
        /// Bytes "from the NT" that answer nothing (clock, CCs).
        pub inject: Injector,
        plug: Plug,
        to_nt: mpsc::UnboundedSender<Vec<u8>>,
        session: Session,
    }

    /// The fake NT's side of its USB port: empty while unplugged.
    pub(crate) type Plug = Arc<Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>>;

    #[derive(Clone)]
    pub(crate) struct Injector(Plug);

    impl Injector {
        pub fn send(&self, bytes: Vec<u8>) -> Result<(), &'static str> {
            match self.0.lock().unwrap().as_ref() {
                Some(tx) => tx.send(bytes).map_err(|_| "closed"),
                None => Err("unplugged"),
            }
        }
    }

    /// Pass as `nt_id` for a fake that leaves every SysEx ID to `respond`.
    pub(crate) const ANY_ID: u8 = 0xFF;

    struct FakeOut(mpsc::UnboundedSender<Vec<u8>>);

    impl MidiOut for FakeOut {
        fn send(&mut self, bytes: &[u8]) -> Result<(), String> {
            self.0.send(bytes.to_vec()).map_err(|e| e.to_string())
        }
    }

    /// `respond(id, cmd, payload, n)` returns `(delay, bytes)` replies, where
    /// `n` counts earlier requests with the same command.
    pub(crate) fn fake<F>(nt_id: u8, cfg: SessionConfig, respond: F) -> (Session, FakeNt)
    where
        F: Fn(u8, u8, &[u8], usize) -> Vec<(Duration, Vec<u8>)> + Send + 'static,
    {
        let (to_nt, mut nt_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (from_nt, input) = mpsc::unbounded_channel::<Vec<u8>>();
        let log: Log = Arc::default();
        let log2 = log.clone();
        let plug: Plug = Arc::new(Mutex::new(Some(from_nt)));
        let p2 = plug.clone();
        let to_nt2 = to_nt.clone();
        tokio::spawn(async move {
            while let Some(m) = nt_rx.recv().await {
                log2.lock().unwrap().push((Instant::now(), m.clone()));
                // Raw messages (tunnel pass-through) answer nothing.
                let Some(p) = codec::parse(&m) else { continue };
                let n = log2
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|e| codec::parse(&e.1).is_some_and(|q| q.cmd == p.cmd))
                    .count()
                    - 1;
                if nt_id != ANY_ID && p.id != nt_id {
                    continue;
                }
                for (delay, bytes) in respond(p.id, p.cmd, p.payload, n) {
                    let Some(tx) = p2.lock().unwrap().clone() else {
                        continue;
                    };
                    tokio::spawn(async move {
                        tokio::time::sleep(delay).await;
                        let _ = tx.send(bytes);
                    });
                }
            }
        });
        let session = Session::spawn(Box::new(FakeOut(to_nt)), input, 0, cfg);
        let nt = FakeNt {
            log,
            inject: Injector(plug.clone()),
            plug,
            to_nt: to_nt2,
            session: session.clone(),
        };
        (session, nt)
    }

    pub(crate) fn now(id: u8, cmd: u8, payload: &[u8]) -> Vec<(Duration, Vec<u8>)> {
        vec![(Duration::ZERO, codec::build(id, cmd, payload))]
    }

    impl FakeNt {
        /// Pull the USB cable: the session's input closes.
        pub fn unplug(&self) {
            self.plug.lock().unwrap().take();
        }

        /// Plug it back in, as the Bridge's hotplug watcher would.
        pub fn replug(&self) {
            let (tx, input) = mpsc::unbounded_channel();
            *self.plug.lock().unwrap() = Some(tx);
            self.session
                .attach(Box::new(FakeOut(self.to_nt.clone())), input);
        }

        /// Commands of the NT SysEx sent, in order.
        pub fn cmds(&self) -> Vec<u8> {
            self.log
                .lock()
                .unwrap()
                .iter()
                .filter_map(|(_, m)| codec::parse(m).map(|p| p.cmd))
                .collect()
        }

        /// Everything sent, as sent.
        pub fn sent(&self) -> Vec<Vec<u8>> {
            self.log
                .lock()
                .unwrap()
                .iter()
                .map(|(_, m)| m.clone())
                .collect()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn reads_version() {
        let (s, _) = fake(0, SessionConfig::default(), |id, cmd, _, _| match cmd {
            0x22 => now(id, 0x32, b"v1.21.0beta\0Dec  5 2026\0"),
            _ => vec![],
        });
        let r = s
            .request(Request::new(0x22, &[]), Priority::Client)
            .await
            .unwrap();
        assert_eq!(codec::version_reply(r.payload().unwrap()).0, "v1.21.0beta");
    }

    #[tokio::test(start_paused = true)]
    async fn silence_retries_once_then_marks_unresponsive() {
        let (s, nt) = fake(0, SessionConfig::default(), |_, _, _, _| vec![]);
        let err = s
            .request(Request::new(0x60, &[]), Priority::Client)
            .await
            .unwrap_err();
        assert_eq!(err, SessionError::Unresponsive);
        assert_eq!(nt.cmds(), vec![0x60, 0x60, 0x22]);
        assert_eq!(s.health(), Health::Unresponsive);
        let err = s
            .request(Request::new(0x41, &[]), Priority::Client)
            .await
            .unwrap_err();
        assert_eq!(err, SessionError::Unresponsive);
        assert_eq!(
            nt.cmds(),
            vec![0x60, 0x60, 0x22],
            "edits and reads are refused while unresponsive"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_read_the_nt_ignores_while_answering_pings_is_no_reply() {
        // As for the header of a slot that has just gone.
        let (s, nt) = fake(0, SessionConfig::default(), |id, cmd, _, _| {
            if cmd == 0x22 {
                vec![(Duration::ZERO, codec::build(id, 0x32, b"v1.21.0\0x\0"))]
            } else {
                vec![]
            }
        });
        let err = s
            .request(Request::new(0x40, &[5]), Priority::Background)
            .await
            .unwrap_err();
        assert_eq!(err, SessionError::NoReply);
        assert_eq!(nt.cmds(), vec![0x40, 0x40, 0x22]);
        assert_eq!(s.health(), Health::Responsive);
    }

    #[tokio::test(start_paused = true)]
    async fn recovers_when_ping_answers() {
        let alive = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let a = alive.clone();
        let (s, _) = fake(0, SessionConfig::default(), move |id, cmd, _, _| {
            if !a.load(std::sync::atomic::Ordering::SeqCst) {
                return vec![];
            }
            match cmd {
                0x22 => now(id, 0x32, b"v1.21.0\0x\0"),
                0x60 => now(id, 0x60, &[13]),
                _ => vec![],
            }
        });
        assert!(
            s.request(Request::new(0x60, &[]), Priority::Client)
                .await
                .is_err()
        );
        alive.store(true, std::sync::atomic::Ordering::SeqCst);
        let mut h = s.watch_state();
        tokio::time::timeout(
            Duration::from_secs(5),
            h.wait_for(|s| s.health == Health::Responsive),
        )
        .await
        .unwrap()
        .unwrap();
        let r = s
            .request(Request::new(0x60, &[]), Priority::Client)
            .await
            .unwrap();
        assert_eq!(r.payload(), Some(&[13][..]));
    }

    #[tokio::test(start_paused = true)]
    async fn rescans_ids_when_nt_moves() {
        let cfg = SessionConfig {
            pings_before_rescan: 1,
            ..SessionConfig::default()
        };
        let (s, _) = fake(9, cfg, |id, cmd, _, _| {
            if cmd == 0x22 {
                now(id, 0x32, b"v1.21.0\0x\0")
            } else {
                vec![]
            }
        });
        assert!(
            s.request(Request::new(0x60, &[]), Priority::Client)
                .await
                .is_err()
        );
        let mut h = s.watch_state();
        tokio::time::timeout(
            Duration::from_secs(10),
            h.wait_for(|s| s.health == Health::Responsive),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(s.sysex_id(), 9);
    }

    #[tokio::test(start_paused = true)]
    async fn late_reply_is_discarded_while_settling() {
        let (s, nt) = fake(0, SessionConfig::default(), |id, cmd, _, n| {
            match (cmd, n) {
                (0x41, 0) => vec![(
                    Duration::from_millis(1050),
                    codec::build(id, 0x41, b"LATE\0"),
                )],
                (0x41, _) => now(id, 0x41, b"NOW\0"),
                _ => vec![],
            }
        });
        let r = s
            .request(Request::new(0x41, &[]), Priority::Client)
            .await
            .unwrap();
        assert_eq!(codec::cstr(r.payload().unwrap()).0, "NOW");
        assert_eq!(nt.cmds(), vec![0x41, 0x41]);
        assert_eq!(s.health(), Health::Responsive);
    }

    #[tokio::test(start_paused = true)]
    async fn client_work_goes_before_background() {
        let (s, nt) = fake(0, SessionConfig::default(), |id, cmd, p, _| {
            vec![(Duration::from_millis(50), codec::build(id, cmd, &p[..1]))]
        });
        let bg1 = s.request(Request::new(0x44, &[1]), Priority::Background);
        let later = async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let bg2 = s.request(Request::new(0x44, &[2]), Priority::Background);
            let c3 = async {
                tokio::task::yield_now().await;
                s.request(Request::new(0x44, &[3]), Priority::Client).await
            };
            tokio::join!(bg2, c3)
        };
        let (a, (b, c)) = tokio::join!(bg1, later);
        assert!(a.is_ok() && b.is_ok() && c.is_ok());
        let slots: Vec<u8> = nt.log.lock().unwrap().iter().map(|(_, m)| m[7]).collect();
        assert_eq!(slots, vec![1, 3, 2]);
    }

    #[tokio::test(start_paused = true)]
    async fn writes_are_paced() {
        let (s, nt) = fake(0, SessionConfig::default(), |_, _, _, _| vec![]);
        for v in 0..3 {
            let mut p = vec![0];
            p.extend(codec::encode16(2));
            p.extend(codec::encode16(v));
            s.request(Request::new(0x46, &p), Priority::Client)
                .await
                .unwrap();
        }
        let times: Vec<Instant> = nt.log.lock().unwrap().iter().map(|(t, _)| *t).collect();
        for w in times.windows(2) {
            assert!(w[1] - w[0] >= Duration::from_millis(2));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn structural_write_lengthens_next_timeout() {
        let (s, nt) = fake(0, SessionConfig::default(), |id, cmd, _, _| match cmd {
            0x60 => vec![(Duration::from_secs(3), codec::build(id, 0x60, &[14]))],
            _ => vec![],
        });
        s.request(Request::new(0x32, b"attn"), Priority::Client)
            .await
            .unwrap();
        let r = s
            .request(Request::new(0x60, &[]), Priority::Client)
            .await
            .unwrap();
        assert_eq!(r.payload(), Some(&[14][..]));
        assert_eq!(nt.cmds(), vec![0x32, 0x60]);
    }

    #[tokio::test(start_paused = true)]
    async fn maybe_reply_silence_is_not_a_failure() {
        let (s, nt) = fake(0, SessionConfig::default(), |id, cmd, p, _| {
            match (cmd, p[3]) {
                (0x50, 7) => now(id, 0x50, &[0, 0, 0, 7, b'h', b'i', 0]),
                _ => vec![],
            }
        });
        let r = s
            .request(Request::new(0x50, &[0, 0, 0, 1]), Priority::Client)
            .await
            .unwrap();
        assert!(r.messages.is_empty());
        let r = s
            .request(Request::new(0x50, &[0, 0, 0, 7]), Priority::Client)
            .await
            .unwrap();
        assert_eq!(r.messages.len(), 1);
        assert_eq!(nt.cmds(), vec![0x50, 0x50], "no retry for a maybe-reply");
        assert_eq!(s.health(), Health::Responsive);
    }

    #[tokio::test(start_paused = true)]
    async fn a_tunnel_request_gets_the_nts_sd_error_as_its_reply() {
        let (s, _) = fake(0, SessionConfig::default(), |id, cmd, _, _| match cmd {
            0x7A => now(id, 0x7A, b"\x01Unable to open file\0"),
            _ => vec![],
        });
        // All eight SD operations: list, download, delete, upload, rename,
        // remount, make directory, rescan.
        for op in 1u8..=8 {
            let p = [op, b'/', b'x', 0];
            let r = s
                .request(Request::tunnel(0x7A, &p), Priority::Client)
                .await
                .unwrap_or_else(|e| panic!("op {op}: {e}"));
            assert_eq!(
                r.payload(),
                Some(&b"\x01Unable to open file\0"[..]),
                "op {op}"
            );
            // Named requests still see it as an error.
            let e = s
                .request(Request::new(0x7A, &p), Priority::Client)
                .await
                .unwrap_err();
            assert_eq!(e, SessionError::Nt("Unable to open file".into()), "op {op}");
        }
        assert_eq!(s.health(), Health::Responsive);
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_optional_tunnel_request_waits_as_nt_helper_and_holds_up_nothing() {
        // The NT answers only its version; everything else is silent.
        let (s, nt) = fake(0, SessionConfig::default(), |id, cmd, _, _| match cmd {
            0x22 => now(id, 0x32, b"v1.21.0\0x\0"),
            _ => vec![],
        });
        let cases: [(u8, &[u8], u64); 6] = [
            (0x49, &[0, 0, 0, 1], 100),
            (0x4B, &[0, 0, 0, 1], 100),
            (0x59, &[1], 1000),
            (0x61, &[0], 500),
            (0x50, &[0, 0, 0, 1], 20),
            (0x7A, &[0x06, 0x00, 0x7A], 10_000),
        ];
        for (cmd, p, ms) in cases {
            let t = Instant::now();
            let r = s
                .request(Request::tunnel(cmd, p), Priority::Client)
                .await
                .unwrap_or_else(|e| panic!("{cmd:#x}: {e}"));
            assert!(r.messages.is_empty(), "{cmd:#x}");
            assert_eq!(t.elapsed(), Duration::from_millis(ms), "{cmd:#x}");
            // The next request is answered straight away (a remount that
            // goes unanswered holds nothing).
            let t = Instant::now();
            s.request(Request::new(0x22, &[]), Priority::Client)
                .await
                .unwrap();
            assert_eq!(t.elapsed(), Duration::ZERO, "after {cmd:#x}");
        }
        assert_eq!(s.health(), Health::Responsive);
        // Each sent once: no retries, no pings.
        assert_eq!(
            nt.cmds(),
            vec![
                0x49, 0x22, 0x4B, 0x22, 0x59, 0x22, 0x61, 0x22, 0x50, 0x22, 0x7A, 0x22
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn nothing_is_sent_for_a_second_after_an_sd_remount() {
        let (s, nt) = fake(0, SessionConfig::default(), |id, cmd, p, _| {
            match (cmd, p.first()) {
                (0x7A, Some(&op)) => now(id, 0x7A, &[0, op]),
                (0x22, _) => now(id, 0x32, b"v1.21.0\0x\0"),
                _ => vec![],
            }
        });
        for req in [
            Request::new(0x7A, &crate::sd::request(sd::op::REMOUNT, &[0])),
            Request::tunnel(0x7A, &crate::sd::request(sd::op::REMOUNT, &[0])),
        ] {
            s.request(req, Priority::Client).await.unwrap();
            let t = Instant::now();
            s.request(
                Request::new(0x7A, &crate::sd::delete("/a")),
                Priority::Client,
            )
            .await
            .unwrap();
            assert_eq!(t.elapsed(), Duration::from_secs(1));
            // Only the request after the remount waits.
            let t = Instant::now();
            s.request(Request::new(0x22, &[]), Priority::Client)
                .await
                .unwrap();
            assert_eq!(t.elapsed(), Duration::ZERO);
        }
        assert_eq!(nt.cmds(), vec![0x7A, 0x7A, 0x22, 0x7A, 0x7A, 0x22]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_remount_the_nt_refuses_holds_nothing() {
        let (s, _) = fake(0, SessionConfig::default(), |id, cmd, _, _| match cmd {
            0x7A => now(id, 0x7A, b"\x01Remount failed\0"),
            0x22 => now(id, 0x32, b"v1.21.0\0x\0"),
            _ => vec![],
        });
        let remount = crate::sd::request(sd::op::REMOUNT, &[0]);
        s.request(Request::tunnel(0x7A, &remount), Priority::Client)
            .await
            .unwrap();
        assert!(
            s.request(Request::new(0x7A, &remount), Priority::Client)
                .await
                .is_err()
        );
        let t = Instant::now();
        s.request(Request::new(0x22, &[]), Priority::Client)
            .await
            .unwrap();
        assert_eq!(t.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn sd_error_and_unknown_and_forbidden() {
        let (s, nt) = fake(0, SessionConfig::default(), |id, cmd, _, _| match cmd {
            0x7A => now(id, 0x7A, b"\x01Unable to open file\0"),
            _ => vec![],
        });
        let err = s
            .request(Request::new(0x7A, b"\x02/nope\0"), Priority::Client)
            .await
            .unwrap_err();
        assert_eq!(err, SessionError::Nt("Unable to open file".into()));
        let r = s
            .request(Request::new(0x6F, &[]), Priority::Client)
            .await
            .unwrap();
        assert!(r.messages.is_empty());
        assert_eq!(s.health(), Health::Responsive);
        let err = s
            .request(Request::new(0x7F, &[0x7F]), Priority::Client)
            .await
            .unwrap_err();
        assert!(matches!(err, SessionError::Refused(_)));
        assert_eq!(
            nt.cmds(),
            vec![0x7A, 0x6F],
            "bootloader reboot never reaches the NT"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn non_sysex_goes_to_subscribers() {
        let (s, _) = fake(0, SessionConfig::default(), |id, cmd, _, _| match cmd {
            0x60 => vec![
                (Duration::ZERO, vec![0xBF, 0x76, 5]),
                (Duration::from_millis(1), codec::build(id, 0x60, &[13])),
            ],
            _ => vec![],
        });
        let mut sub = s.subscribe();
        s.request(Request::new(0x60, &[]), Priority::Client)
            .await
            .unwrap();
        assert_eq!(
            sub.recv().await.unwrap(),
            MidiMessage::Short(vec![0xBF, 0x76, 5])
        );
    }

    fn clock(nt: &FakeNt) {
        let tx = nt.inject.clone();
        tokio::spawn(async move {
            while tx.send(vec![0xF8]).is_ok() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
    }

    #[tokio::test(start_paused = true)]
    async fn midi_clock_does_not_stall_timeouts_or_settling() {
        let (s, nt) = fake(0, SessionConfig::default(), |_, _, _, _| vec![]);
        clock(&nt);
        let r = tokio::time::timeout(
            Duration::from_secs(10),
            s.request(Request::new(0x60, &[]), Priority::Client),
        )
        .await
        .expect("session hung while MIDI clock was running");
        assert_eq!(r.unwrap_err(), SessionError::Unresponsive);
    }

    #[tokio::test(start_paused = true)]
    async fn download_times_out_when_sysex_stops_despite_clock() {
        let (s, nt) = fake(0, SessionConfig::default(), |_, _, _, _| vec![]);
        clock(&nt);
        let t0 = Instant::now();
        let r = tokio::time::timeout(
            Duration::from_secs(90),
            s.request(Request::new(0x7A, b"\x02/a.json\0"), Priority::Client),
        )
        .await
        .expect("download wait ignored its timeout");
        assert_eq!(r.unwrap_err(), SessionError::Timeout);
        // No bytes at all: as long as any SD reply may take.
        assert!(t0.elapsed() < Duration::from_secs(62));
        assert_eq!(nt.cmds(), vec![0x7A], "SD operations are never retried");
        assert_eq!(s.health(), Health::Responsive);
    }

    #[tokio::test(start_paused = true)]
    async fn an_sd_reply_the_busy_card_sends_late_is_still_its_reply() {
        // After a remount the NT's card can take over 30 s to answer.
        use crate::sd::op;
        let (s, nt) = fake(0, SessionConfig::default(), |id, cmd, p, _| {
            match (cmd, p[0]) {
                (0x7A, op::DELETE) => {
                    vec![(Duration::from_secs(40), codec::build(id, 0x7A, &[0, 3]))]
                }
                (0x7A, op::DOWNLOAD) => vec![
                    // Other SysEx while the card is busy does not start the
                    // download's gap limit.
                    (Duration::from_secs(5), codec::build(id, 0x09, b"lua\0")),
                    (
                        Duration::from_secs(30),
                        codec::build(
                            id,
                            0x7A,
                            &[
                                0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
                                0, 0, 0, 4, 1,
                            ],
                        ),
                    ),
                ],
                _ => vec![],
            }
        });
        let t = Instant::now();
        let r = s
            .request(
                Request::new(0x7A, &crate::sd::delete("/a")),
                Priority::Client,
            )
            .await
            .unwrap();
        assert_eq!(r.payload(), Some(&[0, 3][..]));
        assert_eq!(t.elapsed(), Duration::from_secs(40));
        let r = s
            .request(
                Request::new(0x7A, &crate::sd::download("/a")),
                Priority::Client,
            )
            .await
            .unwrap();
        assert_eq!(r.payload().map(|p| p[1]), Some(2));
        assert_eq!(nt.cmds(), vec![0x7A, 0x7A]);
    }

    #[tokio::test(start_paused = true)]
    async fn slow_download_completes_while_bytes_keep_coming() {
        let (s, nt) = fake(0, SessionConfig::default(), |_, _, _, _| vec![]);
        let tx = nt.inject.clone();
        let req = s.request(Request::new(0x7A, b"\x02/a.json\0"), Priority::Client);
        let feed = async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let mut head = vec![0xF0, 0, 0x21, 0x27, 0x6D, 0, 0x7A, 0x00, 0x02];
            tx.send(std::mem::take(&mut head)).unwrap();
            for _ in 0..15 {
                tokio::time::sleep(Duration::from_secs(1)).await;
                tx.send(vec![1, 2, 3, 4]).unwrap();
            }
            tx.send(vec![0xF7]).unwrap();
        };
        let (r, ()) = tokio::join!(req, feed);
        assert_eq!(r.unwrap().messages[0].len(), 9 + 60 + 1);
    }

    #[tokio::test(start_paused = true)]
    async fn lua_output_in_window_and_late_output_to_subscribers() {
        let (s, _) = fake(0, SessionConfig::default(), |id, cmd, _, _| match cmd {
            0x08 => vec![
                (Duration::from_millis(100), codec::build(id, 0x09, b"hi\0")),
                (Duration::from_secs(1), codec::build(id, 0x09, b"late\0")),
            ],
            _ => vec![],
        });
        let mut sub = s.subscribe();
        let r = s
            .request(Request::new(0x08, b"print('hi')"), Priority::Client)
            .await
            .unwrap();
        assert_eq!(r.messages.len(), 1);
        let late = tokio::time::timeout(Duration::from_secs(2), sub.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(late, MidiMessage::Sysex(codec::build(0, 0x09, b"late\0")));
    }

    #[tokio::test(start_paused = true)]
    async fn port_closing_fails_requests_with_closed() {
        let (to_nt, _nt_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (from_nt, input) = mpsc::unbounded_channel::<Vec<u8>>();
        let s = Session::spawn(Box::new(FakeOut(to_nt)), input, 0, SessionConfig::default());
        let close = async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            from_nt.send(vec![0xF0, 0, 0x21]).unwrap(); // partial SysEx
            drop(from_nt);
        };
        let (r, ()) = tokio::join!(s.request(Request::new(0x60, &[]), Priority::Client), close);
        assert_eq!(r.unwrap_err(), SessionError::Closed);
        assert_eq!(
            s.request(Request::new(0x50, &[0, 0, 0, 1]), Priority::Client)
                .await
                .unwrap_err(),
            SessionError::Closed
        );
        assert_eq!(s.health(), Health::Closed);
    }

    #[tokio::test(start_paused = true)]
    async fn queued_requests_fail_when_nt_goes_unresponsive() {
        let (s, nt) = fake(0, SessionConfig::default(), |_, _, _, _| vec![]);
        let (a, b, c) = tokio::join!(
            s.request(Request::new(0x60, &[]), Priority::Client),
            s.request(Request::new(0x41, &[]), Priority::Client),
            s.request(Request::new(0x44, &[0]), Priority::Background),
        );
        for r in [a, b, c] {
            assert_eq!(r.unwrap_err(), SessionError::Unresponsive);
        }
        // Two tries, a ping that also goes unanswered, and nothing queued
        // is sent.
        assert_eq!(nt.cmds(), vec![0x60, 0x60, 0x22]);
    }

    #[tokio::test(start_paused = true)]
    async fn structural_timeout_survives_an_intervening_write() {
        let (s, nt) = fake(0, SessionConfig::default(), |id, cmd, _, _| match cmd {
            0x60 => vec![(Duration::from_secs(3), codec::build(id, 0x60, &[14]))],
            _ => vec![],
        });
        s.request(Request::new(0x32, b"attn"), Priority::Client)
            .await
            .unwrap();
        s.request(Request::new(0x51, b"\x0dname\0"), Priority::Client)
            .await
            .unwrap();
        let r = s
            .request(Request::new(0x60, &[]), Priority::Client)
            .await
            .unwrap();
        assert_eq!(r.payload(), Some(&[14][..]));
        assert_eq!(nt.cmds(), vec![0x32, 0x51, 0x60]);
    }

    #[tokio::test(start_paused = true)]
    async fn late_reply_never_answers_the_next_request() {
        let (s, _) = fake(0, SessionConfig::default(), |id, cmd, _, n| {
            match (cmd, n) {
                (0x50, 0) => vec![(
                    Duration::from_millis(300),
                    codec::build(id, 0x50, b"\0\0\0\x01OLD\0"),
                )],
                (0x50, _) => now(id, 0x50, b"\0\0\0\x01NEW\0"),
                _ => vec![],
            }
        });
        let first = s
            .request(Request::new(0x50, &[0, 0, 0, 1]), Priority::Client)
            .await
            .unwrap();
        assert!(first.messages.is_empty());
        tokio::time::sleep(Duration::from_millis(200)).await;
        let second = s
            .request(Request::new(0x50, &[0, 0, 0, 1]), Priority::Client)
            .await
            .unwrap();
        assert_eq!(codec::cstr(&second.payload().unwrap()[4..]).0, "NEW");
    }

    #[tokio::test(start_paused = true)]
    async fn download_times_out_when_sysex_stalls_mid_frame_despite_clock() {
        let (s, nt) = fake(0, SessionConfig::default(), |_, _, _, _| vec![]);
        let tx = nt.inject.clone();
        clock(&nt);
        let t0 = Instant::now();
        let req = tokio::time::timeout(
            Duration::from_secs(60),
            s.request(Request::new(0x7A, b"\x02/a.json\0"), Priority::Client),
        );
        let partial = async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            tx.send(vec![0xF0, 0, 0x21, 0x27, 0x6D, 0, 0x7A, 0x00, 0x02])
                .unwrap();
        };
        let (r, ()) = tokio::join!(req, partial);
        let r = r.expect("stalled mid-frame download ignored its idle timeout");
        assert_eq!(r.unwrap_err(), SessionError::Timeout);
        assert!(t0.elapsed() < Duration::from_secs(12));
        assert_eq!(nt.cmds(), vec![0x7A], "SD operations are never retried");
        assert_eq!(s.health(), Health::Responsive);
    }

    #[tokio::test(start_paused = true)]
    async fn abandoned_requests_are_not_sent() {
        let (s, nt) = fake(0, SessionConfig::default(), |id, cmd, _, _| match cmd {
            0x60 => vec![(Duration::from_millis(500), codec::build(id, 0x60, &[13]))],
            0x41 => now(id, 0x41, b"P\0"),
            _ => vec![],
        });
        let first = s.request(Request::new(0x60, &[]), Priority::Client);
        let abandon = async {
            tokio::task::yield_now().await;
            let r = tokio::time::timeout(
                Duration::from_millis(10),
                s.request(Request::new(0x44, &[0]), Priority::Client),
            )
            .await;
            assert!(r.is_err(), "gave up waiting");
        };
        let (r, ()) = tokio::join!(first, abandon);
        r.unwrap();
        s.request(Request::new(0x41, &[]), Priority::Client)
            .await
            .unwrap();
        assert_eq!(nt.cmds(), vec![0x60, 0x41]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_download_marks_the_session_busy_until_it_ends() {
        let (session, _nt) = fake(0, SessionConfig::default(), |id, cmd, p, _| {
            if cmd == 0x7A && p.first() == Some(&0x02) {
                let body = [0x00, 0x02, 0x04, 0x01];
                vec![(Duration::from_secs(3), codec::build(id, 0x7A, &body))]
            } else {
                vec![]
            }
        });
        assert!(session.busy_since().is_none());
        let rx = session.submit(
            Request::new(0x7A, &crate::sd::download("/a")),
            Priority::Client,
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(
            session.busy_since().is_some(),
            "busy while the file arrives"
        );
        let r = rx.await.unwrap().unwrap();
        assert_eq!(
            crate::sd::parse_download(r.payload().unwrap()).unwrap(),
            vec![0x41]
        );
        assert!(session.busy_since().is_none(), "and free after");
    }

    #[tokio::test]
    async fn an_unplugged_nt_is_absent_until_its_ports_are_attached_again() {
        let (session, nt) = fake(0, SessionConfig::default(), |id, cmd, _, _| {
            if cmd == 0x22 {
                now(id, 0x32, b"v1.21.0\0")
            } else {
                vec![]
            }
        });
        let version = || session.request(Request::new(0x22, &[]), Priority::Client);
        assert!(version().await.is_ok());
        let mut state = session.watch_state();
        nt.unplug();
        tokio::time::timeout(
            Duration::from_secs(5),
            state.wait_for(|s| s.health == Health::Closed),
        )
        .await
        .expect("absent")
        .unwrap();
        assert!(matches!(version().await, Err(SessionError::Closed)));
        nt.replug();
        tokio::time::timeout(
            Duration::from_secs(5),
            state.wait_for(|s| s.health == Health::Responsive),
        )
        .await
        .expect("back")
        .unwrap();
        assert!(version().await.is_ok());
    }

    #[tokio::test]
    async fn new_ports_before_the_old_ones_close_still_count_as_a_return() {
        let (session, nt) = fake(0, SessionConfig::default(), |id, cmd, _, _| {
            if cmd == 0x22 {
                now(id, 0x32, b"v1.21.0\0")
            } else {
                vec![]
            }
        });
        let version = || session.request(Request::new(0x22, &[]), Priority::Client);
        assert!(version().await.is_ok());
        let mut state = session.watch_state();
        // Idle, old input still open: the attach is taken at once.
        nt.replug();
        tokio::time::timeout(Duration::from_secs(5), state.changed())
            .await
            .expect("new ports seen")
            .unwrap();
        let cur = *state.borrow();
        assert_eq!(cur.ports, 1);
        assert_eq!(cur.health, Health::Responsive);
        assert!(version().await.is_ok(), "requests go to the new ports");
    }

    #[tokio::test(start_paused = true)]
    async fn detach_interrupts_in_flight_request_and_forbidden_does_not_bump_card() {
        let (session, _nt) = fake(0, SessionConfig::default(), |_, _, _, _| vec![]);
        let before = session.card_changes();
        assert!(matches!(
            session
                .request(Request::new(0x7F, &[0x7F]), Priority::Client)
                .await,
            Err(SessionError::Refused(_))
        ));
        assert_eq!(session.card_changes(), before);

        let s = session.clone();
        let req = tokio::spawn(async move {
            s.request(Request::new(0x7A, &sd::download("/big")), Priority::Client)
                .await
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        session.detach();
        assert!(matches!(req.await.unwrap(), Err(SessionError::Closed)));
        assert_eq!(session.health(), Health::Closed);
    }

    #[tokio::test(start_paused = true)]
    async fn stale_partial_sysex_does_not_shorten_download_first_byte_wait() {
        let (session, nt) = fake(0, SessionConfig::default(), |id, cmd, p, _| {
            if cmd == 0x7A && p.first() == Some(&sd::op::DOWNLOAD) {
                let mut r = codec::build(id, 0x7A, &[0x00, sd::op::DOWNLOAD, 0x04, 0x01]);
                let split = r.len() / 2;
                let second = r.split_off(split);
                vec![
                    (Duration::from_secs(25), r),
                    (Duration::from_secs(26), second),
                ]
            } else {
                vec![]
            }
        });
        // Leave an unfinished SysEx inside the framer before the download starts.
        let _ = nt.inject.send(vec![0xF0, 0x7D, 0x01]);
        tokio::time::sleep(Duration::from_millis(10)).await;
        let reply = session
            .request(Request::new(0x7A, &sd::download("/a")), Priority::Client)
            .await
            .expect("25 s first-byte wait must not be cut to 10 s idle");
        assert_eq!(
            sd::parse_download(reply.payload().unwrap()),
            Some(vec![0x41])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn trailing_cc_in_same_chunk_as_reply_is_delivered_when_idle() {
        let (session, _nt) = fake(0, SessionConfig::default(), |id, cmd, _, _| {
            if cmd == 0x22 {
                let mut combined = codec::build(id, 0x32, b"v1.21.0\0");
                combined.extend_from_slice(&[0xB0, 7, 100]);
                vec![(Duration::ZERO, combined)]
            } else {
                vec![]
            }
        });
        let mut other = session.subscribe();
        assert!(
            session
                .request(Request::new(0x22, &[]), Priority::Client)
                .await
                .is_ok()
        );
        let msg = tokio::time::timeout(Duration::from_millis(100), other.recv())
            .await
            .expect("trailing CC must not be stranded in pending")
            .unwrap();
        assert_eq!(msg, MidiMessage::Short(vec![0xB0, 7, 100]));
    }

    #[tokio::test(start_paused = true)]
    async fn set_sysex_id_recovers_from_unresponsive_health() {
        let (session, _nt) = fake(3, SessionConfig::default(), |id, cmd, _, _| {
            if cmd == 0x22 && id == 3 {
                now(3, 0x32, b"v1.21.0\0")
            } else {
                vec![]
            }
        });
        // Session starts at ID 0 while NT is at ID 3: a read marks it unresponsive.
        assert!(matches!(
            session
                .request(Request::new(0x60, &[]), Priority::Client)
                .await,
            Err(SessionError::Unresponsive)
        ));
        assert_eq!(session.health(), Health::Unresponsive);
        // Switching to the probed ID restores Responsive health.
        session.set_sysex_id(3).await.unwrap();
        assert_eq!(session.health(), Health::Responsive);
        assert!(
            session
                .request(Request::new(0x22, &[]), Priority::Client)
                .await
                .is_ok()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn submit_notifying_fires_once_sent_even_if_caller_drops_reply() {
        let fired = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (session, _nt) = fake(0, SessionConfig::default(), |id, cmd, _, _| match cmd {
            0x22 => vec![(Duration::from_millis(50), codec::build(id, 0x32, b"v1\0"))],
            _ => vec![],
        });
        // Refused request never sends and never fires on_sent.
        let f = fired.clone();
        let rx = session.submit_notifying(
            Request::tunnel(0x7F, &[0x7F]),
            Priority::Client,
            Some(Box::new(move || {
                f.fetch_add(1, Ordering::SeqCst);
            })),
        );
        assert!(matches!(rx.await.unwrap(), Err(SessionError::Refused(_))));
        assert_eq!(fired.load(Ordering::SeqCst), 0);

        // Request dropped after being sent on the wire still fires on_sent.
        let f = fired.clone();
        let rx = session.submit_notifying(
            Request::tunnel(0x22, &[]),
            Priority::Client,
            Some(Box::new(move || {
                f.fetch_add(1, Ordering::SeqCst);
            })),
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
        drop(rx);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(fired.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn read_batch_pipelines_single_reads_in_flight() {
        let (session, _nt) = fake(0, SessionConfig::default(), |id, cmd, p, _| {
            if cmd == 0x31 {
                vec![(Duration::from_millis(5), codec::build(id, 0x31, p))]
            } else {
                vec![]
            }
        });
        let reqs: Vec<(u8, Vec<u8>)> = (0..24)
            .map(|i| (0x31, codec::encode16(i).to_vec()))
            .collect();
        let t0 = Instant::now();
        let replies = session
            .read_batch(reqs, Priority::Background)
            .await
            .unwrap();
        let elapsed = t0.elapsed();
        assert_eq!(replies.len(), 24);
        for (i, r) in replies.iter().enumerate() {
            assert_eq!(r.payload(), Some(&codec::encode16(i as i32)[..]));
        }
        // 24 reads × 5 ms = 120 ms sequential; pipelined with window 12 takes ~10-15 ms.
        assert!(
            elapsed < Duration::from_millis(40),
            "expected pipelined batch, took {elapsed:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn read_batch_sentinel_frames_maybe_reads_without_timeout_wait() {
        let (session, _nt) = fake(0, SessionConfig::default(), |id, cmd, p, _| match cmd {
            0x50 => {
                // Only even parameters answer; odd parameters stay silent.
                let param = p.get(1..4).and_then(codec::decode_u21).unwrap_or(0);
                if param.is_multiple_of(2) {
                    let mut reply = p.to_vec();
                    reply.extend_from_slice(b"ok\0");
                    vec![(Duration::from_millis(1), codec::build(id, 0x50, &reply))]
                } else {
                    vec![]
                }
            }
            0x22 => vec![(
                Duration::from_millis(1),
                codec::build(id, 0x32, b"v1.21.0\0"),
            )],
            _ => vec![],
        });
        let reqs: Vec<(u8, Vec<u8>)> = (0..10)
            .map(|p| {
                let mut v = vec![0];
                v.extend(codec::encode16(p));
                (0x50, v)
            })
            .collect();
        let t0 = Instant::now();
        let replies = session
            .read_batch(reqs, Priority::Background)
            .await
            .unwrap();
        let elapsed = t0.elapsed();
        assert_eq!(replies.len(), 10);
        for (p, r) in replies.iter().enumerate() {
            assert_eq!(r.payload().is_some(), p.is_multiple_of(2), "param {p}");
        }
        // 5 silent params × 200 ms would be 1000 ms sequential; sentinel finishes in < 20 ms.
        assert!(
            elapsed < Duration::from_millis(50),
            "sentinel must avoid MAYBE_WINDOW wait; took {elapsed:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn read_batch_falls_back_to_sequential_for_dropped_or_missing_replies() {
        // Drop the first request for index 2, then answer on sequential retry.
        let dropped_once = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let d = dropped_once.clone();
        let (session, _nt) = fake(0, SessionConfig::default(), move |id, cmd, p, _| {
            if cmd == 0x31 {
                let idx = codec::decode_u21(p).unwrap_or(0);
                if idx == 2 && !d.swap(true, Ordering::SeqCst) {
                    return vec![];
                }
                now(id, 0x31, p)
            } else {
                vec![]
            }
        });
        let reqs: Vec<(u8, Vec<u8>)> = (0..5)
            .map(|i| (0x31, codec::encode16(i).to_vec()))
            .collect();
        let replies = session
            .read_batch(reqs, Priority::Background)
            .await
            .unwrap();
        assert_eq!(replies.len(), 5);
        for (i, r) in replies.iter().enumerate() {
            assert_eq!(r.payload(), Some(&codec::encode16(i as i32)[..]));
        }

        // A slot that never answers while ping succeeds still returns NoReply.
        let (session2, _nt2) = fake(0, SessionConfig::default(), |id, cmd, p, _| match cmd {
            0x22 => now(id, 0x32, b"v1.21.0\0"),
            0x40 if p == [0] => now(id, 0x40, &[0, b'c', b'l', b'c', b'k', b'C', 0]),
            _ => vec![],
        });
        let err = session2
            .read_batch(vec![(0x40, vec![0]), (0x40, vec![1])], Priority::Client)
            .await
            .unwrap_err();
        assert_eq!(err, SessionError::NoReply);
        assert_eq!(session2.health(), Health::Responsive);
    }
}
