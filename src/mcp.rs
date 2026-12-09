//! The Bridge's MCP tools (spec §8). Milestone 3: the read tools, served
//! from the NT model, plus `refresh`.

use crate::edit::{
    DisplayMode, Edit, EditRequest, MappingFields, MappingKind, Remote, StylePatch, ValueSpec,
};
use crate::registry::{NtEntry, NtStatus, Registry};
use crate::view::{self, Expect, Paging, ParamRef, ToolError, code};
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

const INSTRUCTIONS: &str = "Tools for disting NT modules attached to this Bridge. \
Every tool takes an optional `nt` (an NT name from list_nts; omit it when only one NT is connected). \
Slots are addressed by position from 0; parameters by number, or by `name` plus `occurrence` (from 1). \
Parameter numbers depend on the algorithm and its specifications, so read them with show_slot rather than assuming them. \
Every reply carries the NT's `revision`; poll changes_since with it to learn what changed, whoever changed it. \
Edits are confirmed: the Bridge writes, reads back, and replies with what the NT now holds (or not_confirmed). \
Pass `expect: {guid, specifications}` with slot edits so a slot that changed under you is refused (stale_expectation). \
rename_preset and edits do not save the preset; save_preset does. \
Edits that change which buses slots read or write say so in `routing_changed`; show_routing shows the whole routing. \
Errors are {code, message, current?}.";

/// Names each edit in change events: a Bridge-wide sequence number and the
/// MCP request ID (which repeats across sessions).
static EDITS: AtomicU64 = AtomicU64::new(0);

fn request_name(ctx: Option<&RequestContext<RoleServer>>) -> String {
    let n = EDITS.fetch_add(1, Ordering::Relaxed) + 1;
    match ctx {
        Some(c) => format!(
            "{n}:{}",
            serde_json::to_string(&c.id)
                .unwrap_or_default()
                .trim_matches('"')
        ),
        None => n.to_string(),
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct NtArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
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
    /// Parameters to list. Default 64 (32 with detail).
    pub limit: Option<usize>,
    /// Refuse if the slot no longer holds this algorithm.
    pub expect: Option<Expect>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ShowParameterArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Slot position, from 0.
    pub slot: usize,
    #[serde(flatten)]
    pub parameter: ParamRef,
    /// Refuse if the slot no longer holds this algorithm.
    pub expect: Option<Expect>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Text the parameter name contains (case-insensitive).
    pub query: String,
    /// Only this slot.
    pub slot: Option<usize>,
    pub offset: Option<usize>,
    /// Default 50.
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AlgorithmsArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Text the algorithm's name or GUID contains (case-insensitive).
    pub query: Option<String>,
    pub offset: Option<usize>,
    /// Default 50.
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ChangesArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// The revision you last saw; 0 for the whole history.
    pub revision: u64,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SetParameterArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Slot position, from 0.
    pub slot: usize,
    #[serde(flatten)]
    pub parameter: ParamRef,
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
pub struct SetMappingArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Slot position, from 0.
    pub slot: usize,
    #[serde(flatten)]
    pub parameter: ParamRef,
    /// Which mapping: cv, midi, i2c or perf_page.
    pub kind: MappingKind,
    #[serde(flatten)]
    pub fields: MappingFields,
    /// Refuse if the slot no longer holds this algorithm.
    pub expect: Option<Expect>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SlotArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Slot position, from 0.
    pub slot: usize,
    /// Refuse if the slot no longer holds this algorithm.
    pub expect: Option<Expect>,
}

#[derive(Debug, Deserialize, JsonSchema)]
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
pub struct MoveArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    pub slot: usize,
    /// The position it should end up at.
    pub to: usize,
    pub expect: Option<Expect>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RespecifyArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    pub slot: usize,
    /// All specification values, in order.
    pub specifications: Vec<i32>,
    pub expect: Option<Expect>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct NameArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    pub name: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LoadArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// The preset file on the SD card, e.g. "/presets/Huron.json".
    pub path: String,
    /// Add its algorithms to the current preset instead of replacing it.
    pub append: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BusArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Bus number from 1 (inputs, then outputs, then aux).
    pub bus: usize,
    /// Up to 11 printable ASCII characters.
    pub name: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BusResetArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Bus number from 1.
    pub bus: usize,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SaveArgs {
    /// NT name from list_nts. Optional when only one NT is connected.
    pub nt: Option<String>,
    /// Replace an existing file of the same name. Default false.
    pub overwrite: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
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
    v
}

impl NtMcp {
    /// Run an edit on the named NT.
    pub async fn edit(
        &self,
        nt: Option<&str>,
        request: String,
        expect: Option<Expect>,
        edit: Edit,
    ) -> CallToolResult {
        let entry = match self.registry.find(nt) {
            Ok(e) => e,
            Err(e) => return reply(Err(e)),
        };
        if let Err(e) = entry.model() {
            return reply(Err(e));
        }
        let handle = entry.model.as_ref().expect("model() checked it");
        reply(
            handle
                .edit(EditRequest {
                    request,
                    expect,
                    edit,
                })
                .await,
        )
    }

    pub fn new(registry: Arc<Registry>) -> NtMcp {
        NtMcp {
            registry,
            tool_router: Self::tool_router(),
        }
    }

    /// Run `f` on the named NT's model.
    fn read(
        &self,
        nt: Option<&str>,
        f: impl FnOnce(&crate::model::NtModel) -> Result<Value, ToolError>,
    ) -> CallToolResult {
        reply(self.registry.find(nt).and_then(|e| {
            let m = e.model()?;
            f(&m).map(|v| with_status(e, v))
        }))
    }
}

#[tool_router]
impl NtMcp {
    #[tool(
        description = "List the disting NTs this Bridge knows, with name, serial, firmware, status (connected, absent, unresponsive, unsupported) and revision."
    )]
    pub async fn list_nts(&self) -> CallToolResult {
        let nts: Vec<Value> = self.registry.all().iter().map(NtEntry::summary).collect();
        CallToolResult::structured(json!({ "nts": nts }))
    }

    #[tool(
        description = "Show the current preset: name, the algorithm in each slot (GUID, name, specifications, parameter count), renamed buses and the performance page."
    )]
    pub async fn show_preset(&self, Parameters(a): Parameters<NtArgs>) -> CallToolResult {
        self.read(a.nt.as_deref(), |m| Ok(view::preset(m)))
    }

    #[tool(
        description = "Show one slot and a page of its parameters with values and display text. Set detail for ranges, units, enum strings, I/O roles, mappings and pages."
    )]
    pub async fn show_slot(&self, Parameters(a): Parameters<ShowSlotArgs>) -> CallToolResult {
        let detail = a.detail.unwrap_or(false);
        let paging = Paging::new(a.offset, a.limit, if detail { 32 } else { 64 });
        self.read(a.nt.as_deref(), |m| {
            let s = view::slot(m, a.slot, a.expect.as_ref())?;
            Ok(view::slot_view(m, a.slot, s, detail, paging))
        })
    }

    #[tool(
        description = "Show one parameter in full: value, display text, range, default, unit, enum strings, I/O role, mapping and page. Give `parameter` (number) or `name` (+ `occurrence`)."
    )]
    pub async fn show_parameter(
        &self,
        Parameters(a): Parameters<ShowParameterArgs>,
    ) -> CallToolResult {
        self.read(a.nt.as_deref(), |m| {
            let s = view::slot(m, a.slot, a.expect.as_ref())?;
            let n = view::parameter(s, &a.parameter)?;
            Ok(view::parameter_view(m, a.slot, s, n))
        })
    }

    #[tool(description = "Find parameters in the current preset whose name contains the query.")]
    pub async fn search_parameters(&self, Parameters(a): Parameters<SearchArgs>) -> CallToolResult {
        let paging = Paging::new(a.offset, a.limit, 50);
        self.read(a.nt.as_deref(), |m| {
            view::search(m, &a.query, a.slot, paging)
        })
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
        description = "Show the preset's signal routing: the buses each slot reads and writes (add or replace), the reads and writes on each bus in processing order, and warnings (a bus read before anything writes it; a replace that overwrites a write nothing read)."
    )]
    pub async fn show_routing(&self, Parameters(a): Parameters<NtArgs>) -> CallToolResult {
        self.read(a.nt.as_deref(), |m| Ok(view::routing(m)))
    }

    #[tool(
        description = "What changed on the NT after `revision`, whoever changed it (an agent, nt_helper or the front panel). If `truncated`, re-read with show_preset/show_slot."
    )]
    pub async fn changes_since(&self, Parameters(a): Parameters<ChangesArgs>) -> CallToolResult {
        reply(self.registry.find(a.nt.as_deref()).and_then(|e| {
            e.model()?;
            let handle = e.model.as_ref().expect("model() checked it");
            Ok(with_status(
                e,
                view::changes(&handle.changes_since(a.revision)),
            ))
        }))
    }

    #[tool(
        description = "Re-read the NT now (values, mappings, bus names, performance page) instead of waiting for the next sweep. Returns the revision afterwards."
    )]
    pub async fn refresh(&self, Parameters(a): Parameters<NtArgs>) -> CallToolResult {
        let entry = match self.registry.find(a.nt.as_deref()) {
            Ok(e) => e,
            Err(e) => return reply(Err(e)),
        };
        if let Err(e) = entry.model() {
            return reply(Err(e));
        }
        let handle = entry.model.as_ref().expect("model() checked it");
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
            parameter: a.parameter,
            value,
            expect_value: a.expect_value,
        };
        self.edit(a.nt.as_deref(), request_name(Some(&ctx)), a.expect, edit)
            .await
    }

    #[tool(
        description = "Change a parameter's CV, MIDI or I2C mapping, or its performance page item (kind perf_page, with `item`). Fields you omit keep their current values. Replies with the mapping as the NT reads it back."
    )]
    pub async fn set_mapping(
        &self,
        Parameters(a): Parameters<SetMappingArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let edit = Edit::SetMapping {
            slot: a.slot,
            parameter: a.parameter,
            kind: a.kind,
            fields: a.fields,
        };
        self.edit(a.nt.as_deref(), request_name(Some(&ctx)), a.expect, edit)
            .await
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
        self.edit(a.nt.as_deref(), request_name(Some(&ctx)), a.expect, edit)
            .await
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
        self.edit(a.nt.as_deref(), request_name(Some(&ctx)), a.expect, edit)
            .await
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
        self.edit(a.nt.as_deref(), request_name(Some(&ctx)), None, edit)
            .await
    }

    #[tool(description = "Remove the algorithm in a slot. Later slots move up one.")]
    pub async fn remove_algorithm(
        &self,
        Parameters(a): Parameters<SlotArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let edit = Edit::RemoveAlgorithm { slot: a.slot };
        self.edit(a.nt.as_deref(), request_name(Some(&ctx)), a.expect, edit)
            .await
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
        self.edit(a.nt.as_deref(), request_name(Some(&ctx)), a.expect, edit)
            .await
    }

    #[tool(
        description = "Change a slot's specifications (e.g. channel count) in place. Existing parameters keep their numbers, values and mappings; new ones are appended."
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
        self.edit(a.nt.as_deref(), request_name(Some(&ctx)), a.expect, edit)
            .await
    }

    #[tool(description = "Rename the current preset. Does not save it.")]
    pub async fn rename_preset(
        &self,
        Parameters(a): Parameters<NameArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let edit = Edit::RenamePreset { name: a.name };
        self.edit(a.nt.as_deref(), request_name(Some(&ctx)), None, edit)
            .await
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
        self.edit(a.nt.as_deref(), request_name(Some(&ctx)), None, edit)
            .await
    }

    #[tool(
        description = "Start a new, empty preset (unsaved changes to the current one are lost)."
    )]
    pub async fn new_preset(
        &self,
        Parameters(a): Parameters<NtArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        self.edit(
            a.nt.as_deref(),
            request_name(Some(&ctx)),
            None,
            Edit::NewPreset,
        )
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
        self.edit(a.nt.as_deref(), request_name(Some(&ctx)), None, edit)
            .await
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
        self.edit(a.nt.as_deref(), request_name(Some(&ctx)), None, edit)
            .await
    }

    #[tool(
        description = "Save the current preset to the SD card under its name. Cannot be confirmed (the NT does not answer). Without overwrite, an existing file of that name is kept."
    )]
    pub async fn save_preset(
        &self,
        Parameters(a): Parameters<SaveArgs>,
        ctx: RequestContext<RoleServer>,
    ) -> CallToolResult {
        let edit = Edit::SavePreset {
            overwrite: a.overwrite.unwrap_or(false),
        };
        self.edit(a.nt.as_deref(), request_name(Some(&ctx)), None, edit)
            .await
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
        self.edit(a.nt.as_deref(), request_name(Some(&ctx)), None, edit)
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
        self.edit(
            a.nt.as_deref(),
            request_name(Some(&ctx)),
            None,
            Edit::RemoteControl { action },
        )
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
            "give exactly one of value, scaled or text",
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
            None => bad("turning an encoder needs `amount` steps"),
        },
        (Control::Pot, Action::Set | Action::Turn) => {
            match a.amount.and_then(|v| u16::try_from(v).ok()) {
                Some(value) => Ok(Remote::Pot {
                    pot: a.index,
                    value,
                }),
                None => bad("setting a pot needs `amount` 0–4095"),
            }
        }
        _ => bad("buttons press/release, encoders turn, pots set"),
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
