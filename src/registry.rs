//! The NTs this Bridge serves, found by name (spec §8, §10, §11).

use crate::model::NtModel;
use crate::session::{Health, Session};
use crate::tracker::ModelHandle;
use crate::view::{ToolError, code};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::Arc;

/// Connection and support status of a disting NT served by this Bridge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NtStatus {
    /// Connected and answering MIDI requests.
    Connected,
    /// Disconnected (unplugged or rebooting); its name and last model are retained.
    Absent,
    /// Connected on USB but not answering SysEx requests.
    Unresponsive,
    /// Firmware older than 1.21: no model or MCP tools, tunnel pass-through only.
    Unsupported,
}

/// Compact NT entry returned by `GET /nts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct NtListItem {
    /// Bridge-assigned name (e.g. `"nt-0077"` or configured alias).
    pub name: String,
    /// Stable hardware identity: USB serial number, or 8-hex-digit CoreMIDI device ID.
    pub identity: String,
    /// Firmware version string reported by the module.
    pub firmware: String,
    /// Current connection/support status.
    pub status: NtStatus,
}

/// Detailed NT summary returned by `GET /nts/{name}` and the `list_nts` MCP tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct NtDetail {
    /// Bridge-assigned name (e.g. `"nt-0077"` or configured alias).
    pub name: String,
    /// Stable hardware identity: USB serial number, or 8-hex-digit CoreMIDI device ID.
    pub identity: String,
    /// Host MIDI port name.
    pub port: String,
    /// Current MIDI SysEx device ID (0–126).
    pub sysex_id: u8,
    /// Firmware version string reported by the module.
    pub firmware: String,
    /// Current connection/support status.
    pub status: NtStatus,
    /// Current model revision counter; omitted until the initial read completes or for unsupported firmware.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    /// Name of the active preset; omitted until the initial read completes or for unsupported firmware.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
}

#[derive(Clone)]
pub struct NtEntry {
    pub name: String,
    /// USB serial, or the CoreMIDI unique ID as 8 hex digits.
    pub identity: String,
    pub port: String,
    pub firmware: String,
    pub session: Session,
    /// `None` for firmware older than 1.21: no model, no tools.
    pub model: Option<ModelHandle>,
}

impl NtEntry {
    pub fn status(&self) -> NtStatus {
        match self.session.health() {
            Health::Closed => NtStatus::Absent,
            _ if self.model.is_none() => NtStatus::Unsupported,
            Health::Responsive => NtStatus::Connected,
            Health::Unresponsive => NtStatus::Unresponsive,
        }
    }

    pub fn list_item(&self) -> NtListItem {
        NtListItem {
            name: self.name.clone(),
            identity: self.identity.clone(),
            firmware: self.firmware.clone(),
            status: self.status(),
        }
    }

    pub fn detail(&self) -> NtDetail {
        let model = self.model.as_ref().and_then(ModelHandle::current);
        NtDetail {
            name: self.name.clone(),
            identity: self.identity.clone(),
            port: self.port.clone(),
            sysex_id: self.session.sysex_id(),
            firmware: self.firmware.clone(),
            status: self.status(),
            revision: model.as_ref().map(|m| m.revision),
            preset: model.as_ref().map(|m| m.preset.name.clone()),
        }
    }

    pub fn summary(&self) -> Value {
        serde_json::to_value(self.detail()).expect("NtDetail serializes")
    }

    /// The tracker handle for a supported NT (even while its initial read is
    /// still in progress).
    pub fn handle(&self) -> Result<&ModelHandle, ToolError> {
        self.model.as_ref().ok_or_else(|| {
            ToolError::new(
                code::NT_UNSUPPORTED,
                format!(
                    "{} runs firmware {}; the Bridge supports 1.21 and later",
                    self.name, self.firmware
                ),
            )
        })
    }

    /// The tracker handle and current model, once the initial read is done.
    pub fn ready(&self) -> Result<(&ModelHandle, Arc<NtModel>), ToolError> {
        let handle = self.handle()?;
        let model = handle.current().ok_or_else(|| {
            let (c, why) = match self.status() {
                NtStatus::Absent => (code::NT_ABSENT, "is absent (disconnected); check list_nts"),
                _ => (
                    code::NT_UNRESPONSIVE,
                    "is still being read for the first time; retry shortly",
                ),
            };
            ToolError::new(c, format!("{} {why}", self.name))
        })?;
        Ok((handle, model))
    }

    /// The model, for reading. Reads come from the model even while the NT
    /// is unresponsive or absent; the reply then says so.
    pub fn model(&self) -> Result<Arc<NtModel>, ToolError> {
        self.ready().map(|(_, m)| m)
    }
}

/// Result of atomically registering a newly discovered NT.
pub enum Registered {
    /// Inserted under a unique name (`entry.name`).
    Added(Arc<NtEntry>),
    /// An NT with this identity was already registered.
    Existing(Arc<NtEntry>),
}

/// The NTs served. It only grows: an NT that goes away stays, absent, and
/// keeps its name for when it returns (spec §11).
#[derive(Default)]
pub struct Registry {
    nts: std::sync::RwLock<Vec<Arc<NtEntry>>>,
}

impl Registry {
    pub fn new(nts: Vec<NtEntry>) -> Registry {
        Registry {
            nts: std::sync::RwLock::new(nts.into_iter().map(Arc::new).collect()),
        }
    }

    pub fn all(&self) -> Vec<Arc<NtEntry>> {
        self.nts.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Serve an NT that appeared after the start.
    pub fn add(&self, nt: NtEntry) {
        self.nts
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .push(Arc::new(nt));
    }

    /// Atomically claim a unique name and register an NT under one write lock.
    /// If `identity` is already registered, returns `Existing` without calling
    /// `build`. Otherwise picks `preferred` (or a unique suffixed name on
    /// collision), builds the entry with that exact name, and stores it.
    pub fn register(
        &self,
        preferred: &str,
        identity: &str,
        build: impl FnOnce(String) -> NtEntry,
    ) -> Registered {
        let mut nts = self.nts.write().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = nts.iter().find(|n| n.identity == identity) {
            return Registered::Existing(Arc::clone(existing));
        }
        let name = if nts.iter().any(|e| e.name == preferred) {
            let mut candidate = format!("{preferred}-{identity}");
            let mut suffix = 2usize;
            while nts.iter().any(|e| e.name == candidate) {
                candidate = format!("{preferred}-{identity}-{suffix}");
                suffix += 1;
            }
            tracing::warn!(
                preferred,
                unique = %candidate,
                "NT name already taken; using a unique name"
            );
            candidate
        } else {
            preferred.to_string()
        };
        let entry = Arc::new(build(name));
        nts.push(Arc::clone(&entry));
        Registered::Added(entry)
    }

    /// Publish the new port name after a replug, keeping the live session
    /// and model shared with existing clients.
    pub(crate) fn update_port(&self, identity: &str, port: &str) {
        let mut nts = self.nts.write().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = nts.iter_mut().find(|n| n.identity == identity)
            && entry.port != port
        {
            port.clone_into(&mut Arc::make_mut(entry).port);
        }
    }

    /// The NT with this identity (USB serial), if it was ever seen.
    pub fn by_identity(&self, identity: &str) -> Option<Arc<NtEntry>> {
        self.nts
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|n| n.identity == identity)
            .cloned()
    }

    /// The NT named `name` (or with that serial). Without a name, the only
    /// supported NT.
    pub fn find(&self, name: Option<&str>) -> Result<Arc<NtEntry>, ToolError> {
        let nts = self.nts.read().unwrap_or_else(|e| e.into_inner());
        let names = || {
            nts.iter()
                .map(|n| n.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let nts_json = || {
            json!({
                "nts": nts.iter().map(|n| json!({
                    "name": n.name,
                    "identity": n.identity,
                    "status": n.status(),
                })).collect::<Vec<_>>()
            })
        };
        match name {
            Some(want) => nts
                .iter()
                .find(|n| n.name == want || n.identity == want)
                .cloned()
                .ok_or_else(|| {
                    if nts.is_empty() {
                        ToolError::new(
                            code::NOT_FOUND,
                            format!(
                                "no NT named \"{want}\"; no NTs are connected (check list_nts)"
                            ),
                        )
                    } else {
                        ToolError::new(
                            code::NOT_FOUND,
                            format!("no NT named \"{want}\"; valid `nt` names: {}", names()),
                        )
                        .with_current(nts_json())
                    }
                }),
            None => {
                let supported: Vec<&Arc<NtEntry>> =
                    nts.iter().filter(|n| n.model.is_some()).collect();
                match supported.as_slice() {
                    [one] => Ok(Arc::clone(one)),
                    [] if nts.is_empty() => Err(ToolError::new(
                        code::NT_ABSENT,
                        "no NT is connected; check USB connection and call list_nts",
                    )),
                    [] => Err(ToolError::new(
                        code::NT_UNSUPPORTED,
                        format!(
                            "no NT with supported firmware (requires 1.21+); known: {} (see list_nts)",
                            names()
                        ),
                    )
                    .with_current(nts_json())),
                    _ => Err(ToolError::new(
                        code::NOT_FOUND,
                        format!(
                            "several NTs are connected; pass `nt` with one of: {}",
                            supported
                                .iter()
                                .map(|n| n.name.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    )
                    .with_current(nts_json())),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::SessionConfig;
    use crate::session::tests::fake;

    fn nt(name: &str, identity: &str) -> NtEntry {
        let (session, _) = fake(0, SessionConfig::default(), |_, _, _, _| vec![]);
        NtEntry {
            name: name.into(),
            identity: identity.into(),
            port: "disting NT".into(),
            firmware: "1.21.0".into(),
            session,
            model: Some(ModelHandle::pending()),
        }
    }

    #[tokio::test]
    async fn the_registry_grows_as_nts_arrive() {
        let r = Registry::default();
        assert_eq!(r.find(None).err().unwrap().code, code::NT_ABSENT);
        r.add(nt("nt-0077", "11112-0077"));
        assert_eq!(r.find(None).unwrap().name, "nt-0077", "the only one");
        r.add(nt("left", "11112-0099"));
        let e = r.find(None).err().unwrap();
        assert_eq!(e.code, code::NOT_FOUND, "now name one");
        assert!(e.message.contains("nt-0077") && e.message.contains("left"));
        assert_eq!(e.current.unwrap()["nts"].as_array().unwrap().len(), 2);
        let e = r.find(Some("missing")).err().unwrap();
        assert_eq!(e.code, code::NOT_FOUND);
        assert!(e.message.contains("nt-0077") && e.message.contains("left"));
        assert_eq!(e.current.unwrap()["nts"].as_array().unwrap().len(), 2);
        assert_eq!(r.find(Some("left")).unwrap().identity, "11112-0099");
        assert_eq!(r.find(Some("11112-0077")).unwrap().name, "nt-0077");
        assert_eq!(r.by_identity("11112-0099").unwrap().name, "left");
        assert!(r.by_identity("nope").is_none());
        assert_eq!(r.all().len(), 2);
    }
}
