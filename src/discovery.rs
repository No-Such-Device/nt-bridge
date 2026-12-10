//! Finding the SysEx ID an NT answers to.

use crate::codec::{self, Firmware};
use crate::session::{Health, Priority, Request, Session, SessionError};
use std::time::Duration;
use tokio::time::{Instant, sleep};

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
    for id in codec::sysex_id_scan_order(preferred) {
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

/// Find the SysEx ID the NT answers to, for up to `settle` (e.g. after a
/// settings revert while the NT restarts its audio): its current ID first,
/// then every other. Switches the session if the ID moved and returns whether
/// it moved.
pub(crate) async fn find_sysex_id(
    session: &Session,
    settle: Duration,
    probe_wait: Duration,
    poll: Duration,
) -> Result<bool, SessionError> {
    let old = session.sysex_id();
    let deadline = Instant::now() + settle;
    let left = || deadline.saturating_duration_since(Instant::now());
    loop {
        if session.health() == Health::Closed {
            return Err(SessionError::Closed);
        }
        if probe(session, old, Some(probe_wait.min(left())))
            .await
            .is_some()
        {
            return Ok(false);
        }
        for id in codec::sysex_id_scan_order(Some(old)) {
            if session.health() == Health::Closed {
                return Err(SessionError::Closed);
            }
            if left().is_zero() {
                break;
            }
            if id != old && probe(session, id, None).await.is_some() {
                session.set_sysex_id(id).await?;
                return Ok(true);
            }
        }
        if session.health() == Health::Closed {
            return Err(SessionError::Closed);
        }
        if left().is_zero() {
            return Err(SessionError::Unresponsive);
        }
        sleep(poll).await;
    }
}

/// Address the NT by SysEx ID `id` once it answers there within `settle`.
/// Returns whether it moved.
pub(crate) async fn follow_sysex_id(
    session: &Session,
    id: u8,
    settle: Duration,
    probe_wait: Duration,
    poll: Duration,
) -> Result<bool, SessionError> {
    let deadline = Instant::now() + settle;
    loop {
        if session.health() == Health::Closed {
            return Err(SessionError::Closed);
        }
        let wait = probe_wait.min(deadline.saturating_duration_since(Instant::now()));
        if probe(session, id, Some(wait)).await.is_some() {
            session.set_sysex_id(id).await?;
            return Ok(true);
        }
        if Instant::now() >= deadline {
            return Ok(false);
        }
        sleep(poll).await;
    }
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
        let o: Vec<u8> = codec::sysex_id_scan_order(Some(5)).collect();
        assert_eq!(&o[..3], &[5, 0, 1]);
        assert_eq!(o.len(), 127);
        assert_eq!(codec::sysex_id_scan_order(None).next(), Some(0));
        assert_eq!(codec::sysex_id_scan_order(Some(127)).count(), 127);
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

    #[tokio::test(start_paused = true)]
    async fn follow_and_find_sysex_id_switch_the_session() {
        let (s, _nt) = fake(7, SessionConfig::default(), |id, cmd, _, _| {
            if cmd == 0x22 && id == 7 {
                now(7, 0x32, b"v1.21.0\0x\0")
            } else {
                vec![]
            }
        });
        assert!(
            follow_sysex_id(
                &s,
                7,
                Duration::from_secs(1),
                Duration::from_millis(100),
                Duration::from_millis(20),
            )
            .await
            .unwrap()
        );
        assert_eq!(s.sysex_id(), 7);
        assert!(
            !find_sysex_id(
                &s,
                Duration::from_secs(1),
                Duration::from_millis(100),
                Duration::from_millis(20),
            )
            .await
            .unwrap(),
            "already at ID 7"
        );
    }
}
