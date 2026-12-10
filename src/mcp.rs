//! The Bridge's MCP tools (spec §8): reads served from the NT model,
//! live operations (screen, CPU, memory, SD card), confirmed edits, and
//! the few requests the NT cannot confirm.

use crate::edit::setting::{SettingInput, SettingRef};
use crate::edit::{
    DisplayMode, Edit, EditRequest, MappingFields, MappingKind, MidiType, Remote, StylePatch,
    ValueSpec,
};
use crate::registry::{NtEntry, NtStatus, Registry};
use crate::view::{self, Expect, Paging, ParamRef, ToolError, code};
use base64::Engine;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::service::RequestContext;
use rmcp::{RoleServer, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

fn b64() -> base64::engine::GeneralPurpose {
    base64::engine::general_purpose::STANDARD
}

fn decode_base64(input: &str, what: &str, max: usize) -> Result<Vec<u8>, ToolError> {
    let trimmed = input.trim();
    let max_encoded = max.div_ceil(3).saturating_mul(4);
    if trimmed.len() > max_encoded {
        let pad = if trimmed.ends_with("==") {
            2
        } else {
            usize::from(trimmed.ends_with('='))
        };
        let est = (trimmed.len() / 4).saturating_mul(3).saturating_sub(pad);
        return Err(ToolError::too_large(what, est.max(max + 1) as u64, max));
    }
    let bytes = b64().decode(trimmed).map_err(|e| {
        ToolError::new(
            code::INVALID,
            format!("bad base64: {e}; pass standard base64 (or use `text` for UTF-8 files)"),
        )
    })?;
    if bytes.len() > max {
        return Err(ToolError::too_large(what, bytes.len() as u64, max));
    }
    Ok(bytes)
}

const INSTRUCTIONS: &str = "Tools for disting NT modules attached to this Bridge. \
Call `show_guide` for the condensed official disting NT operator manual (overview plus deep dives on signal-flow, mappings, presets, polysynths, sd-card, and controls, or keyword search via `query`). \
Every hardware tool takes an optional `nt` (an NT name from list_nts; omit it when only one NT is connected). \
Slots are addressed by position from 0; parameters by number, or by `name` plus `occurrence` (from 1). \
Parameter numbers depend on the algorithm and its specifications, so read them with show_slot rather than assuming them. \
Every reply carries the NT's `revision`; poll changes_since with it to learn what changed, whoever changed it. \
Edits are confirmed: the Bridge writes, reads back, and replies with what the NT now holds (or not_confirmed). \
Pass `expect: {guid, specifications}` with slot edits so a slot that changed under you is refused (stale_expectation). \
rename_preset and edits do not save the preset; save_preset does. \
Action parameters (Randomise, Reset, Clear and the like) act when set from 0 to 1. Some then hold 1, so set 0 first to act again; others set themselves back to 0, which the reply marks `reset`. \
When the NT's \"Add algorithms bypassed\" setting (show_settings) is Yes, a newly added algorithm starts with Bypass on and does nothing until Bypass is set off; a bypassed Lua Script slot also loads no program. Setting a Lua Script slot's Program loads a script about a second later, giving the slot new parameters (read them with show_slot). \
Edits that change which buses slots read or write say so in `routing_changed`; show_routing shows the whole routing. \
SD-card tools take absolute paths (list_sd with path / to start). A large read holds the NT for a while (about 32 KB/s); replies then carry `stale_since`. \
Errors are {code, message, current?}.";

/// Names each edit in change events: a Bridge-wide sequence number and the
/// MCP request ID (which repeats across sessions).
static EDITS: AtomicU64 = AtomicU64::new(0);

const REQUEST_ID_MAX: usize = 64;

fn request_name(ctx: &RequestContext<RoleServer>) -> String {
    let n = EDITS.fetch_add(1, Ordering::Relaxed) + 1;
    let raw = serde_json::to_string(&ctx.id).unwrap_or_default();
    let id: String = raw.trim_matches('"').chars().take(REQUEST_ID_MAX).collect();
    format!("{n}:{id}")
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GuideArgs {
    /// Guide topic to read: `overview` (default), `signal-flow`, `mappings`, `presets`, `polysynths`, `sd-card`, or `controls` (also accepts aliases like `routing`, `midi`, `cv`, `tuning`, `lua`, `plugins`, `hardware`).
    pub topic: Option<String>,
    /// Keyword or phrase to search across the entire condensed disting NT manual (e.g. "overload", "Volts", "Serum", "Tintinnabuli").
    pub query: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NtArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShowSlotArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Slot position, from 0.
    pub slot: usize,
    /// Include each parameter's range, default, unit, enum strings, I/O role
    /// and mapping, and the slot's pages.
    pub detail: Option<bool>,
    /// First parameter to list. Default 0.
    pub offset: Option<usize>,
    /// Parameters to list, at most 100. Default 64 (32 with detail).
    pub limit: Option<usize>,
    /// Refuse if the slot no longer holds this algorithm.
    pub expect: Option<Expect>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShowParameterArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Slot position, from 0.
    pub slot: usize,
    /// Parameter number within the slot.
    pub parameter: Option<u16>,
    /// Parameter name (case-insensitive); used when `parameter` is omitted.
    pub name: Option<String>,
    /// Which occurrence of `name`, from 1. Default 1.
    pub occurrence: Option<u32>,
    /// Refuse if the slot no longer holds this algorithm.
    pub expect: Option<Expect>,
}

impl ShowParameterArgs {
    fn param_ref(&self) -> ParamRef {
        ParamRef {
            parameter: self.parameter,
            name: self.name.clone(),
            occurrence: self.occurrence,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Text the parameter name contains (case-insensitive).
    pub query: String,
    /// Only this slot.
    pub slot: Option<usize>,
    pub offset: Option<usize>,
    /// Default 50, at most 100.
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AlgorithmsArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Text the algorithm's name or GUID contains (case-insensitive).
    pub query: Option<String>,
    pub offset: Option<usize>,
    /// Default 50, at most 100.
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SettingsArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Text the setting's name or menu group contains (case-insensitive).
    pub query: Option<String>,
    pub offset: Option<usize>,
    /// Default and most 100.
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetSettingArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// The setting's id from show_settings.
    pub id: Option<u16>,
    /// The setting's name; put its menu group in front when two share a
    /// name ("I2C > CC changes view").
    pub name: Option<String>,
    /// The number the setting stores.
    pub value: Option<i64>,
    /// One of its options (e.g. "Yes"), a name's text, or a 64-bit set as
    /// hex ("0xff").
    pub text: Option<String>,
    /// Also save every setting as it then stands, so they survive the NT
    /// being switched off. Default false.
    pub save: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ChangesArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// The revision you last saw; 0 for the whole history.
    pub revision: u64,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetParameterArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Slot position, from 0.
    pub slot: usize,
    /// Parameter number within the slot.
    pub parameter: Option<u16>,
    /// Parameter name (case-insensitive); used when `parameter` is omitted.
    pub name: Option<String>,
    /// Which occurrence of `name`, from 1. Default 1.
    pub occurrence: Option<u32>,
    /// The raw value the NT stores (see show_parameter's min/max).
    pub value: Option<i32>,
    /// The value as displayed, e.g. 72.5 for a parameter shown with one
    /// decimal; scaled by its power of ten.
    pub scaled: Option<f64>,
    /// An enum string (e.g. "On"), or the text of a text parameter.
    pub text: Option<String>,
    /// Refuse unless the parameter currently holds this raw value.
    pub expect_value: Option<i32>,
    /// Refuse if the slot no longer holds this algorithm.
    pub expect: Option<Expect>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FocusArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Slot position, from 0.
    pub slot: usize,
    /// Parameter number within the slot.
    pub parameter: Option<u16>,
    /// Parameter name (case-insensitive); used when `parameter` is omitted.
    pub name: Option<String>,
    /// Which occurrence of `name`, from 1. Default 1.
    pub occurrence: Option<u32>,
    /// Refuse if the slot no longer holds this algorithm.
    pub expect: Option<Expect>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TuningArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// The text of a Scala scale (.scl) file.
    pub scl: Option<String>,
    /// The text of a Scala keyboard mapping (.kbm) file.
    pub kbm: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScreenArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Pixel size, 1–4 (default 2: 512×128).
    pub scale: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MemoryArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Algorithm GUID from list_algorithms.
    pub guid: String,
    /// Up to three specification values, as list_algorithms gives their
    /// ranges; omitted ones take the algorithm's defaults.
    #[serde(default)]
    pub specifications: Vec<i32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ListSdArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Directory, from the root: "/", "/presets", "/programs/plug-ins".
    pub path: Option<String>,
    pub offset: Option<usize>,
    /// Default and most 100.
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SdPathArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// File path from the root, e.g. "/presets/My preset.json".
    pub path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SdDirArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Directory path from the root, e.g. "/samples/drums"; its parent must exist.
    pub path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RenameSdArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// The file or directory, from the root.
    pub from: String,
    /// Its new path, from the root. May be in another directory, which must exist.
    pub to: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadSdArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// File path from the root, e.g. "/presets/My preset.json".
    pub path: String,
    /// Return the content as `text` (it must be UTF-8) instead of `base64`.
    pub as_text: Option<bool>,
    /// First byte to return. Default 0; a reply that stops short gives the
    /// next one as `next_offset`.
    pub offset: Option<usize>,
    /// Bytes to return, 1–65536. Default 32768.
    pub length: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WriteSdArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// File path from the root; its directory must exist.
    pub path: String,
    /// The content as text. Give this or `base64`.
    pub text: Option<String>,
    /// The content, base64-encoded. Give this or `text`.
    pub base64: Option<String>,
    /// Replace the file if it exists.
    pub overwrite: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InstallPluginArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// The plug-in's file name, relative to /programs/plug-ins, ending in .o.
    pub filename: String,
    /// The plug-in, base64-encoded.
    pub base64: String,
    /// Replace the file if it exists.
    pub overwrite: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LoadPluginArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Plug-in algorithm GUID from list_algorithms.
    pub guid: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SetMappingArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Slot position, from 0.
    pub slot: usize,
    /// Parameter number within the slot.
    pub parameter: Option<u16>,
    /// Parameter name (case-insensitive); used when `parameter` is omitted.
    pub name: Option<String>,
    /// Which occurrence of `name`, from 1. Default 1.
    pub occurrence: Option<u32>,
    /// Which mapping: cv, midi, i2c or perf_page.
    pub kind: MappingKind,
    /// CV: where the input bus is read: 0 = as it is just before this slot,
    /// 1 = the module's inputs, n ≥ 2 = the outputs of slot n−2.
    pub source: Option<u8>,
    /// CV: the bus to read, 0 = none (unmapped).
    pub input: Option<u8>,
    /// CV: unipolar.
    pub unipolar: Option<bool>,
    /// CV: gate.
    pub gate: Option<bool>,
    /// CV: volts for the full range.
    pub volts: Option<u8>,
    /// CV: signed delta, -32768–32767 (negative values invert modulation).
    pub delta: Option<i16>,
    /// MIDI: channel 0–15.
    pub channel: Option<u8>,
    /// MIDI: CC or note number 0–127; I2C: control 0–255.
    pub cc: Option<u16>,
    /// MIDI: what the mapping responds to.
    pub midi_type: Option<MidiType>,
    /// MIDI, I2C, perf page: on or off.
    pub enabled: Option<bool>,
    /// MIDI, I2C: symmetric.
    pub symmetric: Option<bool>,
    /// MIDI: relative.
    pub relative: Option<bool>,
    /// MIDI, I2C, perf page: range minimum.
    pub min: Option<i32>,
    /// MIDI, I2C, perf page: range maximum.
    pub max: Option<i32>,
    /// MIDI: show the parameter when it changes.
    pub view_change: Option<bool>,
    /// MIDI, I2C: ignore while the algorithm is bypassed.
    pub ignore_when_bypassed: Option<bool>,
    /// Perf page: item 0–29.
    pub item: Option<u8>,
    /// Perf page: upper label, up to 14 printable ASCII characters.
    pub upper_label: Option<String>,
    /// Perf page: lower label, up to 14 printable ASCII characters.
    pub lower_label: Option<String>,
    /// Refuse if the slot no longer holds this algorithm.
    pub expect: Option<Expect>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SlotArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Slot position, from 0.
    pub slot: usize,
    /// Refuse if the slot no longer holds this algorithm.
    pub expect: Option<Expect>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RenameSlotArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    pub slot: usize,
    /// The slot's display name, up to 23 printable ASCII characters; empty
    /// gives it the algorithm's own name back.
    pub name: String,
    pub expect: Option<Expect>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VisualStyleArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    pub slot: usize,
    /// 0–15. Omitted fields keep their current value.
    pub left_indent: Option<u8>,
    pub right_indent: Option<u8>,
    pub line_above: Option<bool>,
    pub line_below: Option<bool>,
    /// Bracket style number.
    pub bracket: Option<u8>,
    pub expect: Option<Expect>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AddArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Algorithm GUID from list_algorithms, e.g. "clck".
    pub guid: String,
    /// Specification values; default: the algorithm's defaults.
    pub specifications: Option<Vec<i32>>,
    /// Slot position to put it at; default: the end.
    pub position: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MoveArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    pub slot: usize,
    /// The position it should end up at.
    pub to: usize,
    pub expect: Option<Expect>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RespecifyArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    pub slot: usize,
    /// All specification values, in order.
    pub specifications: Vec<i32>,
    pub expect: Option<Expect>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NameArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    pub name: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LoadArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// The preset file on the SD card, e.g. "/presets/Huron.json".
    pub path: String,
    /// Add its algorithms to the current preset instead of replacing it.
    pub append: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BusArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Bus number from 1 (inputs, then outputs, then aux).
    pub bus: usize,
    /// Up to 11 printable ASCII characters.
    pub name: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BusResetArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Bus number from 1.
    pub bus: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SaveArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Replace an existing file of the same name. Default false.
    pub overwrite: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DisplayArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    pub mode: DisplayMode,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Control {
    Button,
    Encoder,
    Pot,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Press,
    Release,
    Turn,
    Set,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RemoteArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// button (0–8), encoder (0–1) or pot (0–2).
    pub control: Control,
    pub index: u8,
    /// press/release a button, turn an encoder, set a pot.
    pub action: Action,
    /// Encoder steps (negative turns left), or the pot position 0–4095.
    pub amount: Option<i32>,
}

/// One MCP server instance (rmcp makes one per session); NT state lives in
/// the shared registry.
#[derive(Clone)]
pub struct NtMcp {
    registry: Arc<Registry>,
    /// Largest file the SD tools read or write.
    max_file: usize,
    /// The file read_sd_file last downloaded; shared by every session.
    files: Arc<crate::ops::FileCache>,
    tool_router: ToolRouter<NtMcp>,
}

fn reply(r: Result<Value, ToolError>) -> CallToolResult {
    match r {
        Ok(v) => CallToolResult::structured(v),
        Err(e) => CallToolResult::structured_error(e.to_json()),
    }
}

/// Note the NT's status on replies served from a model the NT may have
/// moved on from.
fn with_status(nt: &NtEntry, mut v: Value) -> Value {
    let status = nt.status();
    if status != NtStatus::Connected {
        v["status"] = json!(status);
    }
    // A long operation holds the NT: what the model says may be old.
    if let Some(since) = nt.session.busy_since()
        && let Ok(t) = since.duration_since(std::time::UNIX_EPOCH)
    {
        v["stale_since"] = json!(t.as_millis() as u64);
    }
    v
}

impl NtMcp {
    /// Run an edit on the named NT.
    async fn run_edit(
        &self,
        nt: Option<&str>,
        ctx: &RequestContext<RoleServer>,
        expect: Option<Expect>,
        edit: Edit,
    ) -> CallToolResult {
        let entry = match self.registry.find(nt) {
            Ok(e) => e,
            Err(e) => return reply(Err(e)),
        };
        let handle = match entry.ready() {
            Ok((h, _)) => h,
            Err(e) => return reply(Err(e)),
        };
        reply(
            handle
                .edit(EditRequest {
                    request: request_name(ctx),
                    expect,
                    edit,
                })
                .await,
        )
    }

    pub fn new(registry: Arc<Registry>) -> NtMcp {
        NtMcp {
            registry,
            max_file: crate::ops::DEFAULT_MAX_FILE,
            files: Arc::default(),
            tool_router: Self::tool_router(),
        }
    }

    pub fn with_max_file(mut self, max_file: usize) -> NtMcp {
        self.max_file = max_file;
        self
    }

    /// Share the cache of the last file read with other sessions.
    pub fn with_file_cache(mut self, files: Arc<crate::ops::FileCache>) -> NtMcp {
        self.files = files;
        self
    }

    /// Run an operation on a ready supported NT and reply with its result,
    /// current revision, and NT status.
    async fn operate<F, Fut>(&self, nt: Option<&str>, f: F) -> CallToolResult
    where
        F: FnOnce(Arc<NtEntry>, Arc<crate::model::NtModel>) -> Fut,
        Fut: std::future::Future<Output = Result<Value, ToolError>>,
    {
        let (entry, model) = match self.registry.find(nt).and_then(|e| {
            let m = e.model()?;
            Ok((e, m))
        }) {
            Ok(v) => v,
            Err(e) => return reply(Err(e)),
        };
        reply(f(entry.clone(), model).await.map(|mut v| {
            if let Some(m) = entry.model.as_ref().and_then(|h| h.current()) {
                v["revision"] = json!(m.revision);
            }
            with_status(&entry, v)
        }))
    }

    /// Run `f` on the named NT's model without polling the NT.
    fn read(
        &self,
        nt: Option<&str>,
        f: impl FnOnce(&crate::model::NtModel) -> Result<Value, ToolError>,
    ) -> CallToolResult {
        reply(self.registry.find(nt).and_then(|e| {
            let m = e.model()?;
            f(&m).map(|v| with_status(&e, v))
        }))
    }

    /// Ensure `want` is fresh on the named NT (within the tracker's freshness
    /// window), then run `f` on its model.
    async fn read_fresh(
        &self,
        nt: Option<&str>,
        want: crate::tracker::Fresh,
        f: impl FnOnce(&crate::model::NtModel) -> Result<Value, ToolError>,
    ) -> CallToolResult {
        let entry = match self.registry.find(nt) {
            Ok(e) => e,
            Err(e) => return reply(Err(e)),
        };
        let handle = match entry.ready() {
            Ok((h, _)) => h,
            Err(e) => return reply(Err(e)),
        };
        handle.ensure_fresh(want).await;
        reply(
            entry
                .model()
                .and_then(|m| f(&m).map(|v| with_status(&entry, v))),
        )
    }
}

#[tool_router]
impl NtMcp {
    #[tool(
        description = "Read the condensed official disting NT operator guide (overview, or deep-dive topics: signal-flow, mappings, presets, polysynths, sd-card, controls) or search it with `query`. Works without an NT connected."
    )]
    pub async fn show_guide(&self, Parameters(a): Parameters<GuideArgs>) -> CallToolResult {
        reply(crate::guide::show(a.topic.as_deref(), a.query.as_deref()))
    }

    #[tool(
        description = "List the disting NTs this Bridge knows, with name, serial, firmware, status (connected, absent, unresponsive, unsupported) and revision."
    )]
    pub async fn list_nts(&self) -> CallToolResult {
        let nts: Vec<Value> = self.registry.all().iter().map(|n| n.summary()).collect();
        CallToolResult::structured(json!({ "nts": nts }))
    }

    #[tool(
        description = "Show the current preset: name, the algorithm in each slot (GUID, name, specifications, parameter count), renamed buses and the performance page."
    )]
    pub async fn show_preset(&self, Parameters(a): Parameters<NtArgs>) -> CallToolResult {
        self.read_fresh(a.nt.as_deref(), crate::tracker::Fresh::Preset, |m| {
            Ok(view::preset(m))
        })
        .await
    }

    #[tool(
        description = "Show one slot and a page of its parameters with values and display text. Set detail for ranges, units, enum strings, I/O roles, mappings and pages."
    )]
    pub async fn show_slot(&self, Parameters(a): Parameters<ShowSlotArgs>) -> CallToolResult {
        let detail = a.detail.unwrap_or(false);
        let paging = Paging::new(a.offset, a.limit, if detail { 32 } else { 64 });
        let want = crate::tracker::Fresh::Slot {
            slot: a.slot,
            detail,
        };
        self.read_fresh(a.nt.as_deref(), want, |m| {
            view::slot_view(m, a.slot, a.expect.as_ref(), detail, paging)
        })
        .await
    }

    #[tool(
        description = "Show one parameter in full: value, display text, range, default, unit, enum strings, I/O role, mapping and page. Give `parameter` (number) or `name` (+ `occurrence`)."
    )]
    pub async fn show_parameter(
        &self,
        Parameters(a): Parameters<ShowParameterArgs>,
    ) -> CallToolResult {
        let param = a.param_ref();
        let want = crate::tracker::Fresh::Parameter {
            slot: a.slot,
            parameter: param.clone(),
        };
        self.read_fresh(a.nt.as_deref(), want, |m| {
            view::parameter_view(m, a.slot, a.expect.as_ref(), &param)
        })
        .await
    }

    #[tool(description = "Find parameters in the current preset whose name contains the query.")]
    pub async fn search_parameters(&self, Parameters(a): Parameters<SearchArgs>) -> CallToolResult {
        let paging = Paging::new(a.offset, a.limit, 50);
        let want = match a.slot {
            Some(slot) => crate::tracker::Fresh::Slot {
                slot,
                detail: false,
            },
            None => crate::tracker::Fresh::Values,
        };
        self.read_fresh(a.nt.as_deref(), want, |m| {
            view::search(m, &a.query, a.slot, paging)
        })
        .await
    }

    #[tool(
        description = "List the algorithms that can be added on this NT, including plug-ins on its SD card. Filter by name or GUID."
    )]
    pub async fn list_algorithms(
        &self,
        Parameters(a): Parameters<AlgorithmsArgs>,
    ) -> CallToolResult {
        let paging = Paging::new(a.offset, a.limit, 50);
        self.read(a.nt.as_deref(), |m| {
            Ok(view::algorithms(m, a.query.as_deref(), paging))
        })
    }

    #[tool(
        description = "List the NT's own settings (its Settings menu, not the preset's): each one's menu group, value as the NT shows it, and options or range. Filter by name or group. Changes to them appear in changes_since."
    )]
    pub async fn show_settings(&self, Parameters(a): Parameters<SettingsArgs>) -> CallToolResult {
        let paging = Paging::new(a.offset, a.limit, 100);
        self.read_fresh(a.nt.as_deref(), crate::tracker::Fresh::Settings, |m| {
            Ok(view::settings(m, a.query.as_deref(), paging))
        })
        .await
    }

    #[tool(
        description = "Take a screenshot of the NT's display (256×64, 16 grey levels) as a PNG image."
    )]
    pub async fn show_screen(&self, Parameters(a): Parameters<ScreenArgs>) -> CallToolResult {
        let scale = a.scale.unwrap_or(2);
        let entry = match self.registry.find(a.nt.as_deref()).and_then(|e| {
            e.model()?;
            Ok(e)
        }) {
            Ok(e) => e,
            Err(e) => return reply(Err(e)),
        };
        match crate::ops::screen(&entry.session, scale).await {
            Ok(png) => CallToolResult::success(vec![rmcp::model::ContentBlock::image(
                b64().encode(png),
                "image/png",
            )]),
            Err(e) => reply(Err(e)),
        }
    }

    #[tool(
        description = "Show the NT's CPU load now: each of its two cores and each slot, in percent."
    )]
    pub async fn show_cpu(&self, Parameters(a): Parameters<NtArgs>) -> CallToolResult {
        self.operate(a.nt.as_deref(), |e, _| async move {
            crate::ops::cpu(&e.session).await
        })
        .await
    }

    #[tool(
        description = "Would this algorithm, with these specifications, fit in the NT's memory now? Shows total, used, free and required memory for each pool (SRAM, DRAM, DTC, ITC)."
    )]
    pub async fn check_memory(&self, Parameters(a): Parameters<MemoryArgs>) -> CallToolResult {
        self.operate(a.nt.as_deref(), |e, m| async move {
            crate::ops::memory(&e.session, &m.library, &a.guid, &a.specifications).await
        })
        .await
    }

    #[tool(
        description = "List a directory on the NT's SD card: names, sizes, when each was last written (by the NT's clock), which are directories. Directories end in /."
    )]
    pub async fn list_sd(&self, Parameters(a): Parameters<ListSdArgs>) -> CallToolResult {
        let paging = Paging::new(a.offset, a.limit, 100);
        let path = a.path.unwrap_or_else(|| "/".into());
        self.operate(a.nt.as_deref(), |e, _| async move {
            let entries = crate::ops::list(&e.session, &path).await?;
            Ok(view::sd_list(&path, entries, paging))
        })
        .await
    }

    #[tool(
        description = "Read a file from the NT's SD card, as base64 or (as_text) as text, up to 32 KB a reply (`length`, at most 64 KB). A longer file gives `next_offset`: call again with it as `offset`. The NT sends only whole files, about 32 KB/s, and nothing else reaches it meanwhile; the Bridge keeps the last file read, so the next pieces come at once."
    )]
    pub async fn read_sd_file(&self, Parameters(a): Parameters<ReadSdArgs>) -> CallToolResult {
        let max = self.max_file;
        let files = self.files.clone();
        self.operate(a.nt.as_deref(), |e, _| async move {
            crate::ops::read_range(
                &e.session,
                &files,
                &e.identity,
                &a.path,
                max,
                crate::ops::Piece {
                    offset: a.offset.unwrap_or(0),
                    length: a.length,
                    as_text: a.as_text.unwrap_or(false),
                },
            )
            .await
        })
        .await
    }

    #[tool(
        description = "Write a file to the NT's SD card from `text` or `base64`. Refused if the file exists, unless `overwrite`. Confirmed by the size the NT then lists."
    )]
    pub async fn write_sd_file(&self, Parameters(a): Parameters<WriteSdArgs>) -> CallToolResult {
        let max = self.max_file;
        let bytes = match (a.text, a.base64) {
            (Some(t), None) => {
                if t.len() > max {
                    return reply(Err(ToolError::too_large("the file", t.len() as u64, max)));
                }
                t.into_bytes()
            }
            (None, Some(b)) => match decode_base64(&b, "the file", max) {
                Ok(b) => b,
                Err(e) => return reply(Err(e)),
            },
            _ => {
                return reply(Err(ToolError::new(
                    code::INVALID,
                    "give exactly one of `text` or `base64` (UTF-8 string vs binary bytes)",
                )));
            }
        };
        let overwrite = a.overwrite.unwrap_or(false);
        self.operate(a.nt.as_deref(), |e, _| async move {
            crate::ops::write(&e.session, &a.path, &bytes, overwrite, max).await
        })
        .await
    }

    #[tool(
        description = "Delete a file, or an empty directory, from the NT's SD card. Confirmed by it no longer being listed."
    )]
    pub async fn delete_sd_file(&self, Parameters(a): Parameters<SdPathArgs>) -> CallToolResult {
        self.operate(a.nt.as_deref(), |e, _| async move {
            crate::ops::delete(&e.session, &a.path).await
        })
        .await
    }

    #[tool(
        description = "Make a directory on the NT's SD card, one level at a time: its parent must exist. A directory already there is not an error (created: false). Confirmed by the listing."
    )]
    pub async fn make_sd_directory(&self, Parameters(a): Parameters<SdDirArgs>) -> CallToolResult {
        self.operate(a.nt.as_deref(), |e, _| async move {
            crate::ops::make_directory(&e.session, &a.path).await
        })
        .await
    }

    #[tool(
        description = "Rename or move a file or directory on the NT's SD card. `to` may be in another directory that exists. Refused if `to` exists, unless only the case of the name changes. Renaming a preset, sample or plug-in the NT is using is not prevented. Confirmed by the listings."
    )]
    pub async fn rename_sd(&self, Parameters(a): Parameters<RenameSdArgs>) -> CallToolResult {
        self.operate(a.nt.as_deref(), |e, _| async move {
            crate::ops::rename(&e.session, &a.from, &a.to).await
        })
        .await
    }

    #[tool(
        description = "Remount the NT's SD card, so the NT sees changes made to it elsewhere (as nt_helper's Remount SD Card does). The running preset carries on. Returns once the card answers again: with a preset running that can take over 30 s, and other SD requests wait meanwhile. Plug-ins are not rescanned: install_plugin does that."
    )]
    pub async fn remount_sd(&self, Parameters(a): Parameters<NtArgs>) -> CallToolResult {
        self.operate(a.nt.as_deref(), |e, _| async move {
            crate::ops::remount(&e.session).await
        })
        .await
    }

    #[tool(
        description = "Load a plug-in from the SD card into the NT's memory without adding it to the preset, so you can inspect its specifications or call check_memory first. Idempotent if already loaded. (add_algorithm also loads plug-ins automatically.)"
    )]
    pub async fn load_plugin(
        &self,
        Parameters(a): Parameters<LoadPluginArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let edit = Edit::LoadPlugin { guid: a.guid };
        self.run_edit(a.nt.as_deref(), &ctx, None, edit).await
    }

    #[tool(
        description = "Install a plug-in (.o) on the NT: write it to /programs/plug-ins, rescan, and read the algorithm library again. Replies with the plug-ins the file provides. Refused while a slot uses the plug-in being replaced."
    )]
    pub async fn install_plugin(
        &self,
        Parameters(a): Parameters<InstallPluginArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let bytes = match decode_base64(&a.base64, "the plug-in", self.max_file) {
            Ok(b) => b,
            Err(e) => return reply(Err(e)),
        };
        self.run_edit(
            a.nt.as_deref(),
            &ctx,
            None,
            Edit::InstallPlugin {
                filename: a.filename,
                bytes,
                overwrite: a.overwrite.unwrap_or(false),
            },
        )
        .await
    }

    #[tool(
        description = "Show the preset's signal routing: the buses each slot reads and writes (add or replace), the reads and writes on each bus in processing order, and warnings (a bus read before anything writes it; a replace that overwrites a write nothing read)."
    )]
    pub async fn show_routing(&self, Parameters(a): Parameters<NtArgs>) -> CallToolResult {
        self.read_fresh(a.nt.as_deref(), crate::tracker::Fresh::Routing, |m| {
            Ok(view::routing(m))
        })
        .await
    }

    #[tool(
        description = "What changed on the NT after `revision`, whoever changed it (an agent, nt_helper or the front panel). Checks the NT (at most once a second) before answering. If `truncated`, re-read with show_preset/show_slot."
    )]
    pub async fn changes_since(&self, Parameters(a): Parameters<ChangesArgs>) -> CallToolResult {
        let entry = match self.registry.find(a.nt.as_deref()) {
            Ok(e) => e,
            Err(e) => return reply(Err(e)),
        };
        let handle = match entry.ready() {
            Ok((h, _)) => h,
            Err(e) => return reply(Err(e)),
        };
        handle.ensure_fresh(crate::tracker::Fresh::Values).await;
        reply(Ok(with_status(
            &entry,
            view::changes(&handle.changes_since(a.revision)),
        )))
    }

    #[tool(
        description = "Re-read the whole NT now (slots, values, mappings, bus names, performance page, settings). Returns the revision afterwards."
    )]
    pub async fn refresh(&self, Parameters(a): Parameters<NtArgs>) -> CallToolResult {
        let entry = match self.registry.find(a.nt.as_deref()) {
            Ok(e) => e,
            Err(e) => return reply(Err(e)),
        };
        let handle = match entry.ready() {
            Ok((h, _)) => h,
            Err(e) => return reply(Err(e)),
        };
        reply(
            handle
                .refresh()
                .await
                .map(|revision| json!({ "revision": revision }))
                .map_err(|e| ToolError::from_read(&e)),
        )
    }

    #[tool(
        description = "Set a parameter, confirmed by reading it back. Give `value` (raw), `scaled` (as displayed, e.g. 120.0 BPM) or `text` (an enum string or a text parameter's text). Replies with what the NT holds, whether it clamped the value, and side effects on other parameters."
    )]
    pub async fn set_parameter(
        &self,
        Parameters(a): Parameters<SetParameterArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let value = match value_spec(a.value, a.scaled, a.text) {
            Ok(v) => v,
            Err(e) => return reply(Err(e)),
        };
        let edit = Edit::SetParameter {
            slot: a.slot,
            parameter: ParamRef {
                parameter: a.parameter,
                name: a.name,
                occurrence: a.occurrence,
            },
            value,
            expect_value: a.expect_value,
        };
        self.run_edit(a.nt.as_deref(), &ctx, a.expect, edit).await
    }

    #[tool(
        description = "Change a parameter's CV, MIDI or I2C mapping, or its performance page item (kind perf_page, with `item`). Each parameter holds one mapping of each kind (a second set_mapping for the same kind replaces/updates it; fields you omit keep their current values). Replies with the mapping as the NT reads it back."
    )]
    pub async fn set_mapping(
        &self,
        Parameters(a): Parameters<SetMappingArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let edit = Edit::SetMapping {
            slot: a.slot,
            parameter: ParamRef {
                parameter: a.parameter,
                name: a.name,
                occurrence: a.occurrence,
            },
            kind: a.kind,
            fields: MappingFields {
                source: a.source,
                input: a.input,
                unipolar: a.unipolar,
                gate: a.gate,
                volts: a.volts,
                delta: a.delta,
                channel: a.channel,
                cc: a.cc,
                midi_type: a.midi_type,
                enabled: a.enabled,
                symmetric: a.symmetric,
                relative: a.relative,
                min: a.min,
                max: a.max,
                view_change: a.view_change,
                ignore_when_bypassed: a.ignore_when_bypassed,
                item: a.item,
                upper_label: a.upper_label,
                lower_label: a.lower_label,
            },
        };
        self.run_edit(a.nt.as_deref(), &ctx, a.expect, edit).await
    }

    #[tool(description = "Give a slot its own display name (printable ASCII).")]
    pub async fn rename_slot(
        &self,
        Parameters(a): Parameters<RenameSlotArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let edit = Edit::RenameSlot {
            slot: a.slot,
            name: a.name,
        };
        self.run_edit(a.nt.as_deref(), &ctx, a.expect, edit).await
    }

    #[tool(
        description = "Set a slot's visual style in the algorithm list: indents, lines above/below, bracket. Omitted fields keep their current values."
    )]
    pub async fn set_visual_style(
        &self,
        Parameters(a): Parameters<VisualStyleArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let edit = Edit::SetVisualStyle {
            slot: a.slot,
            style: StylePatch {
                left_indent: a.left_indent,
                right_indent: a.right_indent,
                line_above: a.line_above,
                line_below: a.line_below,
                bracket: a.bracket,
            },
        };
        self.run_edit(a.nt.as_deref(), &ctx, a.expect, edit).await
    }

    #[tool(
        description = "Add an algorithm to the preset (loading its plug-in first if needed), with specifications (default: the algorithm's defaults), optionally at a position. Replies with the slot list as read back."
    )]
    pub async fn add_algorithm(
        &self,
        Parameters(a): Parameters<AddArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let edit = Edit::AddAlgorithm {
            guid: a.guid,
            specifications: a.specifications,
            position: a.position,
        };
        self.run_edit(a.nt.as_deref(), &ctx, None, edit).await
    }

    #[tool(description = "Remove the algorithm in a slot. Later slots move up one.")]
    pub async fn remove_algorithm(
        &self,
        Parameters(a): Parameters<SlotArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let edit = Edit::RemoveAlgorithm { slot: a.slot };
        self.run_edit(a.nt.as_deref(), &ctx, a.expect, edit).await
    }

    #[tool(description = "Move the algorithm in `slot` to position `to` (processing order).")]
    pub async fn move_algorithm(
        &self,
        Parameters(a): Parameters<MoveArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let edit = Edit::MoveAlgorithm {
            slot: a.slot,
            to: a.to,
        };
        self.run_edit(a.nt.as_deref(), &ctx, a.expect, edit).await
    }

    #[tool(
        description = "Change a slot's specifications (e.g. channel count) in place. Existing parameters keep their values and mappings, but the NT may renumber them (Mixer Stereo puts new sends ahead of its channels): read the slot again before addressing parameters by number."
    )]
    pub async fn respecify_algorithm(
        &self,
        Parameters(a): Parameters<RespecifyArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let edit = Edit::RespecifyAlgorithm {
            slot: a.slot,
            specifications: a.specifications,
        };
        self.run_edit(a.nt.as_deref(), &ctx, a.expect, edit).await
    }

    #[tool(
        description = "Rename the current preset (up to 20 printable ASCII characters). Does not save it."
    )]
    pub async fn rename_preset(
        &self,
        Parameters(a): Parameters<NameArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let edit = Edit::RenamePreset { name: a.name };
        self.run_edit(a.nt.as_deref(), &ctx, None, edit).await
    }

    #[tool(
        description = "Load a preset file from the SD card, replacing the current preset (unsaved changes are lost), or append its algorithms."
    )]
    pub async fn load_preset(
        &self,
        Parameters(a): Parameters<LoadArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let edit = Edit::LoadPreset {
            path: a.path,
            append: a.append.unwrap_or(false),
        };
        self.run_edit(a.nt.as_deref(), &ctx, None, edit).await
    }

    #[tool(
        description = "Start a new, empty preset (unsaved changes to the current one are lost)."
    )]
    pub async fn new_preset(
        &self,
        Parameters(a): Parameters<NtArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        self.run_edit(a.nt.as_deref(), &ctx, None, Edit::NewPreset)
            .await
    }

    #[tool(
        description = "Name a bus in this preset (up to 11 printable ASCII characters). Bus parameters show the new name."
    )]
    pub async fn rename_bus(
        &self,
        Parameters(a): Parameters<BusArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let edit = Edit::RenameBus {
            bus: a.bus,
            name: a.name,
        };
        self.run_edit(a.nt.as_deref(), &ctx, None, edit).await
    }

    #[tool(description = "Give a bus its default name back.")]
    pub async fn reset_bus_name(
        &self,
        Parameters(a): Parameters<BusResetArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let edit = Edit::RenameBus {
            bus: a.bus,
            name: String::new(),
        };
        self.run_edit(a.nt.as_deref(), &ctx, None, edit).await
    }

    #[tool(
        description = "Save the current preset under its current preset name (call rename_preset first to change it) to the SD card as <preset save folder>/<name>.json. Confirmed by the file appearing, or its date stamp or size changing. A file of that name is refused unless `overwrite: true`."
    )]
    pub async fn save_preset(
        &self,
        Parameters(a): Parameters<SaveArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let edit = Edit::SavePreset {
            overwrite: a.overwrite.unwrap_or(false),
        };
        self.run_edit(a.nt.as_deref(), &ctx, None, edit).await
    }

    #[tool(
        description = "Change one of the NT's own settings (see show_settings), confirmed by reading it back. Give the setting's `id` or `name`, and `value` (a number) or `text` (an option, a name, or hex for a 64-bit set). Unsaved changes last until the NT is switched off; `save: true` saves every setting as it then stands, which cannot be confirmed. Changing \"SysEx Device ID\" makes the Bridge address the NT by the new ID."
    )]
    pub async fn set_setting(
        &self,
        Parameters(a): Parameters<SetSettingArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let value = match (a.value, a.text) {
            (Some(v), None) => SettingInput::Number(v),
            (None, Some(t)) => SettingInput::Text(t),
            _ => {
                return reply(Err(ToolError::new(
                    code::INVALID,
                    "give exactly one of `value` (number) or `text` (option label, name, or hex bitmask)",
                )));
            }
        };
        let edit = Edit::SetSetting {
            setting: SettingRef {
                id: a.id,
                name: a.name,
            },
            value,
            save: a.save.unwrap_or(false),
        };
        self.run_edit(a.nt.as_deref(), &ctx, None, edit).await
    }

    #[tool(
        description = "Switch the NT's display: parameters, algorithm_ui, overview or overview_vus. Cannot be confirmed."
    )]
    pub async fn set_display_mode(
        &self,
        Parameters(a): Parameters<DisplayArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let edit = Edit::SetDisplayMode { mode: a.mode };
        self.run_edit(a.nt.as_deref(), &ctx, None, edit).await
    }

    #[tool(
        description = "Show a parameter on the NT's display: in its parameters view the NT moves to it (in the overview, to its slot). Give the slot and a parameter number or name. The NT does not answer; show_screen shows the result."
    )]
    pub async fn focus_parameter(
        &self,
        Parameters(a): Parameters<FocusArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let edit = Edit::FocusParameter {
            slot: a.slot,
            parameter: ParamRef {
                parameter: a.parameter,
                name: a.name,
                occurrence: a.occurrence,
            },
        };
        self.run_edit(a.nt.as_deref(), &ctx, a.expect, edit).await
    }

    #[tool(
        description = "Wake the NT's display from its screensaver. The NT does not answer; show_screen shows whether it is awake."
    )]
    pub async fn wake(
        &self,
        Parameters(a): Parameters<NtArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        self.run_edit(a.nt.as_deref(), &ctx, None, Edit::Wake).await
    }

    #[tool(
        description = "Send the text of a Scala scale (`scl`) and/or keyboard mapping (`kbm`) file to the NT, as Expert Sleepers' Scala tool does. The NT uses it where its microtuning is set to \"From SysEx\". It does not answer, and the tuning cannot be read back. Printable ASCII, up to 64 KiB each."
    )]
    pub async fn send_tuning(
        &self,
        Parameters(a): Parameters<TuningArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        if a.scl.is_none() && a.kbm.is_none() {
            return reply(Err(ToolError::new(
                code::INVALID,
                "give `scl`, `kbm`, or both",
            )));
        }
        let edit = Edit::SendTuning {
            scl: a.scl,
            kbm: a.kbm,
        };
        self.run_edit(a.nt.as_deref(), &ctx, None, edit).await
    }

    #[tool(
        description = "Put every one of the NT's settings back as last saved, undoing unsaved set_setting changes (a SysEx ID included: the Bridge then finds the NT at its saved ID). The NT does not answer and the saved values cannot be read, so it is not confirmed; `changes` lists what it altered."
    )]
    pub async fn revert_settings(
        &self,
        Parameters(a): Parameters<NtArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        self.run_edit(a.nt.as_deref(), &ctx, None, Edit::RevertSettings)
            .await
    }

    #[tool(
        description = "Operate the NT's front panel remotely: press/release a button (0–8), turn an encoder (0–1) by `amount` steps, or set a pot (0–2) to `amount` 0–4095. Cannot be confirmed; poll changes_since for effects."
    )]
    pub async fn remote_control(
        &self,
        Parameters(a): Parameters<RemoteArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let action = match remote_action(&a) {
            Ok(r) => r,
            Err(e) => return reply(Err(e)),
        };
        self.run_edit(a.nt.as_deref(), &ctx, None, Edit::RemoteControl { action })
            .await
    }
}

pub(crate) fn value_spec(
    value: Option<i32>,
    scaled: Option<f64>,
    text: Option<String>,
) -> Result<ValueSpec, ToolError> {
    match (value, scaled, text) {
        (Some(v), None, None) => Ok(ValueSpec::Raw(v)),
        (None, Some(x), None) => Ok(ValueSpec::Scaled(x)),
        (None, None, Some(t)) => Ok(ValueSpec::Text(t)),
        _ => Err(ToolError::new(
            code::INVALID,
            "give exactly one of `value` (raw integer), `scaled` (display number), or `text` (enum option or string)",
        )),
    }
}

pub(crate) fn remote_action(a: &RemoteArgs) -> Result<Remote, ToolError> {
    let bad = |m: &str| Err(ToolError::new(code::INVALID, m));
    match (a.control, a.action) {
        (Control::Button, Action::Press) => Ok(Remote::Press(a.index)),
        (Control::Button, Action::Release) => Ok(Remote::Release(a.index)),
        (Control::Encoder, Action::Turn) => match a.amount {
            Some(delta) => Ok(Remote::Turn {
                encoder: a.index,
                delta,
            }),
            None => bad("turning an encoder needs `amount` (-6400..=6400, non-zero)"),
        },
        (Control::Pot, Action::Set | Action::Turn) => {
            match a.amount.and_then(|v| u16::try_from(v).ok()) {
                Some(value) => Ok(Remote::Pot {
                    pot: a.index,
                    value,
                }),
                None => bad("setting a pot needs `amount` (0–4095)"),
            }
        }
        _ => bad(
            "invalid control/action combination: buttons use `press`/`release` (index 0–8), encoders use `turn` (index 0–1, with `amount`), pots use `set` (index 0–2, with `amount` 0–4095)",
        ),
    }
}

#[tool_handler(router = self.tool_router)]
impl rmcp::ServerHandler for NtMcp {
    fn get_info(&self) -> rmcp::model::ServerConfig {
        rmcp::model::ServerConfig::new(
            rmcp::model::ServerCapabilities::builder()
                .enable_tools()
                .build(),
        )
        .with_server_info(rmcp::model::Implementation::new(
            "nt-bridge",
            env!("CARGO_PKG_VERSION"),
        ))
        .with_instructions(INSTRUCTIONS.to_string())
    }
}

#[cfg(test)]
pub(crate) mod tests;
