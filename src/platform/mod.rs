//! Platform layer: which NTs are on USB, their identity, and opening their
//! MIDI ports (spec §3). macOS (CoreMIDI), Linux (ALSA and sysfs) and
//! Windows (WinMM and the Configuration Manager); other platforms report
//! none, and reach an NT only by `--port`.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

use crate::session::{MidiOut, Session, SessionConfig};
use midir::{Ignore, MidiInput, MidiInputConnection, MidiOutput, MidiOutputConnection};
use tokio::sync::mpsc;

/// One disting NT USB MIDI port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbNt {
    pub port_name: String,
    /// The USB serial number (CoreMIDI device property `SerialNumber`, the
    /// USB device's `serial` in sysfs on Linux, or the last part of its
    /// instance ID on Windows).
    pub serial: Option<String>,
    /// CoreMIDI device unique ID; stands in when there is no serial. 0 on
    /// Linux and Windows, where the port ID stands in.
    pub device_unique_id: u32,
    /// midir port IDs of the source and destination endpoints.
    pub input_id: String,
    pub output_id: String,
}

impl UsbNt {
    /// The identity key: serial, device unique ID as 8 hex digits, or
    /// `input_id` when neither is available (non-CoreMIDI ports).
    pub fn identity(&self) -> String {
        match &self.serial {
            Some(s) => s.clone(),
            None if self.device_unique_id != 0 => format!("{:08x}", self.device_unique_id),
            None => self.input_id.clone(),
        }
    }

    /// The default NT name (spec §11): `nt-` plus the identity's last 4.
    pub fn default_name(&self) -> String {
        let id = self.identity();
        let tail: String = id
            .chars()
            .rev()
            .take(4)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect();
        format!("nt-{tail}")
    }
}

/// The NTs on USB now.
pub fn list() -> Vec<UsbNt> {
    #[cfg(target_os = "macos")]
    {
        macos::list()
    }
    #[cfg(target_os = "linux")]
    {
        linux::list()
    }
    #[cfg(target_os = "windows")]
    {
        windows::list()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        Vec::new()
    }
}

/// A change to the MIDI setup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SetupEvent {
    /// The source with this ID (as in `UsbNt::input_id`) went away: its
    /// device was unplugged or rebooted. CoreMIDI may go on listing it.
    SourceRemoved(String),
    SourceAdded(String),
    /// The end of a set of changes: time to look at the ports again.
    Changed,
}

/// Which NTs are really there, from the port list and the setup events:
/// CoreMIDI may go on listing a source it said went away.
#[derive(Debug, Default)]
pub struct Presence {
    gone: std::collections::HashSet<String>,
}

impl Presence {
    /// Take in setup events. Returns the sources removed among them, even
    /// those added back since: their old connections are dead.
    pub fn events(
        &mut self,
        events: impl IntoIterator<Item = SetupEvent>,
    ) -> std::collections::HashSet<String> {
        let mut removed = std::collections::HashSet::new();
        for e in events {
            match e {
                SetupEvent::SourceRemoved(id) => {
                    self.gone.insert(id.clone());
                    removed.insert(id);
                }
                SetupEvent::SourceAdded(id) => {
                    self.gone.remove(&id);
                }
                SetupEvent::Changed => {}
            }
        }
        removed
    }

    /// The NTs present, of those listed.
    pub fn present(&mut self, listed: Vec<UsbNt>) -> Vec<UsbNt> {
        // Forget sources no longer listed at all.
        self.gone
            .retain(|id| listed.iter().any(|n| n.input_id == *id));
        listed
            .into_iter()
            .filter(|n| !self.gone.contains(&n.input_id))
            .collect()
    }
}

/// Reports each change to the MIDI setup: devices plugged in or out. Start
/// it before opening any port; CoreMIDI only updates a process's list of
/// ports if a run loop serves its notifications. `None` where there is no
/// watcher (other platforms, or a Linux user who may not open the ALSA
/// sequencer), so NTs are found at start only.
pub fn watch() -> Option<mpsc::UnboundedReceiver<SetupEvent>> {
    #[cfg(target_os = "macos")]
    {
        macos::watch()
    }
    #[cfg(target_os = "linux")]
    {
        linux::watch()
    }
    #[cfg(target_os = "windows")]
    {
        windows::watch()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        None
    }
}

/// Any MIDI port pair whose name contains `name`, treated as an NT port.
/// For an NT the platform layer does not recognise, e.g. one behind a MIDI
/// interface. No serial: the identity is the input port's ID.
pub fn by_port_name(name: &str) -> anyhow::Result<Vec<UsbNt>> {
    let mi = midi_input()?;
    let mo = midi_output()?;
    let mut outs: Vec<(String, String)> = mo
        .ports()
        .iter()
        .filter_map(|p| Some((mo.port_name(p).ok()?, p.id())))
        .collect();
    let mut nts = Vec::new();
    for p in mi.ports() {
        let Ok(pname) = mi.port_name(&p) else {
            continue;
        };
        if !pname.contains(name) {
            continue;
        }
        let Some(idx) = outs.iter().position(|(n, _)| *n == pname) else {
            continue;
        };
        let (_, out_id) = outs.remove(idx);
        let input_id = p.id();
        nts.push(UsbNt {
            port_name: pname,
            serial: None,
            device_unique_id: input_id.parse().unwrap_or(0),
            input_id,
            output_id: out_id,
        });
    }
    Ok(nts)
}

fn midi_input() -> anyhow::Result<MidiInput> {
    MidiInput::new("nt-bridge").map_err(midi_init_error)
}

fn midi_output() -> anyhow::Result<MidiOutput> {
    MidiOutput::new("nt-bridge").map_err(midi_init_error)
}

/// midir's init error names no cause. On Linux the usual one is a user who
/// may not open the ALSA sequencer: it belongs to the `audio` group, and a
/// desktop login's access does not reach services or ssh sessions.
fn midi_init_error(e: midir::InitError) -> anyhow::Error {
    if cfg!(target_os = "linux") {
        anyhow::anyhow!(
            "{e}: cannot open the ALSA sequencer (/dev/snd/seq). \
             If it is a permission problem, add this user to the audio group \
             (sudo usermod -aG audio $USER) and start a new login session"
        )
    } else {
        anyhow::anyhow!(e)
    }
}

struct Out(MidiOutputConnection);

impl MidiOut for Out {
    fn send(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.0.send(bytes).map_err(|e| e.to_string())
    }
}

/// Keeps the MIDI input connection open inside its owning `Session`.
struct PortGuard {
    _input: MidiInputConnection<()>,
}

/// Open an NT's ports and start its session. The session owns the input
/// connection until detached or dropped.
pub fn open(nt: &UsbNt, sysex_id: u8, cfg: SessionConfig) -> anyhow::Result<Session> {
    let (out, input, guard) = ports(nt)?;
    Ok(Session::spawn_guarded(
        out,
        input,
        Some(Box::new(guard)),
        sysex_id,
        cfg,
    ))
}

/// Open an NT's ports again, for the session it had before it went away.
pub fn reopen(nt: &UsbNt, session: &Session) -> anyhow::Result<()> {
    let (out, input, guard) = ports(nt)?;
    session.attach_guarded(out, input, Some(Box::new(guard)));
    Ok(())
}

type Ports = (
    Box<dyn MidiOut>,
    mpsc::UnboundedReceiver<Vec<u8>>,
    PortGuard,
);

fn ports(nt: &UsbNt) -> anyhow::Result<Ports> {
    let mut mi = midi_input()?;
    mi.ignore(Ignore::None);
    let ip = mi
        .find_port_by_id(&nt.input_id)
        .ok_or_else(|| anyhow::anyhow!("NT input port {} not found", nt.input_id))?;
    let (tx, rx) = mpsc::unbounded_channel();
    let input = mi
        .connect(
            &ip,
            "nt-bridge-in",
            move |_ts, bytes, _| {
                let _ = tx.send(bytes.to_vec());
            },
            (),
        )
        .map_err(|e| anyhow::anyhow!("open NT input: {e}"))?;
    let mo = midi_output()?;
    let op = mo
        .find_port_by_id(&nt.output_id)
        .ok_or_else(|| anyhow::anyhow!("NT output port {} not found", nt.output_id))?;
    let out = mo
        .connect(&op, "nt-bridge-out")
        .map_err(|e| anyhow::anyhow!("open NT output: {e}"))?;
    Ok((Box::new(Out(out)), rx, PortGuard { _input: input }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nt(serial: Option<&str>, uid: u32) -> UsbNt {
        UsbNt {
            port_name: "disting NT".into(),
            serial: serial.map(Into::into),
            device_unique_id: uid,
            input_id: "1".into(),
            output_id: "2".into(),
        }
    }

    #[test]
    fn a_source_said_gone_is_gone_while_still_listed() {
        let mut p = Presence::default();
        let listed = || vec![nt(Some("11112-0077"), 0)];
        // A reboot: removed, then added a quarter second later; CoreMIDI
        // lists the source throughout.
        let removed = p.events([SetupEvent::SourceRemoved("1".into()), SetupEvent::Changed]);
        assert!(removed.contains("1"));
        assert!(p.present(listed()).is_empty());
        assert!(p.events([SetupEvent::Changed]).is_empty());
        assert!(p.present(listed()).is_empty(), "until added");
        p.events([SetupEvent::SourceAdded("1".into()), SetupEvent::Changed]);
        assert_eq!(p.present(listed()), listed());
        // Other sources do not matter.
        p.events([SetupEvent::SourceRemoved("9".into())]);
        assert_eq!(p.present(listed()), listed());
        assert!(p.gone.is_empty(), "a source no longer listed is forgotten");
    }

    #[test]
    fn a_source_gone_and_back_in_one_batch_still_counts_as_gone() {
        let mut p = Presence::default();
        let removed = p.events([
            SetupEvent::SourceRemoved("1".into()),
            SetupEvent::Changed,
            SetupEvent::SourceAdded("1".into()),
            SetupEvent::Changed,
        ]);
        assert!(removed.contains("1"), "its old connection is dead");
        assert_eq!(p.present(vec![nt(None, 1)]).len(), 1, "but it is here now");
    }

    #[test]
    fn names() {
        assert_eq!(nt(Some("11112-0077"), 0).default_name(), "nt-0077");
        let n = nt(None, (-425102523i32) as u32);
        assert_eq!(n.identity(), "e6a97345");
        assert_eq!(n.default_name(), "nt-7345");
        let non_numeric = UsbNt {
            port_name: "MIDI".into(),
            serial: None,
            device_unique_id: 0,
            input_id: "alsa-20:0".into(),
            output_id: "alsa-20:1".into(),
        };
        assert_eq!(non_numeric.identity(), "alsa-20:0");
        assert_eq!(non_numeric.default_name(), "nt-20:0");
    }
}
