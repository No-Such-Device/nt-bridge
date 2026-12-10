//! OpenAPI 3.1.0 specification emitted directly from the Bridge's typed
//! response models, route constants, and runtime limits.
//!
//! Exposed both over HTTP (`GET /openapi.yaml`, `GET /openapi.json`) and via
//! the CLI (`nt-bridge openapi`) so no separate hand-maintained spec is needed.

use crate::registry::{NtDetail, NtListItem, NtStatus};
use crate::server::{
    ApiError, DEFAULT_LISTEN, ROUTE_MCP, ROUTE_NT, ROUTE_NT_MIDI, ROUTE_NTS, ROUTE_OPENAPI_JSON,
    ROUTE_OPENAPI_YAML,
};
use crate::tunnel;
use schemars::generate::{Contract, SchemaSettings};
use serde_json::{Map, Value, json};

/// Generate the OpenAPI 3.1.0 specification as a JSON [`Value`].
pub fn document() -> Value {
    let mut generator = SchemaSettings::draft2020_12()
        .with(|s| {
            s.definitions_path = "/components/schemas".into();
            s.meta_schema = None;
            s.contract = Contract::Serialize;
        })
        .into_generator();

    // Register every REST schema (and transitive types such as NtStatus).
    let _ = generator.subschema_for::<NtListItem>();
    let _ = generator.subschema_for::<NtDetail>();
    let _ = generator.subschema_for::<NtStatus>();
    let _ = generator.subschema_for::<ApiError>();
    let schemas: Map<String, Value> = generator.take_definitions(true);

    let tunnel_description = format!(
        "WebSocket SysEx/MIDI tunnel for a disting NT module.\n\
         \n\
         Each binary frame carries exactly one complete MIDI message (a full SysEx `F0..F7` or one short MIDI message). \
         Text frames close the socket with code {}.\n\
         \n\
         - **Device-ID rewriting:** Frames starting `F0 00 21 27 6D` have their SysEx ID rewritten to the module's ID on send, \
         and replies are rewritten back to the requesting client's ID.\n\
         - **Limits:** Up to {} concurrent tunnel clients; max incoming client frame {} bytes; \
         in-flight flow control pauses reads at {} requests or {} bytes; \
         outbound queue closes slow clients with code {} at {} messages or {} bytes (one oversized SD download may wait alongside normal traffic).\n\
         - **Close codes:** `{}` (server shutting down), `{}` (non-binary frame), `{}` (NT went absent or rebooted), `{}` (client too slow).",
        tunnel::close::UNSUPPORTED_DATA,
        tunnel::MAX_CLIENTS,
        tunnel::MAX_CLIENT_MESSAGE,
        tunnel::IN_FLIGHT,
        tunnel::IN_FLIGHT_BYTES,
        tunnel::close::TOO_SLOW,
        tunnel::QUEUE_MESSAGES,
        tunnel::QUEUE_BYTES,
        tunnel::close::GOING_AWAY,
        tunnel::close::UNSUPPORTED_DATA,
        tunnel::close::NT_ABSENT,
        tunnel::close::TOO_SLOW,
    );

    let name_param = json!({
        "name": "name",
        "in": "path",
        "required": true,
        "description": "NT name assigned by the Bridge (e.g. `nt-0077`) or hardware identity (USB serial or 8-hex-digit device ID).",
        "schema": { "type": "string" }
    });

    let no_store_header = json!({
        "Cache-Control": {
            "description": "Prevents intermediaries from caching live hardware status.",
            "schema": { "type": "string", "enum": ["no-store"] }
        }
    });

    let mut paths = Map::new();
    paths.insert(
        ROUTE_NTS.into(),
        json!({
            "get": {
                "operationId": "listNts",
                "summary": "List all disting NT modules served by this Bridge",
                "description": "Returns every NT discovered since startup (including absent or unsupported units). Modules retain their names across unplug/replug.",
                "tags": ["NTs"],
                "responses": {
                    "200": {
                        "description": "Array of NTs served by the Bridge.",
                        "headers": no_store_header,
                        "content": {
                            "application/json": {
                                "schema": {
                                    "type": "array",
                                    "items": { "$ref": "#/components/schemas/NtListItem" }
                                }
                            }
                        }
                    },
                    "401": { "$ref": "#/components/responses/Unauthorized" },
                    "403": { "$ref": "#/components/responses/Forbidden" }
                }
            }
        }),
    );
    paths.insert(
        ROUTE_NT.into(),
        json!({
            "get": {
                "operationId": "getNt",
                "summary": "Get detailed status for one disting NT",
                "description": "Returns full connection metadata, SysEx ID, active preset name, and current model revision for one NT addressed by name or hardware identity.",
                "tags": ["NTs"],
                "parameters": [name_param.clone()],
                "responses": {
                    "200": {
                        "description": "Detailed NT status.",
                        "headers": no_store_header,
                        "content": {
                            "application/json": {
                                "schema": { "$ref": "#/components/schemas/NtDetail" }
                            }
                        }
                    },
                    "401": { "$ref": "#/components/responses/Unauthorized" },
                    "403": { "$ref": "#/components/responses/Forbidden" },
                    "404": { "$ref": "#/components/responses/NotFound" }
                }
            }
        }),
    );
    paths.insert(
        ROUTE_NT_MIDI.into(),
        json!({
            "get": {
                "operationId": "midiTunnel",
                "summary": "Open a WebSocket MIDI/SysEx tunnel to one disting NT",
                "description": tunnel_description,
                "tags": ["Tunnel"],
                "parameters": [
                    name_param,
                    {
                        "name": "Upgrade",
                        "in": "header",
                        "required": true,
                        "schema": { "type": "string", "const": "websocket" }
                    },
                    {
                        "name": "Connection",
                        "in": "header",
                        "required": true,
                        "schema": { "type": "string", "example": "Upgrade" }
                    },
                    {
                        "name": "Sec-WebSocket-Key",
                        "in": "header",
                        "required": true,
                        "schema": { "type": "string" }
                    },
                    {
                        "name": "Sec-WebSocket-Version",
                        "in": "header",
                        "required": true,
                        "schema": { "type": "string", "const": "13" }
                    }
                ],
                "responses": {
                    "101": {
                        "description": "Switching Protocols to WebSocket binary MIDI/SysEx stream."
                    },
                    "401": { "$ref": "#/components/responses/Unauthorized" },
                    "403": { "$ref": "#/components/responses/Forbidden" },
                    "404": { "$ref": "#/components/responses/NotFound" },
                    "426": {
                        "description": "Request did not include valid WebSocket upgrade headers.",
                        "headers": {
                            "Upgrade": {
                                "schema": { "type": "string", "const": "websocket" }
                            }
                        },
                        "content": {
                            "application/json": {
                                "schema": { "$ref": "#/components/schemas/ApiError" }
                            }
                        }
                    },
                    "503": {
                        "description": "Too many concurrent tunnel clients connected.",
                        "content": {
                            "application/json": {
                                "schema": { "$ref": "#/components/schemas/ApiError" }
                            }
                        }
                    }
                }
            }
        }),
    );
    paths.insert(
        ROUTE_MCP.into(),
        json!({
            "post": {
                "operationId": "mcpRequest",
                "summary": "Send an MCP JSON-RPC 2.0 request or notification",
                "description": "Model Context Protocol (Streamable HTTP transport). Call `initialize` first to obtain an `Mcp-Session-Id`, then invoke `tools/list` and `tools/call` for all disting NT read, edit, routing, and SD-card tools.",
                "tags": ["MCP"],
                "parameters": [
                    {
                        "name": "Mcp-Session-Id",
                        "in": "header",
                        "required": false,
                        "description": "Session identifier returned by the initial `initialize` response.",
                        "schema": { "type": "string" }
                    },
                    {
                        "name": "Mcp-Protocol-Version",
                        "in": "header",
                        "required": false,
                        "description": "Negotiated MCP protocol version (e.g. `2025-11-25`).",
                        "schema": { "type": "string" }
                    }
                ],
                "requestBody": {
                    "required": true,
                    "content": {
                        "application/json": {
                            "schema": { "type": "object" }
                        }
                    }
                },
                "responses": {
                    "200": {
                        "description": "JSON-RPC response or Server-Sent Events stream.",
                        "content": {
                            "application/json": { "schema": { "type": "object" } },
                            "text/event-stream": { "schema": { "type": "string" } }
                        }
                    },
                    "202": {
                        "description": "Notification or response accepted with no body."
                    },
                    "400": { "description": "Malformed JSON-RPC or invalid MCP session request." },
                    "401": { "$ref": "#/components/responses/Unauthorized" },
                    "403": { "$ref": "#/components/responses/Forbidden" },
                    "413": { "description": "Request body exceeds configured max file upload size." }
                }
            },
            "get": {
                "operationId": "mcpStream",
                "summary": "Open an MCP server-to-client SSE stream",
                "description": "Streamable HTTP GET endpoint for server-initiated MCP notifications.",
                "tags": ["MCP"],
                "parameters": [
                    {
                        "name": "Mcp-Session-Id",
                        "in": "header",
                        "required": true,
                        "schema": { "type": "string" }
                    }
                ],
                "responses": {
                    "200": {
                        "description": "Server-Sent Events stream.",
                        "content": {
                            "text/event-stream": { "schema": { "type": "string" } }
                        }
                    },
                    "401": { "$ref": "#/components/responses/Unauthorized" },
                    "403": { "$ref": "#/components/responses/Forbidden" }
                }
            },
            "delete": {
                "operationId": "mcpCloseSession",
                "summary": "Close an MCP Streamable HTTP session",
                "tags": ["MCP"],
                "parameters": [
                    {
                        "name": "Mcp-Session-Id",
                        "in": "header",
                        "required": true,
                        "schema": { "type": "string" }
                    }
                ],
                "responses": {
                    "200": { "description": "Session closed." },
                    "202": { "description": "Session closure accepted." },
                    "401": { "$ref": "#/components/responses/Unauthorized" },
                    "403": { "$ref": "#/components/responses/Forbidden" }
                }
            }
        }),
    );
    paths.insert(
        ROUTE_OPENAPI_YAML.into(),
        json!({
            "get": {
                "operationId": "openapiYaml",
                "summary": "Get this OpenAPI 3.1.0 document as YAML",
                "description": "Emitted directly from the Bridge's Rust types and routes (identical to `nt-bridge openapi`).",
                "tags": ["Spec"],
                "responses": {
                    "200": {
                        "description": "OpenAPI 3.1.0 specification in YAML.",
                        "content": {
                            "application/yaml": {
                                "schema": { "type": "string" }
                            }
                        }
                    },
                    "401": { "$ref": "#/components/responses/Unauthorized" },
                    "403": { "$ref": "#/components/responses/Forbidden" }
                }
            }
        }),
    );
    paths.insert(
        ROUTE_OPENAPI_JSON.into(),
        json!({
            "get": {
                "operationId": "openapiJson",
                "summary": "Get this OpenAPI 3.1.0 document as JSON",
                "description": "Emitted directly from the Bridge's Rust types and routes (identical to `nt-bridge openapi --json`).",
                "tags": ["Spec"],
                "responses": {
                    "200": {
                        "description": "OpenAPI 3.1.0 specification in JSON.",
                        "content": {
                            "application/json": {
                                "schema": { "type": "object" }
                            }
                        }
                    },
                    "401": { "$ref": "#/components/responses/Unauthorized" },
                    "403": { "$ref": "#/components/responses/Forbidden" }
                }
            }
        }),
    );

    json!({
        "openapi": "3.1.0",
        "info": {
            "title": "NT Bridge API",
            "version": env!("CARGO_PKG_VERSION"),
            "description": "HTTP, WebSocket SysEx tunnel, and MCP (Streamable HTTP) interface for Expert Sleepers disting NT modules.\n\nOn loopback without a configured token, every route enforces loopback-only `Host` headers and rejects browser `Origin` headers. When a bearer token is configured (required on non-loopback addresses), every route requires `Authorization: Bearer <token>`."
        },
        "servers": [
            {
                "url": format!("http://{DEFAULT_LISTEN}"),
                "description": "Default local loopback NT Bridge"
            }
        ],
        "security": [
            {},
            { "bearerAuth": [] }
        ],
        "paths": Value::Object(paths),
        "components": {
            "securitySchemes": {
                "bearerAuth": {
                    "type": "http",
                    "scheme": "bearer",
                    "description": "Bearer token configured via `--token-file`, `NT_BRIDGE_TOKEN`, or `config.toml`."
                }
            },
            "responses": {
                "Unauthorized": {
                    "description": "Missing or invalid bearer token.",
                    "headers": {
                        "WWW-Authenticate": {
                            "schema": { "type": "string", "const": "Bearer" }
                        }
                    },
                    "content": {
                        "application/json": {
                            "schema": { "$ref": "#/components/schemas/ApiError" }
                        }
                    }
                },
                "Forbidden": {
                    "description": "Rejected by loopback Host/Origin protection.",
                    "content": {
                        "application/json": {
                            "schema": { "$ref": "#/components/schemas/ApiError" }
                        }
                    }
                },
                "NotFound": {
                    "description": "Requested NT or route was not found.",
                    "content": {
                        "application/json": {
                            "schema": { "$ref": "#/components/schemas/ApiError" }
                        }
                    }
                }
            },
            "schemas": Value::Object(schemas)
        }
    })
}

/// Emit the OpenAPI 3.1.0 specification as deterministic YAML.
pub fn yaml() -> String {
    to_yaml(&document())
}

/// Deterministic, YAML-1.1/1.2-safe serializer for JSON values.
pub(crate) fn to_yaml(value: &Value) -> String {
    let mut out = String::new();
    write_value(value, 0, &mut out);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn push_indent(out: &mut String, indent: usize) {
    for _ in 0..indent {
        out.push(' ');
    }
}

fn needs_quoting(s: &str) -> bool {
    if s.is_empty() {
        return true;
    }
    if s.starts_with(char::is_whitespace) || s.ends_with(char::is_whitespace) {
        return true;
    }
    if s.bytes().any(|b| b < 0x20 || b == 0x7F) {
        return true;
    }
    if matches!(
        s.as_bytes()[0],
        b'-' | b'?'
            | b':'
            | b','
            | b'['
            | b']'
            | b'{'
            | b'}'
            | b'#'
            | b'&'
            | b'*'
            | b'!'
            | b'|'
            | b'>'
            | b'\''
            | b'"'
            | b'%'
            | b'@'
            | b'`'
    ) {
        return true;
    }
    if s.ends_with(':')
        || s.contains(": ")
        || s.contains(" #")
        || s.contains('\t')
        || s.contains('\\')
        || s.contains('"')
        || s.contains('\'')
        || s.contains('{')
        || s.contains('}')
        || s.contains('[')
        || s.contains(']')
        || s.contains(',')
    {
        return true;
    }
    let lower = s.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "true"
            | "false"
            | "null"
            | "~"
            | "yes"
            | "no"
            | "on"
            | "off"
            | "y"
            | "n"
            | ".nan"
            | ".inf"
            | "-.inf"
            | "+.inf"
    ) {
        return true;
    }
    if s.parse::<i64>().is_ok() || s.parse::<f64>().is_ok() {
        return true;
    }
    false
}

fn format_key(k: &str) -> String {
    if needs_quoting(k) || k.contains('\n') {
        serde_json::to_string(k).expect("string serializes")
    } else {
        k.to_string()
    }
}

fn write_string(s: &str, indent: usize, out: &mut String) {
    if s.contains('\n') && !s.bytes().any(|b| b < 0x20 && b != b'\n') {
        if s.ends_with('\n') {
            out.push_str("|\n");
        } else {
            out.push_str("|-\n");
        }
        let body = s.strip_suffix('\n').unwrap_or(s);
        for line in body.split('\n') {
            if !line.is_empty() {
                push_indent(out, indent + 2);
                out.push_str(line);
            }
            out.push('\n');
        }
        return;
    }
    if needs_quoting(s) {
        out.push_str(&serde_json::to_string(s).expect("string serializes"));
    } else {
        out.push_str(s);
    }
    out.push('\n');
}

fn is_inline_scalar(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(_) | Value::Number(_) => true,
        Value::String(s) => !s.contains('\n'),
        Value::Array(a) => a.is_empty(),
        Value::Object(m) => m.is_empty(),
    }
}

fn write_scalar(v: &Value, indent: usize, out: &mut String) {
    match v {
        Value::Null => out.push_str("null\n"),
        Value::Bool(b) => {
            out.push_str(if *b { "true\n" } else { "false\n" });
        }
        Value::Number(n) => {
            out.push_str(&n.to_string());
            out.push('\n');
        }
        Value::String(s) => write_string(s, indent, out),
        Value::Array(a) if a.is_empty() => out.push_str("[]\n"),
        Value::Object(m) if m.is_empty() => out.push_str("{}\n"),
        _ => unreachable!("non-scalar passed to write_scalar"),
    }
}

fn write_object_entries(
    map: &Map<String, Value>,
    indent: usize,
    first_inline: bool,
    out: &mut String,
) {
    // At the document root, emit standard OpenAPI section ordering first.
    const ROOT_ORDER: &[&str] = &[
        "openapi",
        "info",
        "servers",
        "security",
        "paths",
        "components",
    ];
    let keys: Vec<&String> = if indent == 0 {
        let mut ordered = Vec::with_capacity(map.len());
        for &preferred in ROOT_ORDER {
            if let Some((k, _)) = map.get_key_value(preferred) {
                ordered.push(k);
            }
        }
        for k in map.keys() {
            if !ROOT_ORDER.contains(&k.as_str()) {
                ordered.push(k);
            }
        }
        ordered
    } else {
        map.keys().collect()
    };
    for (i, k) in keys.into_iter().enumerate() {
        let v = &map[k];
        if i > 0 || !first_inline {
            push_indent(out, indent);
        }
        out.push_str(&format_key(k));
        out.push(':');
        if is_inline_scalar(v) {
            out.push(' ');
            write_scalar(v, indent, out);
        } else if let Value::String(s) = v {
            out.push(' ');
            write_string(s, indent, out);
        } else {
            out.push('\n');
            write_value(v, indent + 2, out);
        }
    }
}

fn write_value(value: &Value, indent: usize, out: &mut String) {
    match value {
        Value::Object(map) if !map.is_empty() => {
            write_object_entries(map, indent, false, out);
        }
        Value::Array(items) if !items.is_empty() => {
            for item in items {
                push_indent(out, indent);
                match item {
                    Value::Object(map) if !map.is_empty() => {
                        out.push_str("- ");
                        write_object_entries(map, indent + 2, true, out);
                    }
                    Value::Array(sub) if !sub.is_empty() => {
                        out.push_str("-\n");
                        write_value(item, indent + 2, out);
                    }
                    Value::String(s) if s.contains('\n') => {
                        out.push_str("- ");
                        write_string(s, indent + 2, out);
                    }
                    _ => {
                        out.push_str("- ");
                        write_scalar(item, indent + 2, out);
                    }
                }
            }
        }
        other => {
            push_indent(out, indent);
            write_scalar(other, indent, out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn collect_refs(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::Object(map) => {
                if let Some(Value::String(r)) = map.get("$ref") {
                    out.push(r.clone());
                }
                for val in map.values() {
                    collect_refs(val, out);
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    collect_refs(item, out);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn openapi_document_covers_every_route_and_resolves_all_refs() {
        let doc = document();
        assert_eq!(doc["openapi"], "3.1.0");
        assert_eq!(doc["info"]["version"], env!("CARGO_PKG_VERSION"));

        let paths = doc["paths"].as_object().expect("paths object");
        for route in [
            ROUTE_NTS,
            ROUTE_NT,
            ROUTE_NT_MIDI,
            ROUTE_MCP,
            ROUTE_OPENAPI_YAML,
            ROUTE_OPENAPI_JSON,
        ] {
            assert!(
                paths.contains_key(route),
                "missing route {route} in OpenAPI"
            );
        }

        let schemas = doc["components"]["schemas"]
            .as_object()
            .expect("components.schemas");
        for name in ["NtListItem", "NtDetail", "NtStatus", "ApiError"] {
            assert!(
                schemas.contains_key(name),
                "missing schema {name} in components.schemas"
            );
        }

        let mut refs = Vec::new();
        collect_refs(&doc, &mut refs);
        assert!(!refs.is_empty(), "expected $ref pointers");
        for r in refs {
            let pointer = r
                .strip_prefix('#')
                .unwrap_or_else(|| panic!("non-local $ref {r}"));
            assert!(
                doc.pointer(pointer).is_some(),
                "unresolved $ref {r} in OpenAPI document"
            );
        }
    }

    #[test]
    fn yaml_quotes_status_codes_booleans_and_preserves_multiline() {
        let v = json!({
            "openapi": "3.1.0",
            "responses": {
                "200": { "description": "OK: yes\nLine two" },
                "404": { "description": "true" }
            },
            "empty_obj": {},
            "empty_arr": [],
            "list": [{ "a": 1, "b": "no" }, "plain"]
        });
        let y = to_yaml(&v);
        assert!(y.contains("\"200\":"), "{y}");
        assert!(y.contains("\"404\":"), "{y}");
        assert!(y.contains("description: \"true\""), "{y}");
        assert!(y.contains("b: \"no\""), "{y}");
        assert!(y.contains("|-\n"), "{y}");
        assert!(y.contains("empty_obj: {}"), "{y}");
        assert!(y.contains("empty_arr: []"), "{y}");
        assert!(yaml().starts_with("openapi: 3.1.0\ninfo:\n"));
    }
}
