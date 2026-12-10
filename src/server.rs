//! HTTP server: `/mcp` (Streamable HTTP via rmcp), `/nts`, and the
//! `/nts/{name}/midi` WebSocket tunnel, behind optional bearer-token auth.

use crate::mcp::NtMcp;
use crate::registry::Registry;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use serde_json::{Value, json};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_LISTEN: &str = "127.0.0.1:3848";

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
        Json(json!({ "code": "unauthorized", "message": "missing or wrong bearer token" })),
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
        Json(json!({
            "code": "forbidden",
            "message": "on loopback the Bridge takes only loopback Host names and no browser Origin",
        })),
    )
        .into_response()
}

async fn nts(State(registry): State<Arc<Registry>>) -> Json<Value> {
    let list: Vec<Value> = registry
        .all()
        .iter()
        .map(|n| {
            json!({
                "name": n.name,
                "identity": n.identity,
                "firmware": n.firmware,
                "status": n.status(),
            })
        })
        .collect();
    Json(json!(list))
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
        .route("/nts", get(nts))
        .route(
            "/nts/{name}/midi",
            get(crate::tunnel::handler).layer(axum::Extension(tunnel_ctx)),
        )
        .with_state(registry)
        .route_service("/mcp", mcp);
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

/// Serve until `cancel` fires.
pub async fn serve(
    registry: Arc<Registry>,
    cfg: ServeConfig,
    cancel: CancellationToken,
) -> anyhow::Result<()> {
    let app = router(registry, &cfg, cancel.child_token());
    let listener = tokio::net::TcpListener::bind(cfg.listen)
        .await
        .map_err(|e| anyhow::anyhow!("cannot listen on {}: {e}", cfg.listen))?;
    tracing::info!(listen = %cfg.listen, auth = cfg.token.is_some(), "serving /mcp and /nts");
    axum::serve(listener, app)
        .with_graceful_shutdown(async move { cancel.cancelled().await })
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests;
