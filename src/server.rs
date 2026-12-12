//! HTTP server: `/nts`, `/nts/{name}`, `/nts/{name}/midi` (WebSocket tunnel),
//! `/mcp` (Streamable HTTP via rmcp), and `/openapi.yaml` / `/openapi.json`,
//! behind optional bearer-token auth and loopback Host/Origin guards.

use crate::mcp::NtMcp;
use crate::registry::{NtDetail, NtListItem, Registry};
use crate::view::ToolError;
use axum::extract::{Path, Request, State};
use axum::http::{Method, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_LISTEN: &str = "127.0.0.1:3848";

pub(crate) const ROUTE_NTS: &str = "/nts";
pub(crate) const ROUTE_NT: &str = "/nts/{name}";
pub(crate) const ROUTE_NT_MIDI: &str = "/nts/{name}/midi";
pub(crate) const ROUTE_MCP: &str = "/mcp";
pub(crate) const ROUTE_OPENAPI_YAML: &str = "/openapi.yaml";
pub(crate) const ROUTE_OPENAPI_JSON: &str = "/openapi.json";

/// Structured error body returned by all REST endpoints and HTTP guards.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct ApiError {
    /// Machine-readable error code (e.g. `unauthorized`, `forbidden`, `not_found`, `method_not_allowed`, `upgrade_required`, `busy`).
    pub code: String,
    /// Human- and agent-readable explanation with corrective guidance.
    pub message: String,
    /// Optional structured context showing current valid values or state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current: Option<Value>,
}

impl ApiError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        ApiError {
            code: code.into(),
            message: message.into(),
            current: None,
        }
    }
}

impl From<ToolError> for ApiError {
    fn from(e: ToolError) -> Self {
        ApiError {
            code: e.code.to_string(),
            message: e.message,
            current: e.current,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ServeConfig {
    listen: SocketAddr,
    token: Option<String>,
    max_body: usize,
    max_file: usize,
}

/// Request body limit for files of up to `max_file` bytes sent as base64.
fn body_limit(max_file: usize) -> usize {
    max_file
        .div_ceil(3)
        .saturating_mul(4)
        .saturating_add(1 << 20)
}

impl ServeConfig {
    /// Build and validate a server config: refuses to listen beyond loopback
    /// without a non-empty printable-ASCII bearer token, and derives the HTTP
    /// body limit from `max_file`.
    pub fn new(
        listen: SocketAddr,
        token: Option<String>,
        max_file: usize,
    ) -> anyhow::Result<ServeConfig> {
        if !listen.ip().is_loopback() && token.is_none() {
            anyhow::bail!(
                "listening on {listen} needs a token: pass --token-file or set NT_BRIDGE_TOKEN"
            );
        }
        if let Some(t) = &token {
            if t.is_empty() {
                anyhow::bail!("the token is empty");
            }
            if !t.bytes().all(|b| (0x21..=0x7E).contains(&b)) {
                anyhow::bail!("the token must be printable ASCII without whitespace");
            }
        }
        Ok(ServeConfig {
            listen,
            token,
            max_body: body_limit(max_file),
            max_file,
        })
    }

    #[cfg(test)]
    pub(crate) fn with_max_body(mut self, max_body: usize) -> Self {
        self.max_body = max_body;
        self
    }
}

/// `given == token`, in time that depends only on the token's length.
fn same(given: &[u8], token: &[u8]) -> bool {
    let mut diff = u8::from(given.len() != token.len());
    for (i, t) in token.iter().enumerate() {
        diff |= t ^ given.get(i).copied().unwrap_or(0);
    }
    diff == 0
}

/// The credential of an `Authorization: Bearer <token>` header (scheme
/// case-insensitive).
fn bearer(v: &str) -> Option<&str> {
    let (scheme, credential) = v.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| credential.trim_start_matches(' '))
}

async fn auth(State(token): State<Arc<str>>, req: Request, next: Next) -> Response {
    let mut headers = req.headers().get_all(header::AUTHORIZATION).iter();
    let given = match (headers.next(), headers.next()) {
        (Some(v), None) => v.to_str().ok().and_then(bearer),
        _ => None,
    };
    if given.is_some_and(|g| same(g.as_bytes(), token.as_bytes())) {
        return next.run(req).await;
    }
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        Json(ApiError::new(
            "unauthorized",
            "missing or wrong bearer token; send `Authorization: Bearer <token>`",
        )),
    )
        .into_response()
}

fn is_port(p: &str) -> bool {
    !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok()
}

fn is_loopback_host(raw: &str) -> bool {
    if let Some(rest) = raw.strip_prefix('[') {
        let Some((v6, after)) = rest.split_once(']') else {
            return false;
        };
        if !after.is_empty() && after.strip_prefix(':').is_none_or(|p| !is_port(p)) {
            return false;
        }
        return v6.parse::<Ipv6Addr>().is_ok_and(|ip| ip.is_loopback());
    }
    let host = match raw.rsplit_once(':') {
        Some((h, p)) if is_port(p) => h,
        Some(_) => return false,
        None => raw,
    };
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
}

/// On loopback: only one loopback Host name, and no browser Origin, so a web
/// page (directly or by DNS rebinding) cannot reach the NTs.
async fn loopback_only(req: Request, next: Next) -> Response {
    let mut hosts = req.headers().get_all(header::HOST).iter();
    let host_ok = match (hosts.next(), hosts.next()) {
        (Some(v), None) => v.to_str().ok().is_some_and(is_loopback_host),
        _ => false,
    };
    let origin_ok = !req.headers().contains_key(header::ORIGIN);
    if host_ok && origin_ok {
        return next.run(req).await;
    }
    (
        StatusCode::FORBIDDEN,
        Json(ApiError::new(
            "forbidden",
            "on loopback the Bridge takes only loopback Host names and no browser Origin",
        )),
    )
        .into_response()
}

async fn nts(State(registry): State<Arc<Registry>>) -> impl IntoResponse {
    let list: Vec<NtListItem> = registry.all().iter().map(|n| n.list_item()).collect();
    ([(header::CACHE_CONTROL, "no-store")], Json(list))
}

async fn nt_detail(Path(name): Path<String>, State(registry): State<Arc<Registry>>) -> Response {
    match registry.find(Some(&name)) {
        Ok(entry) => {
            let detail: NtDetail = entry.detail();
            ([(header::CACHE_CONTROL, "no-store")], Json(detail)).into_response()
        }
        Err(e) => (StatusCode::NOT_FOUND, Json(ApiError::from(e))).into_response(),
    }
}

async fn openapi_yaml() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "application/yaml; charset=utf-8")],
        crate::openapi::yaml(),
    )
}

async fn openapi_json() -> impl IntoResponse {
    Json(crate::openapi::document())
}

async fn not_found(method: Method, uri: Uri) -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(ApiError::new(
            "not_found",
            format!(
                "no route for {method} {}; available routes: GET {ROUTE_NTS}, GET {ROUTE_NT}, GET {ROUTE_NT_MIDI} (WebSocket), {ROUTE_MCP}, GET {ROUTE_OPENAPI_YAML}, GET {ROUTE_OPENAPI_JSON}",
                uri.path()
            ),
        )),
    )
        .into_response()
}

async fn method_not_allowed(method: Method, uri: Uri) -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        Json(ApiError::new(
            "method_not_allowed",
            format!(
                "{method} is not allowed on {}; see GET {ROUTE_OPENAPI_YAML} for supported methods",
                uri.path()
            ),
        )),
    )
        .into_response()
}

pub(crate) fn router(
    registry: Arc<Registry>,
    cfg: &ServeConfig,
    cancel: CancellationToken,
) -> Router {
    let mut mcp_cfg = StreamableHttpServerConfig::default()
        .with_cancellation_token(cancel.clone())
        .with_max_request_body_bytes(cfg.max_body);
    if !cfg.listen.ip().is_loopback() {
        // Reached by LAN names and addresses we cannot list; the bearer
        // token, which a rebinding page cannot know, protects instead.
        mcp_cfg = mcp_cfg.disable_allowed_hosts();
    }
    let reg = registry.clone();
    let max_file = cfg.max_file;
    let files = Arc::new(crate::ops::FileCache::default());
    let mcp = StreamableHttpService::new(
        move || {
            Ok(NtMcp::new(reg.clone())
                .with_max_file(max_file)
                .with_file_cache(files.clone()))
        },
        LocalSessionManager::default().into(),
        mcp_cfg,
    );
    let tunnel_ctx = crate::tunnel::TunnelContext::new(cancel);
    let mut app = Router::new()
        .route(ROUTE_NTS, get(nts))
        .route(ROUTE_NT, get(nt_detail))
        .route(
            ROUTE_NT_MIDI,
            get(crate::tunnel::handler).layer(axum::Extension(tunnel_ctx)),
        )
        .route(ROUTE_OPENAPI_YAML, get(openapi_yaml))
        .route(ROUTE_OPENAPI_JSON, get(openapi_json))
        .with_state(registry)
        .route_service(ROUTE_MCP, mcp)
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed);
    if cfg.listen.ip().is_loopback() {
        app = app.layer(axum::middleware::from_fn(loopback_only));
    }
    match &cfg.token {
        Some(t) => app.layer(axum::middleware::from_fn_with_state(
            Arc::<str>::from(t.as_str()),
            auth,
        )),
        None => app,
    }
}

/// A reserved address, held throughout MIDI discovery so a second copy
/// cannot start probing the same hardware before noticing a port conflict.
pub struct BoundServer {
    listener: tokio::net::TcpListener,
    cfg: ServeConfig,
}

impl ServeConfig {
    pub async fn bind(self) -> anyhow::Result<BoundServer> {
        let listener = tokio::net::TcpListener::bind(self.listen)
            .await
            .map_err(|e| anyhow::anyhow!("cannot listen on {}: {e}", self.listen))?;
        Ok(BoundServer {
            listener,
            cfg: self,
        })
    }
}

impl BoundServer {
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    pub async fn serve(
        self,
        registry: Arc<Registry>,
        cancel: CancellationToken,
    ) -> anyhow::Result<()> {
        let app = router(registry, &self.cfg, cancel.child_token());
        tracing::info!(
            listen = %self.local_addr()?,
            auth = self.cfg.token.is_some(),
            "serving {ROUTE_MCP}, {ROUTE_NTS}, and {ROUTE_OPENAPI_YAML}"
        );
        axum::serve(self.listener, app)
            .with_graceful_shutdown(async move { cancel.cancelled().await })
            .await?;
        Ok(())
    }
}

/// Serve until `cancel` fires.
pub async fn serve(
    registry: Arc<Registry>,
    cfg: ServeConfig,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    cfg.bind().await?.serve(registry, cancel).await
}

#[cfg(test)]
mod tests;
