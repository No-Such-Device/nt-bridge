//! Platform layer: which NTs are on USB, their identity, and opening their
//! MIDI ports (spec §3). macOS only in v1; other platforms report none.

#[cfg(target_os = "macos")]
mod macos;

use crate::session::{MidiOut, Session, SessionConfig};
use midir::{Ignore, MidiInput, MidiInputConnection, MidiOutput, MidiOutputConnection};
use tokio::sync::mpsc;

/// One disting NT USB MIDI port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbNt {
    pub port_name: String,
    /// The USB serial number (CoreMIDI device property `SerialNumber`).
    pub serial: Option<String>,
    /// CoreMIDI device unique ID; stands in when there is no serial.
    pub device_unique_id: u32,
    /// midir port IDs of the source and destination endpoints.
    pub input_id: String,
    pub output_id: String,
}

impl UsbNt {
    /// The identity key: serial, or the device unique ID as 8 hex digits.
    pub fn identity(&self) -> String {
        match &self.serial {
            Some(s) => s.clone(),
            None => format!("{:08x}", self.device_unique_id),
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
    #[cfg(not(target_os = "macos"))]
    {
        Vec::new()
    }
}

/// Any MIDI port pair whose name contains `name`, treated as an NT port.
/// For an NT the platform layer does not recognise, e.g. one behind a MIDI
/// interface. No serial: the identity is the input port's ID.
pub fn by_port_name(name: &str) -> anyhow::Result<Vec<UsbNt>> {
    let mi = MidiInput::new("nt-bridge")?;
    let mo = MidiOutput::new("nt-bridge")?;
    let outs: Vec<(String, String)> = mo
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
        let Some((_, out_id)) = outs.iter().find(|(n, _)| *n == pname) else {
            continue;
        };
        let input_id = p.id();
        nts.push(UsbNt {
            port_name: pname,
            serial: None,
            device_unique_id: input_id.parse().unwrap_or(0),
            input_id,
            output_id: out_id.clone(),
        });
    }
    Ok(nts)
}

struct Out(MidiOutputConnection);

impl MidiOut for Out {
    fn send(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.0.send(bytes).map_err(|e| e.to_string())
    }
}

/// Keeps the MIDI input connection open; drop it to close the port.
pub struct PortGuard {
    _input: MidiInputConnection<()>,
}

/// Open an NT's ports and start its session.
pub fn open(nt: &UsbNt, sysex_id: u8, cfg: SessionConfig) -> anyhow::Result<(Session, PortGuard)> {
    let mut mi = MidiInput::new("nt-bridge")?;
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
    let mo = MidiOutput::new("nt-bridge")?;
    let op = mo
        .find_port_by_id(&nt.output_id)
        .ok_or_else(|| anyhow::anyhow!("NT output port {} not found", nt.output_id))?;
    let out = mo
        .connect(&op, "nt-bridge-out")
        .map_err(|e| anyhow::anyhow!("open NT output: {e}"))?;
    let session = Session::spawn(Box::new(Out(out)), rx, sysex_id, cfg);
    Ok((session, PortGuard { _input: input }))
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
    fn names() {
        assert_eq!(nt(Some("11112-0077"), 0).default_name(), "nt-0077");
        let n = nt(None, (-425102523i32) as u32);
        assert_eq!(n.identity(), "e6a97345");
        assert_eq!(n.default_name(), "nt-7345");
    }
}
