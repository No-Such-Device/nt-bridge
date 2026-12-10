//! Finding the SysEx ID an NT answers to.

use crate::codec::{self, Firmware};
use crate::session::{Priority, Request, Session, SessionError};
use std::time::Duration;

/// The order IDs are tried in: the preferred one, then 0, then 1…126.
pub(crate) fn scan_order(preferred: Option<u8>) -> Vec<u8> {
    let pref = preferred.filter(|&p| p <= 126);
    let mut order = Vec::with_capacity(127);
    if let Some(p) = pref {
        order.push(p);
    }
    for id in 0..=126u8 {
        if Some(id) != pref {
            order.push(id);
        }
    }
    order
}

/// An NT that answered a version request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub sysex_id: u8,
    pub version: String,
    pub firmware: Option<Firmware>,
}

impl Found {
    pub fn supported(&self) -> bool {
        self.firmware.as_ref().is_some_and(Firmware::supported)
    }
}

/// Probe SysEx IDs one at a time. Stops at the first answer unless `all`,
/// or immediately if the port closes.
pub async fn discover(session: &Session, preferred: Option<u8>, all: bool) -> Vec<Found> {
    let mut found = Vec::new();
    for id in scan_order(preferred) {
        match probe_raw(session, id, None).await {
            Ok(Some(f)) => {
                found.push(f);
                if !all {
                    break;
                }
            }
            Ok(None) => {}
            Err(SessionError::Closed) => break,
            Err(_) => {}
        }
    }
    found
}

/// Ask for the version at one SysEx ID. With no `timeout`, waits only the
/// short discovery probe time.
pub async fn probe(session: &Session, id: u8, timeout: Option<Duration>) -> Option<Found> {
    probe_raw(session, id, timeout).await.ok().flatten()
}

async fn probe_raw(
    session: &Session,
    id: u8,
    timeout: Option<Duration>,
) -> Result<Option<Found>, SessionError> {
    let reply = session
        .request(Request::probe(id, timeout), Priority::Client)
        .await?;
    let Some(payload) = reply.payload() else {
        return Ok(None);
    };
    let (version, _) = codec::version_reply(payload);
    let firmware = Firmware::parse(&version);
    Ok(Some(Found {
        sysex_id: id,
        version,
        firmware,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionConfig;
    use crate::session::tests::{ANY_ID, fake, now};

    #[test]
    fn order_starts_with_preferred() {
        let o = scan_order(Some(5));
        assert_eq!(&o[..3], &[5, 0, 1]);
        assert_eq!(o.len(), 127);
        assert_eq!(scan_order(None)[0], 0);
        assert_eq!(scan_order(Some(127)).len(), 127);
    }

    #[tokio::test(start_paused = true)]
    async fn finds_nt_at_id_5() {
        let (s, nt) = fake(5, SessionConfig::default(), |id, cmd, _, _| {
            if cmd == 0x22 {
                now(id, 0x32, b"v1.21.0beta\0Dec  5 2026\0")
            } else {
                vec![]
            }
        });
        let found = discover(&s, None, false).await;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].sysex_id, 5);
        assert!(found[0].firmware.as_ref().unwrap().supported());
        assert_eq!(nt.cmds().len(), 6, "IDs 0 to 5, then stop");
        assert_eq!(
            s.health(),
            crate::session::Health::Responsive,
            "probes never mark the NT unresponsive"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn scan_all_finds_every_nt_on_a_port() {
        let (s, nt) = fake(ANY_ID, SessionConfig::default(), |id, cmd, _, _| {
            match (cmd, id) {
                (0x22, 2 | 9) => now(id, 0x32, b"v1.21.0\0x\0"),
                _ => vec![],
            }
        });
        let found = discover(&s, None, true).await;
        let ids: Vec<u8> = found.iter().map(|f| f.sysex_id).collect();
        assert_eq!(ids, vec![2, 9]);
        assert_eq!(nt.cmds().len(), 127);
    }

    #[tokio::test(start_paused = true)]
    async fn discover_stops_when_port_closes() {
        let (s, nt) = fake(0, SessionConfig::default(), |_, _, _, _| vec![]);
        nt.unplug();
        let found = discover(&s, None, true).await;
        assert!(found.is_empty());
        assert!(nt.cmds().is_empty());
    }
}
