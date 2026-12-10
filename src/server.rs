//! HTTP: `/mcp` (Streamable HTTP via rmcp) and `/nts`, behind a bearer
//! token (spec §3, §10, §11).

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
use std::net::SocketAddr;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_LISTEN: &str = "127.0.0.1:3848";

#[derive(Debug, Clone)]
pub struct ServeConfig {
    pub listen: SocketAddr,
    /// Required unless `listen` is loopback.
    pub token: Option<String>,
    /// Largest request body, from the largest file an MCP tool accepts.
    pub max_body: usize,
    /// Largest file the SD tools read or write.
    pub max_file: usize,
}

/// Request body limit for files of up to `max_file` bytes sent as base64.
pub fn body_limit(max_file: usize) -> usize {
    max_file.div_ceil(3) * 4 + (1 << 20)
}

/// Refuse to listen beyond loopback without a token.
pub fn check(cfg: &ServeConfig) -> anyhow::Result<()> {
    if !cfg.listen.ip().is_loopback() && cfg.token.is_none() {
        anyhow::bail!(
            "listening on {} needs a token: pass --token-file or set NT_BRIDGE_TOKEN",
            cfg.listen
        );
    }
    if cfg.token.as_deref().is_some_and(str::is_empty) {
        anyhow::bail!("the token is empty");
    }
    Ok(())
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
    let given = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(bearer);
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

/// On loopback: only loopback Host names, and no browser Origin, so a web
/// page (directly or by DNS rebinding) cannot reach the NTs.
async fn loopback_only(req: Request, next: Next) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let name = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => host.split(':').next().unwrap_or(""),
    };
    let host_ok = matches!(name, "localhost" | "127.0.0.1" | "::1");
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

pub fn router(registry: Arc<Registry>, cfg: &ServeConfig, cancel: CancellationToken) -> Router {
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
    let mut app = Router::new()
        .route("/nts", get(nts))
        .route(
            "/nts/{name}/midi",
            get(crate::tunnel::handler).layer(axum::Extension(cancel.clone())),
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
    check(&cfg)?;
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
