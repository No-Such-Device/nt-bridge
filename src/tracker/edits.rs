//! Confirmed changes (spec §6): check, write, read back what the write can
//! affect, record it as the client's change, and say what the NT now holds.

use super::{Swept, Tracker};
use crate::edit::setting::{self, SYSEX_ID_SETTING, SettingInput, SettingRef, Want};
use crate::edit::{
    self, Edit, EditRequest, MappingFields, MappingKind, StylePatch, ValueSpec, change_mapping,
    section, slot7, wire,
};
use crate::model::{Change, NtModel, Preset, Source, diff};
use crate::protocol::{PERF_ITEMS, PerfItem, SettingInfo, SettingValue, setting_flag, unit};
use crate::reader::{PROGRAM_PARAMETER, ReadError, Reader, has_dynamic_shape};
use crate::session::{Health, Priority, Request, SessionError};
use crate::view::{self, ToolError, code};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::{Instant, sleep};

/// The NT shortens these; a longer name is refused rather than cut.
const SLOT_NAME_MAX: usize = 23;
const BUS_NAME_MAX: usize = 11;
const PRESET_NAME_MAX: usize = 20;
const LABEL_MAX: usize = 14;

const INDISTINGUISHABLE: &str = "the slots it moved among hold the same algorithm, name and \
specifications, so the NT shows no difference: the move is not confirmed";

/// How long a structural write may take to show, and how often to look.
const SETTLE: Duration = Duration::from_secs(3);
const SETTLE_LOAD: Duration = Duration::from_secs(10);
/// A preset file that cannot be loaded leaves the preset alone; one that can
/// empties it within about 30 ms (fw 1.21).
const LOAD_START: Duration = Duration::from_secs(2);
const SETTLE_POLL: Duration = Duration::from_millis(20);
/// How long a Lua Script or Three Pot slot may take to load a program
/// (~1 s measured), and how often to look.
const PROGRAM_LOAD: Duration = Duration::from_secs(3);
const PROGRAM_POLL: Duration = Duration::from_millis(100);
/// The parameter that bypasses a slot.
const BYPASS_PARAMETER: &str = "Bypass";
/// The setting naming the folder presets are saved in, and its default.
const PRESET_FOLDER_SETTING: &str = "Preset save folder";
const PRESET_FOLDER: &str = "/presets";
/// How long a preset save may take to show on the SD card.
const SAVE: Duration = Duration::from_secs(5);
/// A FAT date stamp's step.
const FAT_STEP: Duration = Duration::from_secs(2);
/// How long one SysEx ID probe waits for an answer: longer than discovery's
/// scan, which expects most IDs to be empty.
const PROBE: Duration = Duration::from_millis(200);
/// How long the NT takes to put its settings back as saved: within 55 ms
/// on hardware (four tries); until then it still answers at the old
/// SysEx ID.
const REVERT_SETTLE: Duration = Duration::from_millis(300);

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

/// Where plug-ins live on the SD card.
const PLUGIN_DIR: &str = "/programs/plug-ins";

fn read_err(e: ReadError) -> ToolError {
    ToolError::from_read(&e)
}

fn invalid(m: impl Into<String>) -> ToolError {
    ToolError::new(code::INVALID, m)
}

fn not_confirmed(message: impl Into<String>, current: Value) -> ToolError {
    ToolError {
        code: code::NOT_CONFIRMED,
        message: message.into(),
        current: Some(current),
    }
}

/// The changes as `changes_since` shows them, minus the source.
fn changes_json(changes: &[Change]) -> Vec<Value> {
    changes
        .iter()
        .map(|c| serde_json::to_value(c).unwrap_or(Value::Null))
        .collect()
}

fn mapping_json(m: &crate::protocol::Mapping) -> Value {
    let mut v = serde_json::to_value(m).unwrap_or(Value::Null);
    if let Some(o) = v.as_object_mut() {
        o.remove("raw");
    }
    v
}

fn perf_json(i: &PerfItem) -> Value {
    json!({
        "item": i.index, "slot": i.slot, "parameter": i.parameter,
        "min": i.min, "max": i.max,
        "upper_label": i.upper_label, "lower_label": i.lower_label,
    })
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

    /// Put `new` in the model and record the difference as the client's.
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
            // until the next read of them.
            tracing::warn!(error = %e, "reading bus use failed");
        }
        let Some(m) = self.model.as_mut() else {
            return vec![];
        };
        let changes = diff(&m.preset, &new);
        m.preset = new;
        if !changes.is_empty() {
            self.record(source.clone(), changes.clone());
        }
        changes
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

    /// Wait for a preset load to finish. Loading replaces the preset in two
    /// steps (fw 1.21): about 30 ms after the request the preset is emptied
    /// (the name stays), about 250 ms later the name and all the slots
    /// appear at once. Appending adds all the slots at once. `false` if
    /// nothing happened (the file could not be loaded) or it did not finish.
    async fn settle_load(&self, count: usize, name: &str, append: bool) -> Result<bool, ToolError> {
        let reader = Reader::new(&self.session, Priority::Client);
        let t0 = Instant::now();
        let mut started = append || count == 0;
        loop {
            let n = reader.slot_count().await.map_err(read_err)?.slots as usize;
            if append {
                if n != count {
                    return Ok(true);
                }
            } else if !started {
                started = n == 0;
                // A small preset may empty and fill between two looks.
                if n != 0 && n != count {
                    return Ok(true);
                }
            } else if n != 0 || reader.preset_name().await.map_err(read_err)? != name {
                return Ok(true);
            }
            let limit = if started { SETTLE_LOAD } else { LOAD_START };
            if t0.elapsed() + SETTLE_POLL > limit {
                return Ok(false);
            }
            sleep(SETTLE_POLL).await;
        }
    }

    /// Wait for a slot to take in a new program: its name becomes the
    /// program's, ~1 s after the write (measured on fw 1.21). Gives up after
    /// PROGRAM_LOAD, e.g. for a slot with a name of its own.
    async fn await_program(&self, slot: u8, old_name: &str) {
        let reader = Reader::new(&self.session, Priority::Client);
        let deadline = Instant::now() + PROGRAM_LOAD;
        while Instant::now() < deadline {
            sleep(PROGRAM_POLL).await;
            match reader.slot_header(slot).await {
                Ok(h) if h.name != old_name => return,
                // A poll the NT missed: keep looking, as settle does.
                Ok(_) | Err(ReadError::Session(SessionError::NoReply)) => {}
                Err(_) => return,
            }
        }
    }

    /// A full re-read after a structural write, put down to the client.
    async fn reread(&mut self, source: &Source) -> Result<Vec<Change>, ToolError> {
        match self
            .sweep_as(true, source.clone(), Priority::Client, false)
            .await
            .map_err(read_err)?
        {
            Swept::Done(c) => Ok(c),
            Swept::GaveWay => unreachable!("client re-reads never give way"),
        }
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
            if *fields == MappingFields::default() {
                return Err(invalid(
                    "give at least one mapping field (source, input, volts, cc, …) next to `kind`",
                ));
            }
            let wrong = edit::misplaced(*kind, fields);
            if !wrong.is_empty() {
                return Err(invalid(format!(
                    "not for a {kind:?} mapping: {}",
                    wrong.join(", ")
                )));
            }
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
            let moved = crate::routing::renumbering(model.preset.slots.len(), &req.edit);
            (crate::routing::derive(model), moved)
        });
        let source = Source::Client {
            request: req.request.clone(),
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
            Edit::RevertSettings => self.revert_settings(&source).await?,
            Edit::FocusParameter { slot, parameter } => {
                let (n, name) = {
                    let s = &self.model_ref()?.preset.slots[slot];
                    let n = view::parameter(s, &parameter)?;
                    (n, s.shape.parameters[n as usize].info.name.clone())
                };
                self.send(wire::focus(slot as u8, n)).await?;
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
                    return Err(invalid("give scl, kbm or both"));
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

    async fn install_plugin(
        &mut self,
        filename: &str,
        bytes: &[u8],
        overwrite: bool,
    ) -> Result<Value, ToolError> {
        let base = filename.rsplit('/').next().unwrap_or(filename);
        if !base.ends_with(".o") || base.len() < 3 || filename.starts_with('/') {
            return Err(invalid(
                "a plug-in filename ends in .o and is relative to /programs/plug-ins",
            ));
        }
        let path = format!("{PLUGIN_DIR}/{filename}");
        crate::ops::check_path(&path)?;
        // The card ignores case, and so does this.
        let same_file = |a: &crate::protocol::LibraryEntry| {
            a.is_plugin
                && a.filename
                    .as_deref()
                    .is_some_and(|f| f.eq_ignore_ascii_case(filename))
        };
        // Replacing a plug-in a slot uses would pull it from under the
        // preset; the agent decides what to do with that preset.
        let model = self.model_ref()?;
        let guids: Vec<&str> = model
            .library
            .iter()
            .filter(|a| same_file(a))
            .map(|a| a.guid.as_str())
            .collect();
        let using: Vec<usize> = (0..model.preset.slots.len())
            .filter(|i| guids.contains(&model.preset.slots[*i].guid.as_str()))
            .collect();
        if !using.is_empty() {
            return Err(invalid(format!(
                "{filename} is in use by slot(s) {using:?}; remove them or start a new preset first"
            )));
        }
        // The NT refuses to rescan while the preset uses any plug-in.
        let plugins: Vec<usize> = (0..model.preset.slots.len())
            .filter(|i| {
                let g = &model.preset.slots[*i].guid;
                model.library.iter().any(|a| a.is_plugin && a.guid == *g)
            })
            .collect();
        if !plugins.is_empty() {
            return Err(invalid(format!(
                "the NT will not rescan its plug-ins while the preset uses one (slot(s) {plugins:?}); save the preset, start a new one, install, then load it again"
            )));
        }
        let before: std::collections::BTreeSet<String> =
            model.library.iter().map(|a| a.guid.clone()).collect();
        crate::ops::write(&self.session, &path, bytes, overwrite, usize::MAX).await?;
        // From here on the file is on the card: every error says so.
        let written = |e: ToolError| ToolError {
            current: Some(json!({ "path": path, "size": bytes.len(), "written": true })),
            message: format!("{path} was written, but {}", e.message),
            ..e
        };
        crate::ops::rescan(&self.session).await.map_err(written)?;
        // The rescan's answer does not mean the library is ready: read it
        // until two readings agree.
        let reader = Reader::new(&self.session, Priority::Client);
        let read = || async { reader.library().await.map_err(read_err).map_err(written) };
        let mut library = read().await?;
        let mut settled = false;
        for _ in 0..3 {
            let again = read().await?;
            settled = again == library;
            library = again;
            if settled {
                break;
            }
        }
        if !settled {
            return Err(written(ToolError::new(
                code::NOT_CONFIRMED,
                "the library kept changing after the rescan; read it later with list_algorithms",
            )));
        }
        let found: Vec<Value> = library
            .iter()
            .filter(|a| same_file(a))
            .map(|a| {
                json!({
                    "guid": a.guid, "name": a.name, "loaded": a.is_loaded,
                    "new": !before.contains(&a.guid),
                })
            })
            .collect();
        if let Some(m) = self.model.as_mut() {
            m.library = library;
        }
        self.publish();
        if found.is_empty() {
            return Err(written(ToolError::new(
                code::NOT_CONFIRMED,
                "after a rescan the library has no plug-in from it",
            )));
        }
        Ok(json!({ "path": path, "size": bytes.len(), "plugins": found }))
    }

    async fn set_parameter(
        &mut self,
        slot: usize,
        parameter: &view::ParamRef,
        value: ValueSpec,
        expect_value: Option<i32>,
        source: &Source,
    ) -> Result<Value, ToolError> {
        let model = self.model_ref()?;
        let s = &model.preset.slots[slot];
        let n = view::parameter(s, parameter)?;
        let p = s.shape.parameters[n as usize].clone();
        let shape = s.shape.clone();
        let old = s.values.get(n as usize).copied();
        let old_name = s.name.clone();
        // A bypassed Lua Script slot loads no program (checked on hardware);
        // turning its bypass off loads the one chosen.
        let bypass = s
            .shape
            .parameters
            .iter()
            .find(|q| q.info.name == BYPASS_PARAMETER)
            .map(|q| q.info.number);
        let bypassed = bypass
            .and_then(|b| s.values.get(b as usize))
            .is_some_and(|v| v.raw != 0);
        if let Some(want) = expect_value
            && old.map(|v| v.raw) != Some(want)
        {
            return Err(ToolError {
                code: code::STALE_EXPECTATION,
                message: format!("{} is not {want}", p.info.name),
                current: Some(json!({
                    "value": old.map(|v| v.raw),
                    "display": view::display(model, s, n),
                })),
            });
        }
        let slot8 = slot7(slot)?;
        // `requested`: the raw value asked for, or the text.
        let (msg, requested) = match value {
            ValueSpec::Raw(v) => (wire::set_value(slot8, n, v)?, Ok(v)),
            ValueSpec::Scaled(x) => {
                let v = (x * 10f64.powi(p.info.power_of_ten as i32)).round();
                if !(-32768.0..=32767.0).contains(&v) {
                    return Err(invalid(format!("{x} is out of range")));
                }
                (wire::set_value(slot8, n, v as i32)?, Ok(v as i32))
            }
            ValueSpec::Text(t) if p.info.unit == unit::ENUM => {
                let want = t.trim().to_lowercase();
                let Some(i) = p.enums.iter().position(|e| e.trim().to_lowercase() == want) else {
                    let options: Vec<&str> = p.enums.iter().map(|e| e.trim()).collect();
                    return Err(ToolError {
                        code: code::NOT_FOUND,
                        message: format!("\"{t}\" is not one of {}'s values", p.info.name),
                        current: Some(json!({ "options": options })),
                    });
                };
                // An enum's raw value is the index of its string.
                let v = i as i32;
                (wire::set_value(slot8, n, v)?, Ok(v))
            }
            ValueSpec::Text(t) if p.info.unit == unit::TEXT_INPUT => {
                edit::ascii("text", &t, 255)?;
                (wire::set_string(slot8, n, &t), Err(t))
            }
            ValueSpec::Text(_) => {
                return Err(invalid(format!("{} takes a number, not text", p.info.name)));
            }
        };
        let dynamic = has_dynamic_shape(&s.guid);
        let program = dynamic && p.info.name == PROGRAM_PARAMETER;
        // The value the NT will hold: it clamps to the parameter's range.
        let target = requested.as_ref().ok().map(|&v| {
            if p.info.min <= p.info.max {
                v.clamp(p.info.min, p.info.max)
            } else {
                v
            }
        });
        let unbypass = dynamic && Some(n) == bypass && bypassed && target == Some(0);
        // What the NT will load: none while bypassed, none if the program
        // stays the same, none on unbypass if the chosen one is in already
        // (the slot carries its name).
        let same = target.is_some() && target == old.map(|o| o.raw);
        let loaded = s
            .shape
            .parameters
            .iter()
            .find(|q| q.info.name == PROGRAM_PARAMETER)
            .and_then(|q| s.value_strings.get(&q.info.number))
            .is_some_and(|t| t.trim() == old_name.trim());
        let loads = (program && !bypassed && !same) || (unbypass && !loaded);
        self.send(msg).await?;
        let changes = if program || unbypass {
            // A new program (Lua Script, Three Pot) brings new parameters,
            // about a second after the write.
            if loads {
                self.await_program(slot8, &old_name).await;
            }
            self.reread(source).await?
        } else {
            let session = self.session.clone();
            let reader = Reader::new(&session, Priority::Client);
            let values = reader.values(slot8).await.map_err(read_err)?;
            if values.len() != shape.parameters.len() {
                // The parameter list changed under us.
                self.reread(source).await?
            } else {
                let (old_values, old_strings) = {
                    let s = &self.model_ref()?.preset.slots[slot];
                    (s.values.clone(), s.value_strings.clone())
                };
                let strings = reader
                    .value_strings_changed(
                        slot8,
                        &shape,
                        &values,
                        Some((&old_values, &old_strings)),
                    )
                    .await
                    .map_err(read_err)?;
                let named = reader
                    .shape_after_strings(slot8, &shape, &old_strings, &strings)
                    .await
                    .map_err(read_err)?;
                let model = self.model_ref()?;
                let mut new = model.preset.clone();
                new.slots[slot].values = values;
                new.slots[slot].value_strings = strings;
                new.slots[slot].shape = named;
                let c = self.commit(new, source).await;
                self.fresh.mark_slot(slot, Instant::now());
                c
            }
        };
        let model = self.model_ref()?;
        if model
            .preset
            .slots
            .get(slot)
            .is_none_or(|s| s.shape.parameters.len() <= n as usize)
        {
            return Err(not_confirmed(
                format!("slot {slot} no longer has parameter {n}"),
                json!({ "slots": self.slots_json() }),
            ));
        }
        let s = &model.preset.slots[slot];
        let held = s.values.get(n as usize).copied();
        let display = view::display(model, s, n);
        let current = json!({ "value": held.map(|v| v.raw), "display": display });
        let side_effects: Vec<Change> = changes
            .iter()
            .filter(|c| {
                !matches!(c, Change::ValueChanged { slot: cs, parameter, .. }
                    | Change::ValueStringChanged { slot: cs, parameter, .. }
                    if *cs == slot && *parameter == n)
            })
            .cloned()
            .collect();
        let mut out = json!({
            "slot": slot,
            "parameter": n,
            // As the NT now names it: text can rename it.
            "name": s.shape.parameters[n as usize].info.name,
            "value": held.map(|v| v.raw),
            "display": display,
            "side_effects": changes_json(&side_effects),
        });
        if held.is_some_and(|v| v.disabled) {
            out["disabled"] = json!(true);
        }
        if program && bypassed {
            out["note"] = json!(
                "the slot is bypassed, so the NT loads no program: turn Bypass off to load it"
            );
        }
        match requested {
            Ok(v) => {
                out["requested"] = json!(v);
                let expected = if p.info.min <= p.info.max {
                    v.clamp(p.info.min, p.info.max)
                } else {
                    v
                };
                let held_raw = held.map(|h| h.raw);
                if held_raw == Some(expected) {
                    if expected != v {
                        out["clamped"] = json!(true);
                    }
                } else if p.info.min == 0 && p.info.max == 1 && expected == 1 && held_raw == Some(0)
                {
                    // Some two-state parameters start an action and set
                    // themselves back (which ones is up to the algorithm).
                    out["reset"] = json!(true);
                    out["note"] = json!(
                        "the NT set it back to 0: it acts and resets itself; side_effects show what it changed"
                    );
                } else if held_raw == old.map(|o| o.raw) {
                    return Err(not_confirmed(
                        format!(
                            "the NT still holds {} for {}",
                            held_raw.unwrap_or(0),
                            p.info.name
                        ),
                        current,
                    ));
                } else {
                    out["adjusted"] = json!(true);
                }
            }
            Err(t) => {
                out["requested"] = json!(t);
                if s.value_strings.get(&n) != Some(&t) {
                    return Err(not_confirmed(
                        format!("the NT shows a different text for {}", p.info.name),
                        current,
                    ));
                }
            }
        }
        Ok(out)
    }

    async fn set_mapping(
        &mut self,
        slot: usize,
        parameter: &view::ParamRef,
        kind: MappingKind,
        f: &MappingFields,
        source: &Source,
    ) -> Result<Value, ToolError> {
        if *f == MappingFields::default() {
            // Fields go at the top level of the arguments; a misplaced
            // object would otherwise rewrite the mapping unchanged.
            return Err(invalid(
                "give at least one mapping field (source, input, volts, cc, …) next to `kind`",
            ));
        }
        let wrong = edit::misplaced(kind, f);
        if !wrong.is_empty() {
            return Err(invalid(format!(
                "not for a {kind:?} mapping: {}",
                wrong.join(", ")
            )));
        }
        let model = self.model_ref()?;
        let s = &model.preset.slots[slot];
        let n = view::parameter(s, parameter)?;
        let info = s.shape.parameters[n as usize].info.clone();
        let slot8 = slot7(slot)?;
        let session = self.session.clone();
        let reader = Reader::new(&session, Priority::Client);
        if kind == MappingKind::PerfPage {
            return self
                .set_perf_item(&reader, slot8, n, &info, f, source)
                .await;
        }
        let current = reader.mapping(slot8, n).await.map_err(read_err)?;
        let raw = change_mapping(current.version, &current.raw, kind, f)?;
        self.send(wire::mapping(slot8, n, kind, current.version, &raw))
            .await?;
        let back = reader.mapping(slot8, n).await.map_err(read_err)?;
        let model = self.model_ref()?;
        let mut new = model.preset.clone();
        if back.is_active() {
            new.slots[slot].mappings.insert(n, back.clone());
        } else {
            new.slots[slot].mappings.remove(&n);
        }
        self.commit(new, source).await;
        self.fresh.mark_param_mapping(slot, n, Instant::now());
        let range = section(kind);
        if back.raw.get(range.clone()) != raw.get(range) {
            return Err(not_confirmed(
                "the NT holds a different mapping",
                mapping_json(&back),
            ));
        }
        Ok(json!({
            "slot": slot,
            "parameter": n,
            "name": info.name,
            "mapping": mapping_json(&back),
        }))
    }

    async fn set_perf_item(
        &mut self,
        reader: &Reader<'_>,
        slot: u8,
        n: u16,
        info: &crate::protocol::ParamInfo,
        f: &MappingFields,
        source: &Source,
    ) -> Result<Value, ToolError> {
        let Some(item) = f.item.filter(|i| *i < PERF_ITEMS) else {
            return Err(invalid(format!(
                "give the perf page item, 0–{}",
                PERF_ITEMS - 1
            )));
        };
        let enabled = f.enabled.unwrap_or(true);
        let existing = self
            .model_ref()?
            .preset
            .perf_items
            .iter()
            .find(|i| i.index == item && i.slot == slot && i.parameter == n)
            .cloned();
        let upper = f
            .upper_label
            .clone()
            .or_else(|| existing.as_ref().map(|e| e.upper_label.clone()))
            .unwrap_or_default();
        let lower = f
            .lower_label
            .clone()
            .or_else(|| existing.as_ref().map(|e| e.lower_label.clone()))
            .unwrap_or_default();
        edit::ascii("upper_label", &upper, LABEL_MAX)?;
        edit::ascii("lower_label", &lower, LABEL_MAX)?;
        let min = f
            .min
            .or(existing.as_ref().map(|e| e.min))
            .unwrap_or(info.min);
        let max = f
            .max
            .or(existing.as_ref().map(|e| e.max))
            .unwrap_or(info.max);
        let msg = wire::perf_item(
            item,
            enabled.then_some((slot, n, min, max, upper.as_str(), lower.as_str())),
        )?;
        self.send(msg).await?;
        let back = reader.perf_item(item).await.map_err(read_err)?;
        let model = self.model_ref()?;
        let mut new = model.preset.clone();
        new.perf_items.retain(|i| i.index != item);
        if let Some(b) = &back {
            new.perf_items.push(b.clone());
            new.perf_items.sort_by_key(|i| i.index);
        }
        self.commit(new, source).await;
        let ok = match &back {
            Some(b) => {
                enabled
                    && (b.slot, b.parameter, b.min, b.max) == (slot, n, min, max)
                    && (b.upper_label.as_str(), b.lower_label.as_str())
                        == (upper.trim_end(), lower.trim_end())
            }
            None => !enabled,
        };
        let shown = back.as_ref().map(perf_json).unwrap_or(Value::Null);
        if !ok {
            return Err(not_confirmed(
                "the NT holds a different perf page item",
                shown,
            ));
        }
        Ok(json!({ "perf_page_item": shown, "item": item }))
    }

    async fn rename_slot(
        &mut self,
        slot: usize,
        name: &str,
        source: &Source,
    ) -> Result<Value, ToolError> {
        edit::ascii("slot name", name, SLOT_NAME_MAX)?;
        let slot8 = slot7(slot)?;
        // An empty name gives the slot its algorithm's name back. The NT
        // would keep an empty name (its header then shows none), so the
        // algorithm's name is written, as a new slot has it.
        let want = if name.trim().is_empty() {
            let model = self.model_ref()?;
            let guid = &model.preset.slots[slot].guid;
            model
                .library
                .iter()
                .find(|a| a.guid == *guid)
                .map(|a| a.name.clone())
                .ok_or_else(|| invalid("this algorithm's own name is not known; give a name"))?
        } else {
            name.trim().to_string()
        };
        self.send(wire::slot_name(slot8, &want)).await?;
        let header = self.read_header(slot8).await?;
        let model = self.model_ref()?;
        let mut new = model.preset.clone();
        new.slots[slot].name = header.name.clone();
        self.commit(new, source).await;
        // The NT trims names.
        if header.name != want {
            return Err(not_confirmed(
                "the NT shows a different slot name",
                json!({ "name": header.name }),
            ));
        }
        Ok(json!({ "slot": slot, "name": header.name, "requested": name }))
    }

    async fn read_header(&self, slot: u8) -> Result<crate::protocol::SlotHeader, ToolError> {
        Reader::new(&self.session, Priority::Client)
            .slot_header(slot)
            .await
            .map_err(read_err)
    }

    async fn set_style(
        &mut self,
        slot: usize,
        patch: StylePatch,
        source: &Source,
    ) -> Result<Value, ToolError> {
        let style = patch.apply(self.model_ref()?.preset.slots[slot].style)?;
        let slot8 = slot7(slot)?;
        self.send(wire::visual_style(slot8, &style)).await?;
        let header = self.read_header(slot8).await?;
        let model = self.model_ref()?;
        let mut new = model.preset.clone();
        new.slots[slot].style = header.style;
        self.commit(new, source).await;
        if header.style != Some(style) {
            return Err(not_confirmed(
                "the NT shows a different visual style",
                json!({ "visual_style": header.style }),
            ));
        }
        Ok(json!({ "slot": slot, "visual_style": header.style }))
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

    async fn add(
        &mut self,
        guid: &str,
        specifications: Option<Vec<i32>>,
        position: Option<usize>,
        source: &Source,
    ) -> Result<Value, ToolError> {
        let model = self.model_ref()?;
        let Some(entry) = model.library.iter().find(|a| a.guid == guid).cloned() else {
            return Err(ToolError::new(
                code::NOT_FOUND,
                format!("no algorithm with GUID \"{guid}\"; see list_algorithms"),
            ));
        };
        let specs = specifications
            .unwrap_or_else(|| entry.specifications.iter().map(|s| s.default).collect());
        if specs.len() != entry.specifications.len() {
            return Err(invalid(format!(
                "{} takes {} specifications",
                entry.name,
                entry.specifications.len()
            )));
        }
        for (v, s) in specs.iter().zip(&entry.specifications) {
            if !(s.min..=s.max).contains(v) {
                return Err(invalid(format!("{} must be {}–{}", s.name, s.min, s.max)));
            }
        }
        let before = model.preset.slots.len();
        if let Some(p) = position
            && p > before
        {
            return Err(invalid(format!("position {p} is past the end ({before})")));
        }
        let mut steps = Vec::new();
        if entry.is_plugin && !entry.is_loaded {
            self.send(wire::load_plugin(guid)?).await?;
            self.settle(Until::Loaded(entry.index), SETTLE_LOAD).await?;
            let reader = Reader::new(&self.session, Priority::Client);
            let now = reader.algorithm(entry.index).await.map_err(read_err)?;
            let loaded = now.is_loaded;
            if let Some(m) = self.model.as_mut()
                && let Some(e) = m.library.iter_mut().find(|e| e.index == entry.index)
            {
                *e = now;
            }
            // Loaded even if the add below fails.
            self.publish();
            if !loaded {
                return Err(not_confirmed(
                    format!("step \"load plug-in\" failed: {} did not load", entry.name),
                    json!({ "slots": self.slots_json() }),
                ));
            }
            steps.push("load plug-in");
        }
        self.send(wire::add(guid, &specs)?).await?;
        let mut expected = self.ids();
        expected.push(SlotId {
            guid: guid.to_string(),
            name: None,
            specs: Some(specs.clone()),
        });
        self.settle(Until::Slots(&expected), SETTLE).await?;
        let changes = self.reread(source).await?;
        if !same_slots(&expected, self.slots_now()) {
            return Err(not_confirmed(
                format!(
                    "step \"add\" failed: the NT did not add {} (out of memory?)",
                    entry.name
                ),
                json!({ "slots": self.slots_json() }),
            ));
        }
        steps.push("add");
        let mut slot = before;
        let mut all = changes;
        let mut note = None;
        if let Some(p) = position
            && p < before
        {
            self.send(wire::move_to(slot7(before)?, slot7(p)?)).await?;
            let now = self.ids();
            let mut expected = now.clone();
            let g = expected.remove(before);
            expected.insert(p, g);
            if expected == now {
                note = Some(INDISTINGUISHABLE);
            }
            self.settle(Until::Slots(&expected), SETTLE).await?;
            all.extend(self.reread(source).await?);
            if !same_slots(&expected, self.slots_now()) {
                return Err(not_confirmed(
                    format!(
                        "step \"move\" failed: {} stayed at slot {before}",
                        entry.name
                    ),
                    json!({ "slots": self.slots_json() }),
                ));
            }
            steps.push("move");
            slot = p;
        }
        let mut out = json!({
            "slot": slot,
            "guid": guid,
            "specifications": specs,
            "steps": steps,
            "slots": self.slots_json(),
            "changes": changes_json(&all),
        });
        if let Some(n) = note {
            out["note"] = json!(n);
            out["confirmed"] = json!(false);
        }
        Ok(out)
    }

    async fn remove(&mut self, slot: usize, source: &Source) -> Result<Value, ToolError> {
        let before = self.guids();
        if slot >= before.len() {
            return Err(invalid("no such slot"));
        }
        self.send(wire::remove(slot7(slot)?)).await?;
        let mut expected = self.ids();
        expected.remove(slot);
        self.settle(Until::Slots(&expected), SETTLE).await?;
        let changes = self.reread(source).await?;
        if !same_slots(&expected, self.slots_now()) {
            return Err(not_confirmed(
                "the NT did not remove the algorithm",
                json!({ "slots": self.slots_json() }),
            ));
        }
        Ok(
            json!({ "removed": before[slot], "slots": self.slots_json(), "changes": changes_json(&changes) }),
        )
    }

    async fn move_slot(
        &mut self,
        slot: usize,
        to: usize,
        source: &Source,
    ) -> Result<Value, ToolError> {
        let before = self.ids();
        if to >= before.len() {
            return Err(invalid(format!(
                "to must be 0–{}",
                before.len().saturating_sub(1)
            )));
        }
        if to == slot {
            return Ok(json!({ "slot": to, "slots": self.slots_json(), "changes": [] }));
        }
        let mut expected = before.clone();
        let g = expected.remove(slot);
        expected.insert(to, g);
        if expected == before {
            // Nothing the NT shows can confirm it; the move is still made.
            self.send(wire::move_to(slot7(slot)?, slot7(to)?)).await?;
            let changes = self.reread(source).await?;
            return Ok(json!({
                "slot": to, "confirmed": false, "note": INDISTINGUISHABLE,
                "slots": self.slots_json(), "changes": changes_json(&changes),
            }));
        }
        self.send(wire::move_to(slot7(slot)?, slot7(to)?)).await?;
        self.settle(Until::Slots(&expected), SETTLE).await?;
        let changes = self.reread(source).await?;
        if !same_slots(&expected, self.slots_now()) {
            return Err(not_confirmed(
                "the NT did not move the algorithm there",
                json!({ "slots": self.slots_json() }),
            ));
        }
        Ok(json!({ "slot": to, "slots": self.slots_json(), "changes": changes_json(&changes) }))
    }

    async fn respecify(
        &mut self,
        slot: usize,
        specifications: &[i32],
        source: &Source,
    ) -> Result<Value, ToolError> {
        let model = self.model_ref()?;
        let guid = model.preset.slots[slot].guid.clone();
        if let Some(entry) = model.library.iter().find(|a| a.guid == guid) {
            if specifications.len() != entry.specifications.len() {
                return Err(invalid(format!(
                    "{} takes {} specifications",
                    entry.name,
                    entry.specifications.len()
                )));
            }
            for (v, s) in specifications.iter().zip(&entry.specifications) {
                if !(s.min..=s.max).contains(v) {
                    return Err(invalid(format!("{} must be {}–{}", s.name, s.min, s.max)));
                }
            }
        }
        self.send(wire::respecify(slot7(slot)?, specifications)?)
            .await?;
        self.settle(Until::Specs(slot7(slot)?, specifications), SETTLE)
            .await?;
        let changes = self.reread(source).await?;
        let model = self.model_ref()?;
        let held = model
            .preset
            .slots
            .get(slot)
            .map(|s| s.specifications.clone());
        if held.as_deref() != Some(specifications) {
            return Err(not_confirmed(
                "the NT did not take those specifications (out of memory?)",
                json!({ "specifications": held }),
            ));
        }
        Ok(json!({
            "slot": slot,
            "specifications": specifications,
            "parameters": model.preset.slots[slot].shape.parameters.len(),
            "changes": changes_json(&changes),
        }))
    }

    async fn rename_preset(&mut self, name: &str, source: &Source) -> Result<Value, ToolError> {
        edit::ascii("preset name", name, PRESET_NAME_MAX)?;
        self.send(wire::preset_name(name)).await?;
        let held = Reader::new(&self.session, Priority::Client)
            .preset_name()
            .await
            .map_err(read_err)?;
        let model = self.model_ref()?;
        let mut new = model.preset.clone();
        new.name = held.clone();
        self.commit(new, source).await;
        // The NT trims names.
        if held.trim() != name.trim() {
            return Err(not_confirmed(
                "the NT shows a different preset name",
                json!({ "name": held }),
            ));
        }
        Ok(json!({ "name": held, "saved": false }))
    }

    async fn load(
        &mut self,
        path: &str,
        append: bool,
        source: &Source,
    ) -> Result<Value, ToolError> {
        edit::ascii("path", path, 255)?;
        if path.is_empty() {
            return Err(invalid("give the preset's path on the SD card"));
        }
        let (count, name) = {
            let m = self.model_ref()?;
            (m.preset.slots.len(), m.preset.name.clone())
        };
        self.send(wire::load_preset(path, append)).await?;
        // Reloading the preset already there loads (the NT empties and
        // refills it) but changes nothing.
        let loaded = self.settle_load(count, &name, append).await?;
        let changes = self.reread(source).await?;
        if !loaded && changes.is_empty() {
            return Err(not_confirmed(
                "the NT did not load it; check the path with list_sd",
                json!({ "preset": self.model_ref().map(|m| m.preset.name.clone()).ok() }),
            ));
        }
        let m = self.model_ref()?;
        Ok(json!({
            "preset": m.preset.name, "slots": self.slots_json(), "appended": append,
            "changes": changes_json(&changes),
        }))
    }

    /// Save the preset to `<preset save folder>/<name>.json`. The NT does
    /// not answer; the file appearing, or its date stamp or size changing,
    /// confirms it. An existing file is refused unless `overwrite`, as the
    /// NT would keep it.
    async fn save_preset(&mut self, overwrite: bool) -> Result<Value, ToolError> {
        let path = {
            let m = self.model_ref()?;
            let folder = m
                .settings
                .iter()
                .find(|s| s.info.name == PRESET_FOLDER_SETTING)
                .map(|s| s.value.display.trim().to_string())
                .filter(|f| f.starts_with('/'))
                .unwrap_or_else(|| PRESET_FOLDER.to_string());
            format!(
                "{}/{}.json",
                folder.trim_end_matches('/'),
                m.preset.name.trim_end()
            )
        };
        let file = |e: &crate::sd::Entry| json!({ "modified": e.modified, "size": e.size });
        let before = crate::ops::stat(&self.session, &path).await?;
        if let Some(e) = &before
            && !overwrite
        {
            return Err(ToolError {
                code: code::INVALID,
                message: format!("{path} exists; pass overwrite to replace it"),
                current: Some(json!({ "path": path, "file": file(e) })),
            });
        }
        // A FAT stamp counts in 2 s steps, and is no later than when the
        // last save was seen: saving the same file again within 2 s of that
        // could leave the stamp as it was. Any file: the card does not tell
        // names apart by case, and other saves may come in between.
        if let Some(seen) = self.last_save {
            tokio::time::sleep_until(seen + FAT_STEP).await;
        }
        self.send(wire::save_preset(overwrite)).await?;
        let deadline = Instant::now() + SAVE;
        let mut last = before.clone();
        loop {
            sleep(PROGRAM_POLL).await;
            // The card may be busy while the NT writes; a gone or silent NT
            // ends the wait.
            let listed = match crate::ops::stat(&self.session, &path).await {
                Err(e) if [code::NT_ABSENT, code::NT_UNRESPONSIVE].contains(&e.code) => {
                    return Err(e);
                }
                r => r,
            };
            if let Ok(now) = listed {
                let changed = match (&before, &now) {
                    (None, Some(_)) => true,
                    (Some(b), Some(n)) => (&b.modified, b.size) != (&n.modified, n.size),
                    _ => false,
                };
                if changed {
                    self.last_save = Some(Instant::now());
                    let n = now.as_ref().expect("changed means it is there");
                    return Ok(json!({
                        "path": path, "saved": true, "created": before.is_none(),
                        "file": file(n),
                    }));
                }
                last = now;
            }
            if Instant::now() >= deadline {
                return Err(not_confirmed(
                    "the preset file did not appear or change; show_screen shows the NT's message",
                    json!({ "path": path, "file": last.as_ref().map(file) }),
                ));
            }
        }
    }

    async fn new_preset(&mut self, source: &Source) -> Result<Value, ToolError> {
        self.send(wire::new_preset()).await?;
        self.settle(Until::Slots(&[]), SETTLE).await?;
        self.reread(source).await?;
        let m = self.model_ref()?;
        if !m.preset.slots.is_empty() {
            return Err(not_confirmed(
                "the NT still has algorithms in its preset",
                json!({ "slots": self.slots_json() }),
            ));
        }
        Ok(json!({ "preset": m.preset.name, "slots": [] }))
    }

    async fn rename_bus(
        &mut self,
        bus: usize,
        name: &str,
        source: &Source,
    ) -> Result<Value, ToolError> {
        let count = self.model_ref()?.preset.bus_names.len();
        if bus == 0 || bus > count {
            return Err(invalid(format!("bus must be 1–{count}")));
        }
        edit::ascii("bus name", name, BUS_NAME_MAX)?;
        self.send(wire::bus_name(bus as u8, name)).await?;
        let session = self.session.clone();
        let reader = Reader::new(&session, Priority::Client);
        let names = reader.bus_names().await.map_err(read_err)?;
        let model = self.model_ref()?;
        let mut new = model.preset.clone();
        if names != new.bus_names {
            self.refresh_bus_enums(&reader, &mut new.slots)
                .await
                .map_err(read_err)?;
        }
        new.bus_names = names;
        let changes = self.commit(new, source).await;
        let held = self
            .model_ref()?
            .preset
            .bus_names
            .get(bus - 1)
            .cloned()
            .unwrap_or_default();
        // An empty name gives the bus its default name back. The NT keeps
        // leading spaces.
        let want = if name.is_empty() {
            self.info.io.map(|io| default_bus_name(&io, bus))
        } else {
            Some(name.trim_end().to_string())
        };
        if want.is_some_and(|w| w != held.trim_end()) {
            return Err(not_confirmed(
                "the NT shows a different bus name",
                json!({ "bus": bus, "name": held }),
            ));
        }
        Ok(json!({ "bus": bus, "name": held, "changes": changes_json(&changes) }))
    }

    async fn set_setting(
        &mut self,
        r: &SettingRef,
        value: &SettingInput,
        save: bool,
        source: &Source,
    ) -> Result<Value, ToolError> {
        let (info, msg, want) = {
            let m = self.model_ref()?;
            if m.settings.is_empty() {
                return Err(invalid("this NT does not offer its settings over MIDI"));
            }
            let s = setting::find(&m.settings, r)?;
            let (msg, want) = setting::write(&s.info, value)?;
            (s.info.clone(), msg, want)
        };
        self.send(msg).await?;
        // The NT answers to a new SysEx ID at once; follow it.
        let old_id = self.session.sysex_id();
        let new_id = want
            .number()
            .filter(|_| info.name == SYSEX_ID_SETTING)
            .and_then(|n| u8::try_from(n).ok())
            .filter(|&id| id != old_id);
        let moved = match new_id {
            Some(id) => self.follow_sysex_id(id).await?,
            None => false,
        };
        if moved && let Some(m) = self.model.as_mut() {
            m.info.sysex_id = self.session.sysex_id();
            self.publish();
        }
        let held = self.await_setting(&info, &want).await?;
        let changes = match self
            .sweep_settings(source.clone(), Priority::Client, false)
            .await
            .map_err(read_err)?
        {
            Swept::Done(c) => c,
            Swept::GaveWay => unreachable!("client re-reads never give way"),
        };
        let now = self
            .model_ref()?
            .settings
            .iter()
            .find(|s| s.info.id == info.id)
            .map(|s| s.value.clone())
            .or(held);
        let mut out = json!({ "id": info.id, "name": info.name });
        if let Some(v) = &now {
            out["display"] = json!(v.display);
            if let Some(raw) = v.raw {
                out["value"] = json!(raw);
            }
        }
        if !now.as_ref().is_some_and(|v| want.held_by(v)) {
            return Err(not_confirmed("the NT shows a different value", out));
        }
        if save {
            self.send(setting::save()).await?;
        }
        out["saved"] = json!(save);
        out["changes"] = json!(changes_json(&changes));
        let mut notes = vec![];
        if save {
            notes.push("the NT does not answer a save; it cannot be confirmed");
        }
        if info.flags & setting_flag::RESTART != 0 {
            notes.push("the NT restarts its audio for this setting");
        }
        if info.flags & setting_flag::REBOOT != 0 {
            notes.push("this setting takes effect when the NT restarts");
        }
        if moved {
            notes.push("the Bridge now addresses the NT by its new SysEx ID");
        }
        if !notes.is_empty() {
            out["note"] = json!(notes.join("; "));
        }
        Ok(out)
    }

    /// `revert_settings`: every setting back as last saved. The NT does not
    /// answer, and the Bridge cannot read the saved values, so what changed
    /// is reported but nothing is confirmed. An unsaved SysEx ID is undone
    /// too: the NT is then found at the ID it answers to.
    async fn revert_settings(&mut self, source: &Source) -> Result<Value, ToolError> {
        if self.model_ref()?.settings.is_empty() {
            return Err(invalid("this NT does not offer its settings over MIDI"));
        }
        self.send(setting::revert()).await?;
        sleep(REVERT_SETTLE).await;
        let moved = self.find_sysex_id().await?;
        if moved && let Some(m) = self.model.as_mut() {
            m.info.sysex_id = self.session.sysex_id();
            self.publish();
        }
        let changes = match self
            .sweep_settings(source.clone(), Priority::Client, false)
            .await
            .map_err(read_err)?
        {
            Swept::Done(c) => c,
            Swept::GaveWay => unreachable!("client re-reads never give way"),
        };
        let mut notes = vec![
            "the NT does not answer a revert, and the saved values cannot be read; changes lists what it altered",
        ];
        if moved {
            notes.push(
                "the SysEx ID went back to its saved value; the Bridge now addresses the NT by it",
            );
        }
        Ok(json!({
            "reverted": true,
            "confirmed": false,
            "sysex_id": self.session.sysex_id(),
            "changes": changes_json(&changes),
            "note": notes.join("; "),
        }))
    }

    /// Find the SysEx ID the NT answers to, for up to `SETTLE` (it may not
    /// answer while it restarts its audio): its current one first, then
    /// every other. Whether it moved.
    async fn find_sysex_id(&self) -> Result<bool, ToolError> {
        let old = self.session.sysex_id();
        let deadline = Instant::now() + SETTLE;
        let absent = || ToolError::new(code::NT_ABSENT, "the NT is absent");
        let left = || deadline.saturating_duration_since(Instant::now());
        loop {
            if self.session.health() == Health::Closed {
                return Err(absent());
            }
            if crate::discovery::probe(&self.session, old, Some(PROBE.min(left())))
                .await
                .is_some()
            {
                return Ok(false);
            }
            for id in crate::discovery::scan_order(Some(old)) {
                if self.session.health() == Health::Closed {
                    return Err(absent());
                }
                if left().is_zero() {
                    break;
                }
                if id != old
                    && crate::discovery::probe(&self.session, id, None)
                        .await
                        .is_some()
                {
                    self.session
                        .set_sysex_id(id)
                        .await
                        .map_err(crate::ops::session_error)?;
                    return Ok(true);
                }
            }
            if self.session.health() == Health::Closed {
                return Err(absent());
            }
            if left().is_zero() {
                return Err(ToolError::new(
                    code::NT_UNRESPONSIVE,
                    "the NT answers at no SysEx ID after the revert",
                ));
            }
            sleep(PROGRAM_POLL).await;
        }
    }

    /// Address the NT by SysEx ID `id` once it answers there (within
    /// `SETTLE`). A probe does not count as the NT not answering, so an NT
    /// that keeps its old ID is still reached there. Whether it moved.
    async fn follow_sysex_id(&self, id: u8) -> Result<bool, ToolError> {
        let deadline = Instant::now() + SETTLE;
        loop {
            if self.session.health() == Health::Closed {
                return Err(ToolError::new(code::NT_ABSENT, "the NT is absent"));
            }
            let wait = PROBE.min(deadline.saturating_duration_since(Instant::now()));
            if crate::discovery::probe(&self.session, id, Some(wait))
                .await
                .is_some()
            {
                self.session
                    .set_sysex_id(id)
                    .await
                    .map_err(crate::ops::session_error)?;
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            sleep(PROGRAM_POLL).await;
        }
    }

    /// Read a setting until it holds `want`, for up to `SETTLE`: the NT may
    /// not answer while it restarts its audio. `None` if it never answered.
    async fn await_setting(
        &self,
        info: &SettingInfo,
        want: &Want,
    ) -> Result<Option<SettingValue>, ToolError> {
        let reader = Reader::new(&self.session, Priority::Client);
        let deadline = Instant::now() + SETTLE;
        let mut last = None;
        loop {
            if let Some(v) = soft(reader.setting_value(info.id, info.kind).await)? {
                if want.held_by(&v) {
                    return Ok(Some(v));
                }
                last = Some(v);
            }
            if Instant::now() >= deadline {
                return Ok(last);
            }
            sleep(PROGRAM_POLL).await;
        }
    }
}

/// A bus's name when it has none of its own: inputs, then outputs, then aux.
fn default_bus_name(io: &crate::protocol::IoLayout, bus: usize) -> String {
    crate::routing::default_bus_name(io, bus as u16)
}
