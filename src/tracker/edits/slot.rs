//! Parameter, mapping, performance page, slot name, and visual style edits.

use super::{PROGRAM_POLL, Tracker, changes_json, invalid, not_confirmed, read_err};
use crate::edit::{
    self, MappingFields, MappingKind, StylePatch, ValueSpec, change_mapping, section, slot7, wire,
};
use crate::model::{Change, PROGRAM_PARAMETER, Source, has_dynamic_shape};
use crate::protocol::{PERF_ITEMS, PerfItem, unit};
use crate::reader::{ReadError, Reader};
use crate::session::{Priority, SessionError};
use crate::view::{self, ToolError, code};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::{Instant, sleep};

/// The NT shortens these; a longer name is refused rather than cut.
const SLOT_NAME_MAX: usize = 23;
const LABEL_MAX: usize = 14;
/// How long a Lua Script or Three Pot slot may take to load a program (~1 s measured).
const PROGRAM_LOAD: Duration = Duration::from_secs(3);
/// The parameter that bypasses a slot.
const BYPASS_PARAMETER: &str = "Bypass";

fn perf_json(i: &PerfItem) -> Value {
    json!({
        "item": i.index, "slot": i.slot, "parameter": i.parameter,
        "min": i.min, "max": i.max,
        "upper_label": i.upper_label, "lower_label": i.lower_label,
    })
}

impl Tracker {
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

    pub(super) async fn set_parameter(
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
            let got = old
                .map(|v| v.raw.to_string())
                .unwrap_or_else(|| "unknown".into());
            return Err(ToolError::new(
                code::STALE_EXPECTATION,
                format!("{} is {got} (not {want})", p.info.name),
            )
            .with_current(json!({
                "value": old.map(|v| v.raw),
                "display": view::display(model, s, n),
            })));
        }
        let slot8 = slot7(slot)?;
        // `requested`: the raw value asked for, or the text.
        let (msg, requested) = match value {
            ValueSpec::Raw(v) => (wire::set_value(slot8, n, v)?, Ok(v)),
            ValueSpec::Scaled(x) => {
                let v = (x * 10f64.powi(p.info.power_of_ten as i32)).round();
                if !(-32768.0..=32767.0).contains(&v) {
                    return Err(invalid(format!(
                        "`scaled` value {x} scales outside 16-bit range for {} (raw {}–{}, power_of_ten {})",
                        p.info.name, p.info.min, p.info.max, p.info.power_of_ten
                    ))
                    .with_current(json!({
                        "min": p.info.min,
                        "max": p.info.max,
                        "power_of_ten": p.info.power_of_ten,
                    })));
                }
                (wire::set_value(slot8, n, v as i32)?, Ok(v as i32))
            }
            ValueSpec::Text(t) if p.info.unit == unit::ENUM => {
                let want = t.trim().to_lowercase();
                let Some(i) = p.enums.iter().position(|e| e.trim().to_lowercase() == want) else {
                    let options: Vec<&str> = p.enums.iter().map(|e| e.trim()).collect();
                    let msg = if options.len() <= 12 {
                        format!(
                            "\"{t}\" is not a valid option for {}; valid options: {}",
                            p.info.name,
                            options.join(", ")
                        )
                    } else {
                        format!(
                            "\"{t}\" is not one of {}'s {} options (see `current.options`)",
                            p.info.name,
                            options.len()
                        )
                    };
                    return Err(ToolError::new(code::NOT_FOUND, msg)
                        .with_current(json!({ "options": options })));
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
                return Err(invalid(format!(
                    "{} takes a number (raw {}–{}), not text; pass `value` or `scaled`",
                    p.info.name, p.info.min, p.info.max
                ))
                .with_current(json!({
                    "min": p.info.min,
                    "max": p.info.max,
                    "power_of_ten": p.info.power_of_ten,
                })));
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
                let (strings, named) = reader
                    .read_value_strings(slot8, &shape, &values, Some((&old_values, &old_strings)))
                    .await
                    .map_err(read_err)?;
                let c = self
                    .update_preset(source, |new| {
                        new.slots[slot].values = values;
                        new.slots[slot].value_strings = strings;
                        new.slots[slot].shape = named;
                    })
                    .await?;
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

    pub(super) async fn set_mapping(
        &mut self,
        slot: usize,
        parameter: &view::ParamRef,
        kind: MappingKind,
        f: &MappingFields,
        source: &Source,
    ) -> Result<Value, ToolError> {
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
        self.update_preset(source, |new| {
            new.slots[slot].set_mapping(n, back.clone());
        })
        .await?;
        self.fresh.mark_param_mapping(slot, n, Instant::now());
        let range = section(kind);
        let mapped = view::mapping_value(&back);
        if back.raw.get(range.clone()) != raw.get(range) {
            return Err(not_confirmed("the NT holds a different mapping", mapped));
        }
        Ok(json!({
            "slot": slot,
            "parameter": n,
            "name": info.name,
            "mapping": mapped,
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
                "`item` must be 0–{} for a `perf_page` mapping",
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
        self.update_preset(source, |new| new.set_perf_item(item, back.clone()))
            .await?;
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

    pub(super) async fn rename_slot(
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
                .ok_or_else(|| {
                    invalid("this algorithm's default name is not in the library; pass a non-empty `name`")
                })?
        } else {
            name.trim().to_string()
        };
        self.send(wire::slot_name(slot8, &want)).await?;
        let header = self.read_header(slot8).await?;
        self.update_preset(source, |new| {
            new.slots[slot].name = header.name.clone();
        })
        .await?;
        // The NT trims names.
        if header.name != want {
            return Err(not_confirmed(
                "the NT shows a different slot name",
                json!({ "name": header.name }),
            ));
        }
        Ok(json!({ "slot": slot, "name": header.name, "requested": name }))
    }

    pub(super) async fn set_style(
        &mut self,
        slot: usize,
        patch: StylePatch,
        source: &Source,
    ) -> Result<Value, ToolError> {
        let style = patch.apply(self.model_ref()?.preset.slots[slot].style)?;
        let slot8 = slot7(slot)?;
        self.send(wire::visual_style(slot8, &style)).await?;
        let header = self.read_header(slot8).await?;
        self.update_preset(source, |new| {
            new.slots[slot].style = header.style;
        })
        .await?;
        if header.style != Some(style) {
            return Err(not_confirmed(
                "the NT shows a different visual style",
                json!({ "visual_style": header.style }),
            ));
        }
        Ok(json!({ "slot": slot, "visual_style": header.style }))
    }
}
