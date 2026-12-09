//! The Bridge's MCP tools (spec §8). Milestone 3: the read tools, served
//! from the NT model, plus `refresh`.

use crate::registry::{NtEntry, NtStatus, Registry};
use crate::view::{self, Expect, Paging, ParamRef, ToolError, code};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::{tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

const INSTRUCTIONS: &str = "Tools for disting NT modules attached to this Bridge. \
Every tool takes an optional `nt` (an NT name from list_nts; omit it when only one NT is connected). \
Slots are addressed by position from 0; parameters by number, or by `name` plus `occurrence` (from 1). \
Parameter numbers depend on the algorithm and its specifications, so read them with show_slot rather than assuming them. \
Every reply carries the NT's `revision`; poll changes_since with it to learn what changed, whoever changed it. \
Errors are {code, message, current?}.";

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
            Ok(view::search(m, &a.query, a.slot, paging))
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
        reply(match handle.refresh().await {
            Ok(revision) => Ok(json!({ "revision": revision })),
            Err(e) => Err(match entry.status() {
                NtStatus::Absent => ToolError::new(code::NT_ABSENT, e.to_string()),
                _ => ToolError::new(code::NT_UNRESPONSIVE, e.to_string()),
            }),
        })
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
