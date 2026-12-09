//! Confirmed changes (spec §6): check, write, read back what the write can
//! affect, record it as the client's change, and say what the NT now holds.

use super::{Swept, Tracker};
use crate::edit::{
    self, Edit, EditRequest, MappingFields, MappingKind, ValueSpec, change_mapping, section, slot7,
    wire,
};
use crate::model::{Change, NtModel, Preset, Source, diff};
use crate::protocol::{PERF_ITEMS, PerfItem, VisualStyle, unit};
use crate::reader::{ReadError, Reader};
use crate::session::{Health, Priority, Request};
use crate::view::{self, ToolError, code};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::{Instant, sleep};

/// The NT shortens these; a longer name is refused rather than cut.
const SLOT_NAME_MAX: usize = 23;
const BUS_NAME_MAX: usize = 11;
const PRESET_NAME_MAX: usize = 63;
const LABEL_MAX: usize = 14;

/// How long a structural write may take to show, and how often to look.
const SETTLE: Duration = Duration::from_secs(3);
const SETTLE_LOAD: Duration = Duration::from_secs(10);
/// A preset file that cannot be loaded leaves the preset alone; one that can
/// empties it within about 30 ms (fw 1.21).
const LOAD_START: Duration = Duration::from_secs(2);
const SETTLE_POLL: Duration = Duration::from_millis(20);

/// What shows that a structural write has taken effect. The NT answers reads
/// before it has applied such a write (about 25 ms after "new preset" on fw
/// 1.21), and does not answer a header read for a slot that has gone, so a
/// read-back waits for one of these first.
enum Until<'a> {
    /// These algorithms, in this order. Headers are read only once the slot
    /// count matches, so every slot read exists.
    Guids(&'a [String]),
    /// Slot `slot` holds these specifications.
    Specs(u8, &'a [i32]),
    /// The library entry `index` is loaded.
    Loaded(u32),
}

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
    fn commit(&mut self, new: Preset, source: &Source) -> Vec<Change> {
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
                Until::Guids(expected) => {
                    let n = reader.slot_count().await.map_err(read_err)?.slots as usize;
                    let mut same = n == expected.len();
                    for (i, g) in expected.iter().enumerate() {
                        if !same {
                            break;
                        }
                        same = reader.slot_header(i as u8).await.map_err(read_err)?.guid == *g;
                    }
                    same
                }
                Until::Specs(slot, specs) => {
                    let h = reader.slot_header(*slot).await.map_err(read_err)?;
                    h.specifications.as_deref() == Some(*specs)
                }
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
        let model = self.model_ref()?;
        match self.session.health() {
            Health::Responsive => {}
            Health::Unresponsive => {
                return Err(ToolError::new(code::NT_UNRESPONSIVE, "NT not responding"));
            }
            Health::Closed => return Err(ToolError::new(code::NT_ABSENT, "the NT is absent")),
        }
        if let Some(slot) = req.edit.slot() {
            view::slot(model, slot, req.expect.as_ref())?;
        }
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
            Edit::SavePreset { overwrite } => {
                self.send(wire::save_preset(overwrite)).await?;
                json!({
                    "sent": true, "confirmed": false,
                    "note": "the NT does not answer a save; it cannot be confirmed",
                })
            }
            Edit::SetDisplayMode { mode } => {
                self.send(wire::display_mode(mode)).await?;
                json!({
                    "sent": true, "confirmed": false,
                    "note": "the display mode cannot be read back",
                })
            }
            Edit::RemoteControl { action } => {
                for msg in wire::remote(action)? {
                    self.send(msg).await?;
                }
                // What a press or turn did shows up in the next sweep.
                json!({
                    "sent": true, "confirmed": false,
                    "note": "remote control cannot be confirmed; poll changes_since for its effects",
                })
            }
        };
        reply["revision"] = json!(self.revision());
        Ok(reply)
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
                if !v.is_finite() || v.abs() > 32767.0 {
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
        self.send(msg).await?;
        let session = self.session.clone();
        let reader = Reader::new(&session, Priority::Client);
        let values = reader.values(slot8).await.map_err(read_err)?;
        let strings = reader
            .value_strings(slot8, &shape)
            .await
            .map_err(read_err)?;
        let model = self.model_ref()?;
        let mut new = model.preset.clone();
        new.slots[slot].values = values;
        new.slots[slot].value_strings = strings;
        let changes = self.commit(new, source);
        let model = self.model_ref()?;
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
            "name": p.info.name,
            "value": held.map(|v| v.raw),
            "display": display,
            "side_effects": changes_json(&side_effects),
        });
        if held.is_some_and(|v| v.disabled) {
            out["disabled"] = json!(true);
        }
        match requested {
            Ok(v) => {
                out["requested"] = json!(v);
                let expected = v.clamp(p.info.min, p.info.max);
                let held_raw = held.map(|h| h.raw);
                if held_raw == Some(expected) {
                    if expected != v {
                        out["clamped"] = json!(true);
                    }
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
        self.commit(new, source);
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
        self.commit(new, source);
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
        self.send(wire::slot_name(slot8, name)).await?;
        let header = self.read_header(slot8).await?;
        let model = self.model_ref()?;
        let mut new = model.preset.clone();
        new.slots[slot].name = header.name.clone();
        self.commit(new, source);
        let mut out = json!({ "slot": slot, "name": header.name, "requested": name });
        if header.name != name {
            if !name.is_empty() && name.starts_with(&header.name) {
                out["shortened"] = json!(true);
            } else if !name.is_empty() {
                return Err(not_confirmed(
                    "the NT shows a different slot name",
                    json!({ "name": header.name }),
                ));
            }
        }
        Ok(out)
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
        style: VisualStyle,
        source: &Source,
    ) -> Result<Value, ToolError> {
        let slot8 = slot7(slot)?;
        self.send(wire::visual_style(slot8, &style)).await?;
        let header = self.read_header(slot8).await?;
        let model = self.model_ref()?;
        let mut new = model.preset.clone();
        new.slots[slot].style = header.style;
        self.commit(new, source);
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
            if !loaded {
                return Err(not_confirmed(
                    format!("step \"load plug-in\" failed: {} did not load", entry.name),
                    json!({ "slots": self.slots_json() }),
                ));
            }
            steps.push("load plug-in");
        }
        self.send(wire::add(guid, &specs)?).await?;
        let mut expected = self.guids();
        expected.push(guid.to_string());
        self.settle(Until::Guids(&expected), SETTLE).await?;
        let changes = self.reread(source).await?;
        let guids = self.guids();
        if guids.len() != before + 1 || guids.last().map(String::as_str) != Some(guid) {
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
        if let Some(p) = position
            && p < before
        {
            self.send(wire::move_to(slot7(before)?, slot7(p)?)).await?;
            let mut expected = self.guids();
            let g = expected.remove(before);
            expected.insert(p, g);
            self.settle(Until::Guids(&expected), SETTLE).await?;
            all.extend(self.reread(source).await?);
            if self.guids().get(p).map(String::as_str) != Some(guid) {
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
        Ok(json!({
            "slot": slot,
            "guid": guid,
            "specifications": specs,
            "steps": steps,
            "slots": self.slots_json(),
            "changes": changes_json(&all),
        }))
    }

    async fn remove(&mut self, slot: usize, source: &Source) -> Result<Value, ToolError> {
        let before = self.guids();
        if slot >= before.len() {
            return Err(invalid("no such slot"));
        }
        self.send(wire::remove(slot7(slot)?)).await?;
        let mut expected = before.clone();
        expected.remove(slot);
        self.settle(Until::Guids(&expected), SETTLE).await?;
        let changes = self.reread(source).await?;
        if self.guids() != expected {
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
        let before = self.guids();
        if to >= before.len() {
            return Err(invalid(format!(
                "to must be 0–{}",
                before.len().saturating_sub(1)
            )));
        }
        if to == slot {
            return Ok(json!({ "slot": to, "slots": self.slots_json(), "changes": [] }));
        }
        self.send(wire::move_to(slot7(slot)?, slot7(to)?)).await?;
        let mut expected = before.clone();
        let g = expected.remove(slot);
        expected.insert(to, g);
        self.settle(Until::Guids(&expected), SETTLE).await?;
        let changes = self.reread(source).await?;
        if self.guids() != expected {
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
        self.commit(new, source);
        if held != name {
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

    async fn new_preset(&mut self, source: &Source) -> Result<Value, ToolError> {
        self.send(wire::new_preset()).await?;
        self.settle(Until::Guids(&[]), SETTLE).await?;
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
        let changes = self.commit(new, source);
        let held = self.model_ref()?.preset.bus_names[bus - 1].clone();
        if !name.is_empty() && held != name {
            return Err(not_confirmed(
                "the NT shows a different bus name",
                json!({ "bus": bus, "name": held }),
            ));
        }
        Ok(json!({ "bus": bus, "name": held, "changes": changes_json(&changes) }))
    }
}
