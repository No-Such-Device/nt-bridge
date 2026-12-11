//! Linux: NTs found through the ALSA sequencer, their identity from sysfs,
//! and MIDI setup notifications from the sequencer's announce port.
//!
//! A USB MIDI device is an ALSA card. The card's sequencer client carries
//! its MIDI ports, and sysfs gives the card's USB vendor, product and
//! serial number. midir names ALSA ports `client:port`, and an ALSA port is
//! both a source and a destination, so one ID serves as input and output.

use super::{SetupEvent, UsbNt};
use alsa::seq::{Addr, ClientIter, EventType, PortCap, PortIter, PortSubscribe, PortType, Seq};
use std::path::Path;
use tokio::sync::mpsc;
use tracing::warn;

/// Expert Sleepers' USB vendor ID and the disting NT's product ID, as
/// sysfs writes them.
const NT_USB_ID: (&str, &str) = ("3773", "0001");

/// `ENOSPC`: the sequencer's input queue overran and events were lost.
const ENOSPC: i32 = 28;

/// The USB device behind ALSA card `card`, under the sysfs root `sys`: its
/// vendor ID, product ID and serial number. The card's `device` link points
/// at a USB interface, whose parent is the device.
fn usb_device(sys: &Path, card: i32) -> Option<(String, String, Option<String>)> {
    let iface = std::fs::canonicalize(sys.join(format!("class/sound/card{card}/device"))).ok()?;
    let dev = iface.parent()?;
    let read = |f: &str| {
        std::fs::read_to_string(dev.join(f))
            .ok()
            .map(|s| s.trim().to_string())
    };
    Some((
        read("idVendor")?,
        read("idProduct")?,
        read("serial").filter(|s| !s.is_empty()),
    ))
}

/// For a card that is an NT, its serial number (if it has one).
fn nt_card(sys: &Path, card: i32) -> Option<Option<String>> {
    let (vendor, product, serial) = usb_device(sys, card)?;
    (vendor == NT_USB_ID.0 && product == NT_USB_ID.1).then_some(serial)
}

fn port_id(a: Addr) -> String {
    format!("{}:{}", a.client, a.port)
}

/// Every NT port: the duplex ports of the sequencer clients whose card is
/// an NT on USB.
pub fn list() -> Vec<UsbNt> {
    let seq = match Seq::open(None, None, false) {
        Ok(s) => s,
        Err(e) => {
            warn!(
                error = %e,
                "cannot open the ALSA sequencer (/dev/snd/seq): is this user in the audio group?"
            );
            return Vec::new();
        }
    };
    let sys = Path::new("/sys");
    let duplex = PortCap::READ | PortCap::SUBS_READ | PortCap::WRITE | PortCap::SUBS_WRITE;
    let mut nts = Vec::new();
    for client in ClientIter::new(&seq) {
        let Ok(card) = client.get_card() else {
            continue;
        };
        let Some(serial) = nt_card(sys, card) else {
            continue;
        };
        let client_name = client.get_name().unwrap_or_default().to_string();
        for port in PortIter::new(&seq, client.get_client()) {
            if !port.get_capability().contains(duplex) {
                continue;
            }
            let id = port_id(port.addr());
            // The name midir gives the port, so `--port` matches either way.
            let port_name = format!("{client_name}:{} {id}", port.get_name().unwrap_or_default());
            nts.push(UsbNt {
                port_name,
                serial: serial.clone(),
                device_unique_id: 0,
                input_id: id.clone(),
                output_id: id,
            });
        }
    }
    nts
}

/// A sequencer client subscribed to the system announce port.
fn announce_listener() -> alsa::Result<Seq> {
    let seq = Seq::open(None, Some(alsa::Direction::Capture), false)?;
    seq.set_client_name(c"nt-bridge-watch")?;
    let port = seq.create_simple_port(
        c"announce",
        PortCap::WRITE | PortCap::SUBS_WRITE | PortCap::NO_EXPORT,
        PortType::APPLICATION,
    )?;
    let sub = PortSubscribe::empty()?;
    sub.set_sender(Addr::system_announce());
    sub.set_dest(Addr {
        client: seq.client_id()?,
        port,
    });
    seq.subscribe_port(&sub)?;
    Ok(seq)
}

/// A thread reading the sequencer's announcements, for the life of the
/// process. Only ports starting and exiting count: every `list` opens a
/// client of its own, and reacting to client events would loop.
pub fn watch() -> Option<mpsc::UnboundedReceiver<SetupEvent>> {
    let (tx, rx) = mpsc::unbounded_channel();
    let (ready_tx, ready) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("midi-setup".into())
        .spawn(move || {
            let seq = match announce_listener() {
                Ok(s) => {
                    let _ = ready_tx.send(true);
                    s
                }
                Err(e) => {
                    warn!(error = %e, "cannot watch the ALSA sequencer for NTs coming and going");
                    let _ = ready_tx.send(false);
                    return;
                }
            };
            let mut input = seq.input();
            loop {
                let event = match input.event_input() {
                    Ok(ev) => {
                        let addr = ev.get_data::<Addr>();
                        match (ev.get_type(), addr) {
                            (EventType::PortStart, Some(a)) => {
                                Some(SetupEvent::SourceAdded(port_id(a)))
                            }
                            (EventType::PortExit, Some(a)) => {
                                Some(SetupEvent::SourceRemoved(port_id(a)))
                            }
                            _ => continue,
                        }
                    }
                    // Events were lost: look at the ports again.
                    Err(e) if e.errno() == ENOSPC => None,
                    Err(e) => {
                        warn!(error = %e, "the ALSA sequencer watcher stopped");
                        return;
                    }
                };
                if let Some(event) = event
                    && tx.send(event).is_err()
                {
                    return;
                }
                if input.event_input_pending(true).unwrap_or(0) == 0
                    && tx.send(SetupEvent::Changed).is_err()
                {
                    return;
                }
            }
        })
        .ok()?;
    ready.recv().ok()?.then_some(rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// A sysfs tree with one USB sound card, as the kernel lays it out.
    fn sysfs(name: &str, vendor: &str, product: &str, serial: Option<&str>) -> std::path::PathBuf {
        let root =
            std::env::temp_dir().join(format!("nt-bridge-sysfs-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dev = root.join("devices/pci0000:00/usb3/3-3");
        let iface = dev.join("3-3:1.0");
        std::fs::create_dir_all(&iface).unwrap();
        std::fs::write(dev.join("idVendor"), format!("{vendor}\n")).unwrap();
        std::fs::write(dev.join("idProduct"), format!("{product}\n")).unwrap();
        if let Some(s) = serial {
            std::fs::write(dev.join("serial"), format!("{s}\n")).unwrap();
        }
        let card = root.join("class/sound/card3");
        std::fs::create_dir_all(&card).unwrap();
        symlink(&iface, card.join("device")).unwrap();
        root
    }

    #[test]
    fn an_nt_card_gives_its_serial() {
        let root = sysfs("nt", "3773", "0001", Some("11112-0077"));
        assert_eq!(nt_card(&root, 3), Some(Some("11112-0077".into())));
        assert_eq!(nt_card(&root, 4), None, "no such card");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn an_nt_without_a_serial_is_still_an_nt() {
        let root = sysfs("noserial", "3773", "0001", None);
        assert_eq!(nt_card(&root, 3), Some(None));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn other_usb_cards_are_not_nts() {
        let root = sysfs("other", "1235", "0001", Some("X"));
        assert_eq!(nt_card(&root, 3), None);
        std::fs::remove_dir_all(root).unwrap();
    }
}
