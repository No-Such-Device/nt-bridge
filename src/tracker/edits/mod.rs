//! Confirmed changes (spec §6): check, write, read back what the write can
//! affect, record it as the client's change, and say what the NT now holds.

mod preset;
mod settings;
mod slot;

use super::{SyncOutcome, Tracker};
use crate::edit::{Edit, EditRequest, slot7, wire};
use crate::model::{Change, NtModel, Preset, Source, diff};
use crate::reader::{ReadError, Reader};
use crate::session::{Health, Priority, Request, SessionError};
use crate::view::{self, ToolError, code};
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{Instant, sleep};

/// How long a structural write may take to show, and how often to look.
const SETTLE: Duration = Duration::from_secs(3);
const SETTLE_LOAD: Duration = Duration::from_secs(10);
const SETTLE_POLL: Duration = Duration::from_millis(20);
/// Poll interval for slow transitions (Lua Script program loads, saves, SysEx ID probes).
const PROGRAM_POLL: Duration = Duration::from_millis(100);

/// What shows that a structural write has taken effect. The NT answers reads
/// before it has applied such a write (about 25 ms after "new preset" on fw
/// 1.21), and does not answer a header read for a slot that has gone, so a
/// read-back waits for one of these first.
enum Until<'a> {
    /// These slots, in this order. Headers are read only once the slot
    /// count matches, so every slot read exists.
    Slots(&'a [SlotId]),
    /// Slot `slot` holds these specifications.
    Specs(u8, &'a [i32]),
    /// The library entry `index` is loaded.
    Loaded(u32),
}

/// A slot as its header shows it: the algorithm, and (when known) the name
/// and specifications, which tell two of the same algorithm apart.
#[derive(Debug, Clone, PartialEq)]
struct SlotId {
    guid: String,
    name: Option<String>,
    specs: Option<Vec<i32>>,
}

impl SlotId {
    fn of(s: &crate::model::Slot) -> SlotId {
        SlotId {
            guid: s.guid.clone(),
            name: Some(s.name.clone()),
            specs: Some(s.specifications.clone()),
        }
    }

    fn matches(&self, guid: &str, name: &str, specs: &[i32]) -> bool {
        self.guid == guid
            && self.name.as_deref().is_none_or(|n| n == name)
            && self.specs.as_deref().is_none_or(|s| s == specs)
    }
}

fn same_slots(expected: &[SlotId], model: &[crate::model::Slot]) -> bool {
    expected.len() == model.len()
        && expected
            .iter()
            .zip(model)
            .all(|(e, s)| e.matches(&s.guid, &s.name, &s.specifications))
}

/// A read that went unanswered because what it asked about has just gone
/// (`SessionError::NoReply`) is `None`: still settling.
fn soft<T>(r: Result<T, ReadError>) -> Result<Option<T>, ToolError> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(ReadError::Session(SessionError::NoReply)) => Ok(None),
        Err(e) => Err(read_err(e)),
    }
}

fn read_err(e: ReadError) -> ToolError {
    ToolError::from_read(&e)
}

fn invalid(m: impl Into<String>) -> ToolError {
    ToolError::new(code::INVALID, m)
}

fn not_confirmed(message: impl Into<String>, current: Value) -> ToolError {
    ToolError::new(code::NOT_CONFIRMED, message).with_current(current)
}

/// The changes as `changes_since` shows them, minus the source.
fn changes_json(changes: &[Change]) -> Vec<Value> {
    changes
        .iter()
        .map(|c| serde_json::to_value(c).unwrap_or(Value::Null))
        .collect()
}

impl Tracker {
    fn model_ref(&self) -> Result<&NtModel, ToolError> {
        self.model.as_ref().ok_or_else(|| {
            ToolError::new(
                code::NT_UNRESPONSIVE,
                "the NT is still being read for the first time",
            )
        })
    }

    async fn send(&self, (cmd, payload): wire::Msg) -> Result<(), ToolError> {
        self.session
            .request(Request::new(cmd, &payload), Priority::Client)
            .await
            .map(|_| ())
            .map_err(|e| read_err(ReadError::Session(e)))
    }

    /// Put `new` in the model and record the difference as `source`'s.
    pub(super) async fn commit(&mut self, mut new: Preset, source: &Source) -> Vec<Change> {
        let Some(old) = self.model.as_ref().map(|m| m.preset.clone()) else {
            return vec![];
        };
        let prio = match source {
            Source::Client { .. } => Priority::Client,
            _ => Priority::Background,
        };
        if let Err(e) = self.with_buses(Some(&old), &mut new, prio).await {
            // The routing of the slots it could not read shows as none
            // until the next full sync re-reads them.
            self.buses_due = true;
            tracing::warn!(error = %e, "reading bus use failed");
        }
        let Some(m) = self.model.as_mut() else {
            return vec![];
        };
        let buses_changed = m.preset.slots.len() != new.slots.len()
            || m.preset
                .slots
                .iter()
                .zip(&new.slots)
                .any(|(a, b)| a.buses != b.buses);
        let changes = diff(&m.preset, &new);
        m.preset = new;
        if !changes.is_empty() {
            self.record(source.clone(), changes.clone());
        } else if buses_changed {
            self.publish();
        }
        changes
    }

    /// Clone the current preset, apply `mutate`, and commit the result under `source`.
    async fn update_preset(
        &mut self,
        source: &Source,
        mutate: impl FnOnce(&mut Preset),
    ) -> Result<Vec<Change>, ToolError> {
        let mut new = self.model_ref()?.preset.clone();
        mutate(&mut new);
        Ok(self.commit(new, source).await)
    }

    /// Wait (up to `within`) for a structural write to show; `false` if it
    /// did not, in which case the read-back that follows says what the NT
    /// holds.
    async fn settle(&self, until: Until<'_>, within: Duration) -> Result<bool, ToolError> {
        let deadline = Instant::now() + within;
        let reader = Reader::new(&self.session, Priority::Client);
        loop {
            let done = match &until {
                Until::Slots(expected) => {
                    let n = reader.slot_count().await.map_err(read_err)?.slots as usize;
                    let mut same = n == expected.len();
                    for (i, e) in expected.iter().enumerate() {
                        if !same {
                            break;
                        }
                        same = soft(reader.slot_header(i as u8).await)?.is_some_and(|h| {
                            e.matches(&h.guid, &h.name, h.specifications.as_deref().unwrap_or(&[]))
                        });
                    }
                    same
                }
                Until::Specs(slot, specs) => soft(reader.slot_header(*slot).await)?
                    .is_some_and(|h| h.specifications.as_deref() == Some(*specs)),
                Until::Loaded(index) => reader.algorithm(*index).await.map_err(read_err)?.is_loaded,
            };
            if done {
                return Ok(true);
            }
            if Instant::now() + SETTLE_POLL > deadline {
                return Ok(false);
            }
            sleep(SETTLE_POLL).await;
        }
    }

    /// Send a structural write that changes the slot list, wait for `expected`
    /// to show, re-read the preset, and refuse with `NOT_CONFIRMED` if the
    /// resulting slot list does not match `expected`.
    async fn apply_slot_layout(
        &mut self,
        msg: wire::Msg,
        expected: &[SlotId],
        source: &Source,
        fail_msg: impl FnOnce() -> String,
    ) -> Result<Vec<Change>, ToolError> {
        self.send(msg).await?;
        self.settle(Until::Slots(expected), SETTLE).await?;
        let changes = self.reread(source).await?;
        if !same_slots(expected, self.slots_now()) {
            return Err(not_confirmed(
                fail_msg(),
                json!({ "slots": self.slots_json() }),
            ));
        }
        Ok(changes)
    }

    /// A full re-read after a structural write, attributed to the client.
    async fn reread(&mut self, source: &Source) -> Result<Vec<Change>, ToolError> {
        match self
            .sync_preset(true, source.clone(), Priority::Client, false)
            .await
            .map_err(read_err)?
        {
            SyncOutcome::Done(c) => Ok(c),
            SyncOutcome::GaveWay => unreachable!("client re-reads never give way"),
        }
    }

    async fn reread_settings(&mut self, source: &Source) -> Result<Vec<Change>, ToolError> {
        match self
            .sync_settings(source.clone(), Priority::Client, false)
            .await
            .map_err(read_err)?
        {
            SyncOutcome::Done(c) => Ok(c),
            SyncOutcome::GaveWay => unreachable!("client re-reads never give way"),
        }
    }

    fn publish_sysex_id(&mut self) {
        if let Some(m) = self.model.as_mut() {
            m.info.sysex_id = self.session.sysex_id();
            self.publish();
        }
    }

    async fn read_header(&self, slot: u8) -> Result<crate::protocol::SlotHeader, ToolError> {
        Reader::new(&self.session, Priority::Client)
            .slot_header(slot)
            .await
            .map_err(read_err)
    }

    fn slots_json(&self) -> Value {
        self.model
            .as_ref()
            .map(|m| view::preset(m)["slots"].clone())
            .unwrap_or(Value::Null)
    }

    fn ids(&self) -> Vec<SlotId> {
        self.model
            .as_ref()
            .map(|m| m.preset.slots.iter().map(SlotId::of).collect())
            .unwrap_or_default()
    }

    fn slots_now(&self) -> &[crate::model::Slot] {
        self.model.as_ref().map_or(&[], |m| &m.preset.slots)
    }

    fn guids(&self) -> Vec<String> {
        self.model
            .as_ref()
            .map(|m| m.preset.slots.iter().map(|s| s.guid.clone()).collect())
            .unwrap_or_default()
    }

    pub(super) async fn apply(&mut self, req: EditRequest) -> Result<Value, ToolError> {
        self.model_ref()?;
        match self.session.health() {
            Health::Responsive => {}
            Health::Unresponsive => {
                return Err(ToolError::new(code::NT_UNRESPONSIVE, "NT not responding"));
            }
            Health::Closed => return Err(ToolError::new(code::NT_ABSENT, "the NT is absent")),
        }
        // Reject pure argument errors before sending any pre-check to the NT.
        if let Edit::SetMapping { kind, fields, .. } = &req.edit {
            fields.validate(*kind)?;
        }
        self.precheck_edit(&req).await.map_err(read_err)?;
        let model = self.model_ref()?;
        if let Some(slot) = req.edit.slot() {
            view::slot(model, slot, req.expect.as_ref())?;
        }
        // Edits that can change which buses slots read and write. A whole new
        // preset changes everything; its routing is one show_routing away.
        let routes = matches!(
            req.edit,
            Edit::SetParameter { .. }
                | Edit::AddAlgorithm { .. }
                | Edit::RemoveAlgorithm { .. }
                | Edit::MoveAlgorithm { .. }
                | Edit::RespecifyAlgorithm { .. }
        );
        let routing_before = routes.then(|| {
            let moved = req.edit.renumbering(model.preset.slots.len());
            (crate::routing::derive(model), moved)
        });
        let source = Source::Client {
            request: Arc::from(req.request.as_str()),
        };
        let mut reply = match req.edit {
            Edit::SetParameter {
                slot,
                parameter,
                value,
                expect_value,
            } => {
                self.set_parameter(slot, &parameter, value, expect_value, &source)
                    .await?
            }
            Edit::SetMapping {
                slot,
                parameter,
                kind,
                fields,
            } => {
                self.set_mapping(slot, &parameter, kind, &fields, &source)
                    .await?
            }
            Edit::RenameSlot { slot, name } => self.rename_slot(slot, &name, &source).await?,
            Edit::SetVisualStyle { slot, style } => self.set_style(slot, style, &source).await?,
            Edit::AddAlgorithm {
                guid,
                specifications,
                position,
            } => self.add(&guid, specifications, position, &source).await?,
            Edit::RemoveAlgorithm { slot } => self.remove(slot, &source).await?,
            Edit::MoveAlgorithm { slot, to } => self.move_slot(slot, to, &source).await?,
            Edit::RespecifyAlgorithm {
                slot,
                specifications,
            } => self.respecify(slot, &specifications, &source).await?,
            Edit::RenamePreset { name } => self.rename_preset(&name, &source).await?,
            Edit::LoadPreset { path, append } => self.load(&path, append, &source).await?,
            Edit::NewPreset => self.new_preset(&source).await?,
            Edit::RenameBus { bus, name } => self.rename_bus(bus, &name, &source).await?,
            Edit::SavePreset { overwrite } => self.save_preset(overwrite).await?,
            Edit::SetDisplayMode { mode } => {
                self.send(wire::display_mode(mode)).await?;
                json!({
                    "sent": true, "confirmed": false,
                    "note": "the display mode cannot be read back",
                })
            }
            Edit::SetSetting {
                setting,
                value,
                save,
            } => self.set_setting(&setting, &value, save, &source).await?,
            Edit::InstallPlugin {
                filename,
                bytes,
                overwrite,
            } => self.install_plugin(&filename, &bytes, overwrite).await?,
            Edit::LoadPlugin { guid } => self.load_plugin(&guid).await?,
            Edit::RevertSettings => self.revert_settings(&source).await?,
            Edit::FocusParameter { slot, parameter } => {
                let (n, name) = {
                    let s = &self.model_ref()?.preset.slots[slot];
                    let n = view::parameter(s, &parameter)?;
                    (n, s.shape.parameters[n as usize].info.name.clone())
                };
                let slot_b = slot7(slot)?;
                self.send(wire::focus(slot_b, n)).await?;
                json!({
                    "slot": slot, "parameter": n, "name": name,
                    "sent": true, "confirmed": false,
                    "note": "the NT does not answer; in its parameters view it now shows this parameter (show_screen)",
                })
            }
            Edit::Wake => {
                self.send(wire::wake()).await?;
                json!({
                    "sent": true, "confirmed": false,
                    "note": "the NT does not answer; show_screen shows whether its display is awake",
                })
            }
            Edit::SendTuning { scl, kbm } => {
                // Check both before sending either.
                let mut msgs = vec![];
                let mut sent = vec![];
                for (cmd, text, what) in [(0x11, scl, "scl"), (0x12, kbm, "kbm")] {
                    if let Some(t) = text {
                        msgs.push(wire::tuning(cmd, &t)?);
                        sent.push(what);
                    }
                }
                if msgs.is_empty() {
                    return Err(invalid("pass `scl`, `kbm`, or both"));
                }
                for m in msgs {
                    self.send(m).await?;
                }
                json!({
                    "sent": sent, "confirmed": false,
                    "note": "the NT does not answer, and its tuning cannot be read back; it is used where the NT's microtuning is set to From SysEx",
                })
            }
            Edit::RemoteControl { action } => {
                for msg in wire::remote(action)? {
                    self.send(msg).await?;
                }
                self.schedule_readback(super::Scope::Unknown, source.clone());
                json!({
                    "sent": true, "confirmed": false,
                    "note": "remote control cannot be confirmed; poll changes_since for its effects",
                })
            }
        };
        if let (Some((before, moved)), Ok(m)) = (&routing_before, self.model_ref()) {
            let changed = crate::routing::changed(before, &crate::routing::derive(m), moved);
            if !changed.is_empty() {
                reply["routing_changed"] = json!(changed);
            }
        }
        reply["revision"] = json!(self.revision());
        Ok(reply)
    }
}
