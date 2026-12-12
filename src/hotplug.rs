//! NT admission, hotplug tracking, and reconnect retries (spec §11).
//!
//! Separated from `main.rs` behind the `MidiPorts` seam so startup admission,
//! slow-boot retries, CoreMIDI bounces, unplug/replug recovery, and name
//! collisions are tested deterministically without hardware.

use crate::config::Config;
use crate::discovery::{self, Found};
use crate::model::NtInfo;
use crate::platform::{self, Presence, SetupEvent, UsbNt};
use crate::registry::{NtEntry, Registered, Registry};
use crate::session::{Session, SessionConfig};
use crate::tracker::{self, TrackerConfig};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tracing::{debug, info, warn};

/// How often an NT that is on USB but not yet served is tried again, and for
/// how long: an NT's USB is up ~250 ms after it starts, but it answers SysEx
/// only ~7 s later.
pub const RETRY_EVERY: Duration = Duration::from_secs(2);
pub const RETRY_FOR: Duration = Duration::from_secs(30);

/// CLI port and NT selection options shared by `list` and `serve`.
#[derive(Debug, Clone, Default)]
pub struct PortFilter {
    pub port: Option<String>,
    pub nt: Option<String>,
    pub sysex_id: Option<u8>,
    pub scan_all_ids: bool,
}

/// Platform MIDI port seam: real CoreMIDI/midir in production, fake in tests.
pub trait MidiPorts: Send + Sync {
    fn list(&self) -> Vec<UsbNt>;
    fn by_port_name(&self, name: &str) -> anyhow::Result<Vec<UsbNt>>;
    fn open(&self, nt: &UsbNt, sysex_id: u8, cfg: SessionConfig) -> anyhow::Result<Session>;
    fn reopen(&self, nt: &UsbNt, session: &Session) -> anyhow::Result<()>;
}

/// Production `MidiPorts` backed by `crate::platform`.
#[derive(Debug, Default, Clone, Copy)]
pub struct PlatformPorts;

impl MidiPorts for PlatformPorts {
    fn list(&self) -> Vec<UsbNt> {
        platform::list()
    }

    fn by_port_name(&self, name: &str) -> anyhow::Result<Vec<UsbNt>> {
        platform::by_port_name(name)
    }

    fn open(&self, nt: &UsbNt, sysex_id: u8, cfg: SessionConfig) -> anyhow::Result<Session> {
        platform::open(nt, sysex_id, cfg)
    }

    fn reopen(&self, nt: &UsbNt, session: &Session) -> anyhow::Result<()> {
        platform::reopen(nt, session)
    }
}

/// The NT's name before any `-<SysEx ID>` suffix: from config, else
/// `nt-<last 4 of serial>`.
pub fn base_name(nt: &UsbNt, cfg: &Config) -> String {
    cfg.nt_name(&nt.identity(), || nt.default_name())
}

/// List connected NTs matching `filter` and `cfg`.
pub fn filtered_ports(
    ports: &impl MidiPorts,
    filter: &PortFilter,
    cfg: &Config,
) -> anyhow::Result<Vec<UsbNt>> {
    let mut nts = ports.list();
    if let Some(p) = &filter.port {
        nts.retain(|n| n.port_name.contains(p.as_str()));
        if nts.is_empty() {
            // Not a recognised NT port: any MIDI port by name, without a serial.
            nts = ports.by_port_name(p)?;
        }
    }
    if let Some(want) = &filter.nt {
        nts.retain(|n| {
            base_name(n, cfg) == *want || n.default_name() == *want || n.identity() == *want
        });
    }
    Ok(nts)
}

/// Open an NT's port and find the NTs answering on it.
pub async fn connect(
    ports: &impl MidiPorts,
    filter: &PortFilter,
    cfg: &Config,
    nt: &UsbNt,
    session_cfg: SessionConfig,
) -> anyhow::Result<(Session, Vec<Found>)> {
    let preferred = cfg.sysex_id(&nt.identity(), filter.sysex_id);
    let reply_timeout = session_cfg.reply_timeout;
    let session = ports.open(nt, preferred.unwrap_or(0), session_cfg)?;
    let found = match filter.sysex_id {
        Some(id) => discovery::probe(&session, id, Some(reply_timeout))
            .await
            .into_iter()
            .collect(),
        None => discovery::discover(&session, preferred, cfg.scan_all(filter.scan_all_ids)).await,
    };
    Ok((session, found))
}

/// Stateful hotplug manager for `serve`: admits NTs at startup, detaches
/// unplugged or bounced sessions, reopens returning NTs, and retries slow-boot
/// NTs or transient port-listing failures.
pub struct Hotplug<P: MidiPorts> {
    ports: P,
    filter: PortFilter,
    cfg: Config,
    registry: Arc<Registry>,
    session_cfg: SessionConfig,
    tracker_cfg: TrackerConfig,
    presence: Presence,
    open_ports: HashMap<String, UsbNt>,
    /// NTs on USB but not yet served: since when.
    waiting: HashMap<String, Instant>,
    /// Set when `filtered_ports` transiently failed, so the retry timer re-runs.
    retry_ports: bool,
}

impl<P: MidiPorts> Hotplug<P> {
    pub fn new(
        ports: P,
        filter: PortFilter,
        cfg: Config,
        registry: Arc<Registry>,
        tracker_cfg: TrackerConfig,
    ) -> Self {
        Hotplug {
            ports,
            filter,
            cfg,
            registry,
            session_cfg: SessionConfig::default(),
            tracker_cfg,
            presence: Presence::default(),
            open_ports: HashMap::new(),
            waiting: HashMap::new(),
            retry_ports: false,
        }
    }

    #[cfg(test)]
    fn with_session_cfg(mut self, session_cfg: SessionConfig) -> Self {
        self.session_cfg = session_cfg;
        self
    }

    /// Initial startup scan: fails fast if listing MIDI ports itself fails,
    /// admits any answering NTs, and records silent ones for hotplug retries.
    pub async fn sync_initial(&mut self) -> anyhow::Result<()> {
        let listed = filtered_ports(&self.ports, &self.filter, &self.cfg)?;
        let nts = self.presence.present(listed);
        self.reconcile(nts, &HashSet::new()).await;
        Ok(())
    }

    /// Follow setup changes until `changes` closes.
    pub async fn run(mut self, mut changes: mpsc::UnboundedReceiver<SetupEvent>) {
        loop {
            let retrying =
                self.retry_ports || self.waiting.values().any(|t| t.elapsed() < RETRY_FOR);
            let mut bounced = HashSet::new();
            tokio::select! {
                e = changes.recv() => {
                    let Some(e) = e else { return };
                    let mut events = vec![e];
                    while let Ok(e) = changes.try_recv() {
                        events.push(e);
                    }
                    bounced = self.presence.events(events);
                }
                () = tokio::time::sleep(RETRY_EVERY), if retrying => {}
            }
            self.sync_once(&bounced).await;
        }
    }

    /// Run one hotplug reconciliation pass after `bounced` sources or a retry tick.
    pub async fn sync_once(&mut self, bounced: &HashSet<String>) {
        // Gone and back already: the old ports are dead whatever the list
        // says, even if it cannot be read now.
        let mut detached_bounced = Vec::new();
        self.open_ports.retain(|identity, port| {
            let is_bounced = bounced.contains(&port.input_id);
            if is_bounced {
                info!(%identity, "NT went away");
                if let Some(entry) = self.registry.by_identity(identity) {
                    entry.session.detach();
                }
                detached_bounced.push(identity.clone());
            }
            !is_bounced
        });
        let nts = match filtered_ports(&self.ports, &self.filter, &self.cfg) {
            Ok(listed) => {
                self.retry_ports = false;
                self.presence.present(listed)
            }
            Err(e) => {
                warn!(error = %e, "cannot list MIDI ports after a setup change");
                // Keep retrying so bounced NTs detached above are reopened
                // once port enumeration recovers.
                self.retry_ports = true;
                for id in detached_bounced {
                    self.waiting.insert(id, Instant::now());
                }
                return;
            }
        };
        self.reconcile(nts, bounced).await;
    }

    async fn reconcile(&mut self, nts: Vec<UsbNt>, bounced: &HashSet<String>) {
        let present: HashSet<String> = nts.iter().map(UsbNt::identity).collect();
        debug!(nts = ?present, "MIDI setup checked");
        self.open_ports.retain(|identity, port| {
            // A rescan can be the only notification after lost MIDI events.
            let here = nts.iter().any(|n| {
                n.input_id == port.input_id
                    && n.output_id == port.output_id
                    && n.identity() == *identity
            });
            if !here {
                info!(%identity, "NT ports went away");
                if let Some(entry) = self.registry.by_identity(identity) {
                    entry.session.detach();
                }
            }
            here
        });
        self.waiting
            .retain(|identity, _| present.contains(identity));
        for nt in &nts {
            let identity = nt.identity();
            if self.open_ports.contains_key(&identity) {
                continue;
            }
            if bounced.contains(&nt.input_id) {
                // Plugged in again: a fresh retry budget.
                self.waiting.remove(&identity);
            }
            let since = *self
                .waiting
                .entry(identity.clone())
                .or_insert_with(Instant::now);
            if since.elapsed() >= RETRY_FOR {
                // Given up until it is plugged in again.
                continue;
            }
            let opened = if let Some(entry) = self.registry.by_identity(&identity) {
                match self.ports.reopen(nt, &entry.session) {
                    Ok(()) => {
                        self.registry.update_port(&identity, &nt.port_name);
                        info!(name = %entry.name, %identity, "NT plugged in again");
                        true
                    }
                    Err(e) => {
                        warn!(name = %entry.name, error = %e, "cannot reopen NT; trying again");
                        false
                    }
                }
            } else {
                self.admit(nt).await
            };
            if opened {
                self.waiting.remove(&identity);
                self.open_ports.insert(identity, nt.clone());
            }
        }
    }

    /// Open an NT found on USB and register it atomically under a unique name.
    /// Returns whether it is now open and served.
    async fn admit(&self, nt: &UsbNt) -> bool {
        let identity = nt.identity();
        let (session, found) = match connect(
            &self.ports,
            &self.filter,
            &self.cfg,
            nt,
            self.session_cfg.clone(),
        )
        .await
        {
            Ok(c) => c,
            Err(e) => {
                warn!(port = %nt.port_name, %identity, error = %e, "cannot open NT; skipped");
                return false;
            }
        };
        let Some(f) = found.first() else {
            warn!(port = %nt.port_name, %identity, "NT did not answer; skipped");
            return false;
        };
        if found.len() > 1 {
            warn!(
                port = %nt.port_name,
                ids = ?found.iter().map(|f| f.sysex_id).collect::<Vec<_>>(),
                "several NTs on one port; serving only SysEx ID {}", f.sysex_id
            );
        }
        if let Err(e) = session.set_sysex_id(f.sysex_id).await {
            warn!(port = %nt.port_name, error = %e, "NT went away while starting; skipped");
            return false;
        }
        let preferred = base_name(nt, &self.cfg);
        let supported = f.supported();
        let sysex_id = f.sysex_id;
        let version = f.version.clone();
        let port_name = nt.port_name.clone();
        let tracker_cfg = self.tracker_cfg.clone();
        let registered = self.registry.register(&preferred, &identity, |name| {
            let model = supported.then(|| {
                let info = NtInfo {
                    name: name.clone(),
                    identity: identity.clone(),
                    sysex_id,
                    firmware: version.clone(),
                    io: None,
                };
                tracker::spawn(session.clone(), info, tracker_cfg)
            });
            if model.is_none() {
                warn!(%name, firmware = %version, "firmware older than 1.21: listed as unsupported");
            }
            info!(%name, %identity, sysex_id, firmware = %version, "serving NT");
            NtEntry {
                name,
                identity: identity.clone(),
                port: port_name,
                firmware: version,
                session: session.clone(),
                model,
            }
        });
        match registered {
            Registered::Added(_) => true,
            Registered::Existing(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec;
    use crate::session::{Health, MidiOut};
    use std::sync::Mutex;

    struct FakeOut(mpsc::UnboundedSender<Vec<u8>>);

    impl MidiOut for FakeOut {
        fn send(&mut self, bytes: &[u8]) -> Result<(), String> {
            self.0.send(bytes.to_vec()).map_err(|e| e.to_string())
        }
    }

    struct DeviceState {
        usb: UsbNt,
        answering: bool,
        firmware: String,
        sysex_id: u8,
        reopens: usize,
    }

    #[derive(Default)]
    struct FakeState {
        devices: Vec<DeviceState>,
        fail_by_name: bool,
    }

    #[derive(Clone, Default)]
    struct FakePorts(Arc<Mutex<FakeState>>);

    impl FakePorts {
        fn add_device(&self, serial: &str, input_id: &str, answering: bool) {
            self.0.lock().unwrap().devices.push(DeviceState {
                usb: UsbNt {
                    port_name: format!("disting NT {serial}"),
                    serial: Some(serial.into()),
                    device_unique_id: 0,
                    input_id: input_id.into(),
                    output_id: format!("out-{input_id}"),
                },
                answering,
                firmware: "v1.21.0".into(),
                sysex_id: 0,
                reopens: 0,
            });
        }

        fn set_answering(&self, serial: &str, answering: bool) {
            let mut s = self.0.lock().unwrap();
            for d in &mut s.devices {
                if d.usb.serial.as_deref() == Some(serial) {
                    d.answering = answering;
                }
            }
        }

        fn remove_device(&self, serial: &str) {
            self.0
                .lock()
                .unwrap()
                .devices
                .retain(|d| d.usb.serial.as_deref() != Some(serial));
        }

        fn reopens(&self, serial: &str) -> usize {
            self.0
                .lock()
                .unwrap()
                .devices
                .iter()
                .find(|d| d.usb.serial.as_deref() == Some(serial))
                .map_or(0, |d| d.reopens)
        }

        fn spawn_pipe(
            &self,
            identity: String,
        ) -> (Box<dyn MidiOut>, mpsc::UnboundedReceiver<Vec<u8>>) {
            let (to_nt, mut nt_rx) = mpsc::unbounded_channel::<Vec<u8>>();
            let (from_nt, input) = mpsc::unbounded_channel::<Vec<u8>>();
            let state = self.0.clone();
            tokio::spawn(async move {
                while let Some(m) = nt_rx.recv().await {
                    let Some(p) = codec::parse(&m) else { continue };
                    let reply = {
                        let s = state.lock().unwrap();
                        s.devices
                            .iter()
                            .find(|d| d.usb.identity() == identity)
                            .and_then(|d| {
                                if d.answering && p.cmd == 0x22 && p.id == d.sysex_id {
                                    let mut payload = d.firmware.as_bytes().to_vec();
                                    payload.extend_from_slice(b"\0Dec 10 2026\0");
                                    Some(codec::build(d.sysex_id, 0x32, &payload))
                                } else {
                                    None
                                }
                            })
                    };
                    if let Some(r) = reply {
                        let _ = from_nt.send(r);
                    }
                }
            });
            (Box::new(FakeOut(to_nt)), input)
        }
    }

    impl MidiPorts for FakePorts {
        fn list(&self) -> Vec<UsbNt> {
            self.0
                .lock()
                .unwrap()
                .devices
                .iter()
                .map(|d| d.usb.clone())
                .collect()
        }

        fn by_port_name(&self, name: &str) -> anyhow::Result<Vec<UsbNt>> {
            let s = self.0.lock().unwrap();
            if s.fail_by_name {
                anyhow::bail!("transient MIDI port listing error");
            }
            Ok(s.devices
                .iter()
                .filter(|d| d.usb.port_name.contains(name))
                .map(|d| d.usb.clone())
                .collect())
        }

        fn open(&self, nt: &UsbNt, sysex_id: u8, cfg: SessionConfig) -> anyhow::Result<Session> {
            let (out, input) = self.spawn_pipe(nt.identity());
            Ok(Session::spawn_guarded(out, input, None, sysex_id, cfg))
        }

        fn reopen(&self, nt: &UsbNt, session: &Session) -> anyhow::Result<()> {
            {
                let mut s = self.0.lock().unwrap();
                if let Some(d) = s
                    .devices
                    .iter_mut()
                    .find(|d| d.usb.identity() == nt.identity())
                {
                    d.reopens += 1;
                }
            }
            let (out, input) = self.spawn_pipe(nt.identity());
            session.attach_guarded(out, input, None);
            Ok(())
        }
    }

    fn fast_session() -> SessionConfig {
        SessionConfig {
            probe_timeout: Duration::from_millis(2),
            reply_timeout: Duration::from_millis(10),
            ..SessionConfig::default()
        }
    }

    #[tokio::test(start_paused = true)]
    async fn startup_admits_nts_and_disambiguates_colliding_names() {
        let ports = FakePorts::default();
        ports.add_device("11111-0077", "in-1", true);
        ports.add_device("22222-0077", "in-2", true);
        let registry = Arc::new(Registry::default());
        let mut hp = Hotplug::new(
            ports,
            PortFilter::default(),
            Config::default(),
            registry.clone(),
            TrackerConfig::default(),
        )
        .with_session_cfg(fast_session());
        hp.sync_initial().await.unwrap();
        let all = registry.all();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].name, "nt-0077");
        assert_eq!(all[1].name, "nt-0077-22222-0077");
    }

    #[tokio::test(start_paused = true)]
    async fn slow_booting_nt_retries_and_admits_when_ready() {
        let ports = FakePorts::default();
        ports.add_device("11112-0077", "in-1", false);
        let registry = Arc::new(Registry::default());
        let mut hp = Hotplug::new(
            ports.clone(),
            PortFilter::default(),
            Config::default(),
            registry.clone(),
            TrackerConfig::default(),
        )
        .with_session_cfg(fast_session());
        hp.sync_initial().await.unwrap();
        assert!(registry.all().is_empty(), "silent NT not admitted yet");

        let (_tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(hp.run(rx));
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(registry.all().is_empty());

        // NT finishes booting after 5 s; next 2 s retry admits it.
        ports.set_answering("11112-0077", true);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(registry.all().len(), 1);
        assert_eq!(registry.all()[0].name, "nt-0077");
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn silent_nt_stops_retrying_after_retry_for_until_bounced() {
        let ports = FakePorts::default();
        ports.add_device("11112-0077", "in-1", false);
        let registry = Arc::new(Registry::default());
        let mut hp = Hotplug::new(
            ports.clone(),
            PortFilter::default(),
            Config::default(),
            registry.clone(),
            TrackerConfig::default(),
        )
        .with_session_cfg(fast_session());
        hp.sync_initial().await.unwrap();

        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(hp.run(rx));
        // Past the 30 s retry budget: turning answering on now is ignored
        // until a setup event bounces the port.
        tokio::time::sleep(RETRY_FOR + Duration::from_secs(5)).await;
        ports.set_answering("11112-0077", true);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(registry.all().is_empty(), "retry window expired");

        // A bounce resets the retry budget and admits the NT immediately.
        tx.send(SetupEvent::SourceRemoved("in-1".into())).unwrap();
        tx.send(SetupEvent::SourceAdded("in-1".into())).unwrap();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(registry.all().len(), 1);
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn unplugged_older_firmware_is_absent_until_replugged() {
        use crate::registry::NtStatus;

        let ports = FakePorts::default();
        ports.add_device("11112-0077", "in-1", true);
        ports.0.lock().unwrap().devices[0].firmware = "v1.20.0".into();
        let registry = Arc::new(Registry::default());
        let mut hp = Hotplug::new(
            ports.clone(),
            PortFilter::default(),
            Config::default(),
            registry.clone(),
            TrackerConfig::default(),
        );
        hp.sync_initial().await.unwrap();
        let entry = registry.by_identity("11112-0077").unwrap();
        let mut state = entry.session.watch_state();
        assert_eq!(entry.list_item().status, NtStatus::Unsupported);

        ports.remove_device("11112-0077");
        hp.sync_once(&HashSet::new()).await;
        state
            .wait_for(|s| s.health == Health::Closed)
            .await
            .unwrap();
        assert_eq!(entry.list_item().status, NtStatus::Absent);
        assert_eq!(entry.detail().status, NtStatus::Absent);

        ports.add_device("11112-0077", "in-1", true);
        ports.0.lock().unwrap().devices[0].firmware = "v1.20.0".into();
        hp.sync_once(&HashSet::new()).await;
        state
            .wait_for(|s| s.health == Health::Responsive)
            .await
            .unwrap();
        assert_eq!(entry.detail().status, NtStatus::Unsupported);
    }

    #[tokio::test(start_paused = true)]
    async fn changed_endpoints_reopen_the_same_session_without_a_removal_notice() {
        let ports = FakePorts::default();
        ports.add_device("11112-0077", "in-1", true);
        let registry = Arc::new(Registry::default());
        let mut hp = Hotplug::new(
            ports.clone(),
            PortFilter::default(),
            Config::default(),
            registry.clone(),
            TrackerConfig::default(),
        );
        hp.sync_initial().await.unwrap();
        let mut state = registry.find(None).unwrap().session.watch_state();
        let initial = state.borrow().ports;

        // A rescan after missed setup events can find the same serial on new ports.
        ports.remove_device("11112-0077");
        ports.add_device("11112-0077", "in-2", true);
        hp.sync_once(&HashSet::new()).await;
        assert_eq!(ports.reopens("11112-0077"), 1);
        state.wait_for(|s| s.ports > initial).await.unwrap();

        ports.0.lock().unwrap().devices[0].usb.output_id = "out-3".into();
        hp.sync_once(&HashSet::new()).await;
        assert_eq!(ports.reopens("11112-0077"), 2);
        hp.sync_once(&HashSet::new()).await;
        assert_eq!(ports.reopens("11112-0077"), 2, "unchanged ports stay open");
    }

    #[tokio::test(start_paused = true)]
    async fn unplug_detaches_and_replug_reopens_existing_session() {
        let ports = FakePorts::default();
        ports.add_device("11112-0077", "in-1", true);
        let registry = Arc::new(Registry::default());
        let mut hp = Hotplug::new(
            ports.clone(),
            PortFilter::default(),
            Config::default(),
            registry.clone(),
            TrackerConfig::default(),
        )
        .with_session_cfg(fast_session());
        hp.sync_initial().await.unwrap();
        let entry = registry.by_identity("11112-0077").unwrap();
        assert_eq!(entry.session.health(), Health::Responsive);

        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(hp.run(rx));
        ports.remove_device("11112-0077");
        tx.send(SetupEvent::SourceRemoved("in-1".into())).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(entry.session.health(), Health::Closed);

        ports.add_device("11112-0077", "in-2", true);
        ports.0.lock().unwrap().devices[0].usb.port_name = "disting NT 29:0".into();
        tx.send(SetupEvent::SourceAdded("in-2".into())).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(entry.session.health(), Health::Responsive);
        assert_eq!(ports.reopens("11112-0077"), 1);
        assert_eq!(registry.all().len(), 1, "same entry reused");
        assert_eq!(
            registry.find(None).unwrap().detail().port,
            "disting NT 29:0"
        );
        task.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn bounce_followed_by_transient_port_list_error_still_retries() {
        let ports = FakePorts::default();
        ports.add_device("11112-0077", "in-1", true);
        let filter = PortFilter {
            port: Some("virtual-missing".into()),
            ..Default::default()
        };
        // Start with the port found via by_port_name by matching its name.
        let mut filter = filter;
        filter.port = Some("11112-0077".into());
        let registry = Arc::new(Registry::default());
        let mut hp = Hotplug::new(
            ports.clone(),
            filter,
            Config::default(),
            registry.clone(),
            TrackerConfig::default(),
        )
        .with_session_cfg(fast_session());
        hp.sync_initial().await.unwrap();
        let entry = registry.by_identity("11112-0077").unwrap();

        // Force `list()` to miss the port so `by_port_name()` is called and fails
        // right when the bounce arrives.
        ports.0.lock().unwrap().devices[0].usb.port_name = "other".into();
        ports.0.lock().unwrap().fail_by_name = true;

        let (tx, rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(hp.run(rx));
        tx.send(SetupEvent::SourceRemoved("in-1".into())).unwrap();
        tx.send(SetupEvent::SourceAdded("in-1".into())).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(entry.session.health(), Health::Closed);

        // Now enumeration recovers: the retry timer must reopen the detached NT
        // without any further SetupEvent.
        ports.0.lock().unwrap().devices[0].usb.port_name = "disting NT 11112-0077".into();
        ports.0.lock().unwrap().fail_by_name = false;
        tokio::time::sleep(RETRY_EVERY + Duration::from_secs(1)).await;
        assert_eq!(entry.session.health(), Health::Responsive);
        assert_eq!(ports.reopens("11112-0077"), 1);
        task.abort();
    }
}
