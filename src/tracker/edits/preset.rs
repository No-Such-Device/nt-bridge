//! Preset-level and slot-layout edits: add, remove, move, respecify, rename,
//! load, save, new preset, and bus rename.

use super::{
    PROGRAM_POLL, SETTLE, SETTLE_LOAD, SETTLE_POLL, SlotId, Tracker, Until, changes_json, invalid,
    not_confirmed, read_err,
};
use crate::edit::{self, slot7, wire};
use crate::model::Source;
use crate::reader::Reader;
use crate::session::Priority;
use crate::view::{self, SpecPolicy, ToolError, code};
use serde_json::{Value, json};
use std::time::Duration;
use tokio::time::{Instant, sleep};

const BUS_NAME_MAX: usize = 11;
const PRESET_NAME_MAX: usize = 20;

const INDISTINGUISHABLE: &str = "the slots it moved among hold the same algorithm, name and \
specifications, so the NT shows no difference: the move is not confirmed";

/// A preset file that cannot be loaded leaves the preset alone; one that can
/// empties it within about 30 ms (fw 1.21).
const LOAD_START: Duration = Duration::from_secs(2);
/// The setting naming the folder presets are saved in, and its default.
const PRESET_FOLDER_SETTING: &str = "Preset save folder";
const PRESET_FOLDER: &str = "/presets";
/// How long a preset save may take to show on the SD card.
const SAVE: Duration = Duration::from_secs(5);
/// A FAT date stamp's step.
const FAT_STEP: Duration = Duration::from_secs(2);

impl Tracker {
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

    /// Re-read one algorithm's `0x31` library entry and keep the model in sync.
    async fn refresh_library_entry(
        &mut self,
        index: u32,
    ) -> Result<crate::protocol::LibraryEntry, ToolError> {
        let reader = Reader::new(&self.session, Priority::Client);
        let now = reader.algorithm(index).await.map_err(read_err)?;
        let mut changed = false;
        if let Some(m) = self.model.as_mut()
            && let Some(e) = m.library.iter_mut().find(|e| e.index == index)
            && *e != now
        {
            *e = now.clone();
            changed = true;
        }
        if changed {
            self.publish();
        }
        Ok(now)
    }

    /// Ask `0x39` whether `(guid, specs)` fits in memory. Returns the names of
    /// exhausted pools and the memory report only when the NT confirms it does
    /// not fit.
    async fn memory_shortfall(
        &self,
        guid: &str,
        specs: &[i32],
    ) -> Option<(Vec<&'static str>, Value)> {
        let library = self.model.as_ref()?.library.clone();
        let mem = crate::ops::memory(&self.session, &library, guid, specs)
            .await
            .ok()?;
        if mem["fits"] != false {
            return None;
        }
        let exhausted: Vec<&'static str> = [
            ("sram", "SRAM"),
            ("dram", "DRAM"),
            ("dtc", "DTC"),
            ("itc", "ITC"),
        ]
        .into_iter()
        .filter(|(k, _)| mem["pools"][*k]["fits"] == false)
        .map(|(_, label)| label)
        .collect();
        Some((exhausted, mem))
    }

    /// Ensure a plug-in library entry is loaded on the NT (`0x38` if needed),
    /// returning `(fresh_entry, did_load)`.
    async fn ensure_plugin_loaded(
        &mut self,
        entry: crate::protocol::LibraryEntry,
        fail_prefix: &str,
    ) -> Result<(crate::protocol::LibraryEntry, bool), ToolError> {
        // Live-check plug-in state: a preset load with "Unload automatically"
        // can unload plug-ins, and an unloaded plug-in reports 0 specifications
        // until 0x38 loads it.
        let mut entry = self.refresh_library_entry(entry.index).await?;
        if entry.is_loaded {
            return Ok((entry, false));
        }
        self.send(wire::load_plugin(&entry.guid)?).await?;
        self.settle(Until::Loaded(entry.index), SETTLE_LOAD).await?;
        entry = self.refresh_library_entry(entry.index).await?;
        if !entry.is_loaded {
            return Err(not_confirmed(
                format!(
                    "{fail_prefix}{} did not load (check show_screen for any NT message)",
                    entry.name
                ),
                json!({
                    "guid": entry.guid,
                    "name": entry.name,
                    "loaded": false,
                    "slots": self.slots_json(),
                }),
            ));
        }
        Ok((entry, true))
    }

    pub(super) async fn load_plugin(&mut self, guid: &str) -> Result<Value, ToolError> {
        let entry = view::algorithm(&self.model_ref()?.library, guid)?.clone();
        if !entry.is_plugin {
            return Err(invalid(format!(
                "{} (\"{}\") is a built-in algorithm, not a plug-in; use add_algorithm directly",
                entry.name, entry.guid
            )));
        }
        let (entry, did_load) = self.ensure_plugin_loaded(entry, "").await?;
        let mut out = json!({
            "guid": entry.guid,
            "name": entry.name,
            "loaded": true,
            "already_loaded": !did_load,
            "specifications": entry.specifications,
        });
        if let Some(f) = &entry.filename {
            out["filename"] = json!(f);
        }
        Ok(out)
    }

    pub(super) async fn add(
        &mut self,
        guid: &str,
        specifications: Option<Vec<i32>>,
        position: Option<usize>,
        source: &Source,
    ) -> Result<Value, ToolError> {
        let model = self.model_ref()?;
        let mut entry = view::algorithm(&model.library, guid)?.clone();
        let before = model.preset.slots.len();
        if let Some(p) = position
            && p > before
        {
            return Err(invalid(format!(
                "`position` {p} is past the end (valid: 0–{before}, or omit `position` to append at {before})"
            )));
        }
        let mut steps = Vec::new();
        if entry.is_plugin {
            let (fresh, did_load) = self
                .ensure_plugin_loaded(entry, "step \"load plug-in\" failed: ")
                .await?;
            entry = fresh;
            if did_load {
                steps.push("load plug-in");
            }
        }
        // Resolve specifications after any plug-in load so newly loaded
        // plug-ins use their actual specification table and defaults.
        let specs =
            view::resolve_specifications(&entry, specifications.as_deref(), SpecPolicy::Exact)?;
        let mut expected = self.ids();
        expected.push(SlotId {
            guid: guid.to_string(),
            name: None,
            specs: Some(specs.clone()),
        });
        let changes = match self
            .apply_slot_layout(wire::add(guid, &specs)?, &expected, source, || {
                format!(
                    "step \"add\" failed: the NT did not add {} (check show_screen for any NT message)",
                    entry.name
                )
            })
            .await
        {
            Ok(c) => c,
            Err(mut e) if e.code == code::NOT_CONFIRMED => {
                if let Some((pools, mem)) = self.memory_shortfall(guid, &specs).await {
                    let which = if pools.is_empty() {
                        "insufficient memory".to_string()
                    } else {
                        format!("out of memory ({})", pools.join(", "))
                    };
                    e.message = format!(
                        "step \"add\" failed: {} does not fit ({which})",
                        entry.name
                    );
                    if let Some(obj) = e.current.as_mut().and_then(Value::as_object_mut) {
                        obj.insert("memory".into(), mem);
                    }
                }
                return Err(e);
            }
            Err(e) => return Err(e),
        };
        steps.push("add");
        let mut slot = before;
        let mut all = changes;
        let mut note = None;
        if let Some(p) = position
            && p < before
        {
            let now = self.ids();
            let mut expected = now.clone();
            let g = expected.remove(before);
            expected.insert(p, g);
            if expected == now {
                note = Some(INDISTINGUISHABLE);
            }
            all.extend(
                self.apply_slot_layout(
                    wire::move_to(slot7(before)?, slot7(p)?),
                    &expected,
                    source,
                    || {
                        format!(
                            "step \"move\" failed: {} stayed at slot {before}",
                            entry.name
                        )
                    },
                )
                .await?,
            );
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

    pub(super) async fn remove(
        &mut self,
        slot: usize,
        source: &Source,
    ) -> Result<Value, ToolError> {
        let before = self.guids();
        let mut expected = self.ids();
        expected.remove(slot);
        let changes = self
            .apply_slot_layout(wire::remove(slot7(slot)?), &expected, source, || {
                "the NT did not remove the algorithm".into()
            })
            .await?;
        Ok(json!({
            "removed": before[slot],
            "slots": self.slots_json(),
            "changes": changes_json(&changes),
        }))
    }

    pub(super) async fn move_slot(
        &mut self,
        slot: usize,
        to: usize,
        source: &Source,
    ) -> Result<Value, ToolError> {
        let before = self.ids();
        if to >= before.len() {
            return Err(invalid(format!(
                "`to` must be 0–{} (preset has {} slots)",
                before.len().saturating_sub(1),
                before.len()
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
        let changes = self
            .apply_slot_layout(
                wire::move_to(slot7(slot)?, slot7(to)?),
                &expected,
                source,
                || "the NT did not move the algorithm there".into(),
            )
            .await?;
        Ok(json!({ "slot": to, "slots": self.slots_json(), "changes": changes_json(&changes) }))
    }

    pub(super) async fn respecify(
        &mut self,
        slot: usize,
        specifications: &[i32],
        source: &Source,
    ) -> Result<Value, ToolError> {
        let (guid, entry) = {
            let model = self.model_ref()?;
            let guid = model.preset.slots[slot].guid.clone();
            let entry = model.library.iter().find(|a| a.guid == guid).cloned();
            (guid, entry)
        };
        if let Some(mut entry) = entry {
            if entry.is_plugin && !entry.is_loaded {
                entry = self.refresh_library_entry(entry.index).await?;
            }
            view::resolve_specifications(&entry, Some(specifications), SpecPolicy::Exact)?;
        }
        let slot8 = slot7(slot)?;
        self.send(wire::respecify(slot8, specifications)?).await?;
        self.settle(Until::Specs(slot8, specifications), SETTLE)
            .await?;
        let changes = self.reread(source).await?;
        let model = self.model_ref()?;
        let held = model
            .preset
            .slots
            .get(slot)
            .map(|s| s.specifications.clone());
        if held.as_deref() != Some(specifications) {
            if let Some((pools, mem)) = self.memory_shortfall(&guid, specifications).await {
                let which = if pools.is_empty() {
                    "insufficient memory".to_string()
                } else {
                    format!("out of memory ({})", pools.join(", "))
                };
                return Err(not_confirmed(
                    format!("the NT did not take those specifications ({which})"),
                    json!({ "specifications": held, "memory": mem }),
                ));
            }
            return Err(not_confirmed(
                "the NT did not take those specifications (check show_screen for any NT message)",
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

    pub(super) async fn rename_preset(
        &mut self,
        name: &str,
        source: &Source,
    ) -> Result<Value, ToolError> {
        edit::ascii("preset name", name, PRESET_NAME_MAX)?;
        if name.trim().is_empty() {
            return Err(invalid("preset name may not be empty or whitespace"));
        }
        if name.contains('/') || name.contains('\\') {
            return Err(invalid(
                "preset name may not contain / or \\ (it is used as the filename by save_preset)",
            ));
        }
        self.send(wire::preset_name(name)).await?;
        let held = Reader::new(&self.session, Priority::Client)
            .preset_name()
            .await
            .map_err(read_err)?;
        self.update_preset(source, |new| new.name = held.clone())
            .await?;
        // The NT trims names.
        if held.trim() != name.trim() {
            return Err(not_confirmed(
                "the NT shows a different preset name",
                json!({ "name": held }),
            ));
        }
        Ok(json!({ "name": held, "saved": false }))
    }

    pub(super) async fn load(
        &mut self,
        path: &str,
        append: bool,
        source: &Source,
    ) -> Result<Value, ToolError> {
        crate::ops::check_path(path)?;
        if path == "/" {
            return Err(invalid(
                "give a preset file path such as \"/presets/MyPreset.json\" (use list_sd with path \"/presets\" to browse)",
            ));
        }
        edit::ascii("path", path, 255)?;
        // Read live count and name so settle_load compares against hardware
        // rather than a cache that may predate a front-panel edit.
        let reader = Reader::new(&self.session, Priority::Client);
        let count = reader.slot_count().await.map_err(read_err)?.slots as usize;
        let name = reader.preset_name().await.map_err(read_err)?;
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
    pub(super) async fn save_preset(&mut self, overwrite: bool) -> Result<Value, ToolError> {
        // Read live preset name and save folder so a front-panel rename or
        // setting change never causes us to stat the wrong file.
        let folder_setting = self
            .model_ref()?
            .settings
            .iter()
            .find(|s| s.info.name == PRESET_FOLDER_SETTING)
            .map(|s| (s.info.id, s.info.kind));
        let reader = Reader::new(&self.session, Priority::Client);
        let live_name = reader.preset_name().await.map_err(read_err)?;
        let stem = live_name.trim_end();
        if stem.trim().is_empty() || stem.contains('/') || stem.contains('\\') {
            return Err(invalid(format!(
                "cannot save preset \"{live_name}\": call rename_preset with a valid filename first"
            )));
        }
        let live_folder = match folder_setting {
            Some((id, kind)) => reader
                .setting_value(id, kind)
                .await
                .ok()
                .map(|v| v.display.trim().to_string())
                .filter(|f| f.starts_with('/')),
            None => None,
        };
        let folder = live_folder.unwrap_or_else(|| {
            self.model_ref()
                .ok()
                .and_then(|m| {
                    m.settings
                        .iter()
                        .find(|s| s.info.name == PRESET_FOLDER_SETTING)
                        .map(|s| s.value.display.trim().to_string())
                        .filter(|f| f.starts_with('/'))
                })
                .unwrap_or_else(|| PRESET_FOLDER.to_string())
        });
        let path = format!("{}/{}.json", folder.trim_end_matches('/'), stem);
        let file = |e: &crate::sd::Entry| json!({ "modified": e.modified, "size": e.size });
        let before = crate::ops::stat(&self.session, &path).await?;
        if let Some(e) = &before
            && !overwrite
        {
            return Err(ToolError::new(
                code::INVALID,
                format!(
                    "{path} exists; pass overwrite: true to replace it (or call rename_preset first)"
                ),
            )
            .with_current(json!({ "path": path, "file": file(e) })));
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

    pub(super) async fn new_preset(&mut self, source: &Source) -> Result<Value, ToolError> {
        self.apply_slot_layout(wire::new_preset(), &[], source, || {
            "the NT still has algorithms in its preset".into()
        })
        .await?;
        let m = self.model_ref()?;
        Ok(json!({ "preset": m.preset.name, "slots": [] }))
    }

    pub(super) async fn rename_bus(
        &mut self,
        bus: usize,
        name: &str,
        source: &Source,
    ) -> Result<Value, ToolError> {
        let count = self.model_ref()?.preset.bus_names.len();
        if bus == 0 || bus > count {
            return Err(invalid(format!(
                "`bus` must be 1–{count} (1-based bus number; pass an empty name to restore the default)"
            )));
        }
        let bus_b = u8::try_from(bus)
            .ok()
            .filter(|b| *b < 0x80)
            .ok_or_else(|| invalid(format!("bus {bus} is out of range")))?;
        edit::ascii("bus name", name, BUS_NAME_MAX)?;
        self.send(wire::bus_name(bus_b, name)).await?;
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
            self.info.io.map(|io| io.default_bus_name(bus as u16))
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
}
