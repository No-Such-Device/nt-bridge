//! The NTs this Bridge serves, found by name (spec §8, §10, §11).

use crate::model::NtModel;
use crate::session::{Health, Session};
use crate::tracker::ModelHandle;
use crate::view::{ToolError, code};
use serde::Serialize;
use serde_json::{Value, json};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NtStatus {
    Connected,
    Absent,
    Unresponsive,
    Unsupported,
}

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
        if self.model.is_none() {
            return NtStatus::Unsupported;
        }
        match self.session.health() {
            Health::Responsive => NtStatus::Connected,
            Health::Unresponsive => NtStatus::Unresponsive,
            Health::Closed => NtStatus::Absent,
        }
    }

    pub fn summary(&self) -> Value {
        let mut v = json!({
            "name": self.name,
            "identity": self.identity,
            "port": self.port,
            "sysex_id": self.session.sysex_id(),
            "firmware": self.firmware,
            "status": self.status(),
        });
        if let Some(m) = self.model.as_ref().and_then(ModelHandle::current) {
            v["revision"] = json!(m.revision);
            v["preset"] = json!(m.preset.name);
        }
        v
    }

    /// The model, for reading. Reads come from the model even while the NT
    /// is unresponsive or absent; the reply then says so.
    pub fn model(&self) -> Result<Arc<NtModel>, ToolError> {
        let Some(handle) = &self.model else {
            return Err(ToolError::new(
                code::NT_UNSUPPORTED,
                format!(
                    "{} runs firmware {}; the Bridge supports 1.21 and later",
                    self.name, self.firmware
                ),
            ));
        };
        handle.current().ok_or_else(|| {
            let (c, why) = match self.status() {
                NtStatus::Absent => (code::NT_ABSENT, "is absent"),
                _ => (
                    code::NT_UNRESPONSIVE,
                    "is still being read for the first time; try again shortly",
                ),
            };
            ToolError::new(c, format!("{} {why}", self.name))
        })
    }
}

#[derive(Default)]
pub struct Registry {
    nts: Vec<NtEntry>,
}

impl Registry {
    pub fn new(nts: Vec<NtEntry>) -> Registry {
        Registry { nts }
    }

    pub fn all(&self) -> &[NtEntry] {
        &self.nts
    }

    /// The NT named `name` (or with that serial). Without a name, the only
    /// supported NT.
    pub fn find(&self, name: Option<&str>) -> Result<&NtEntry, ToolError> {
        let names = || {
            self.nts
                .iter()
                .map(|n| n.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        };
        match name {
            Some(want) => self
                .nts
                .iter()
                .find(|n| n.name == want || n.identity == want)
                .ok_or_else(|| {
                    ToolError::new(
                        code::NOT_FOUND,
                        format!("no NT named {want}; known: {}", names()),
                    )
                }),
            None => {
                let supported: Vec<&NtEntry> =
                    self.nts.iter().filter(|n| n.model.is_some()).collect();
                match supported.as_slice() {
                    [one] => Ok(one),
                    [] if self.nts.is_empty() => {
                        Err(ToolError::new(code::NT_ABSENT, "no NT is connected"))
                    }
                    [] => Err(ToolError::new(
                        code::NT_UNSUPPORTED,
                        format!("no NT with supported firmware; known: {}", names()),
                    )),
                    _ => Err(ToolError::new(
                        code::NOT_FOUND,
                        format!("several NTs are connected; name one with `nt`: {}", names()),
                    )),
                }
            }
        }
    }
}
