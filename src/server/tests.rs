use super::*;
use axum::body::{Body, to_bytes};
use axum::http::Request as HttpRequest;
use axum::response::Response;
use tower::ServiceExt;

fn cfg(listen: &str, token: Option<&str>) -> ServeConfig {
    ServeConfig::new(listen.parse().unwrap(), token.map(Into::into), 8 << 20).unwrap()
}

async fn get(app: &Router, path: &str, token: Option<&str>) -> (StatusCode, Value) {
    let mut req = HttpRequest::get(path).header(header::HOST, "127.0.0.1:3848");
    if let Some(t) = token {
        req = req.header(header::AUTHORIZATION, format!("Bearer {t}"));
    }
    let res = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = res.status();
    let body = to_bytes(res.into_body(), 1 << 20).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

#[test]
fn a_token_is_required_beyond_loopback() {
    assert!(ServeConfig::new("127.0.0.1:3848".parse().unwrap(), None, 8 << 20).is_ok());
    assert!(ServeConfig::new("[::1]:3848".parse().unwrap(), None, 8 << 20).is_ok());
    let e = ServeConfig::new("0.0.0.0:3848".parse().unwrap(), None, 8 << 20).unwrap_err();
    assert!(e.to_string().contains("needs a token"));
    assert!(
        ServeConfig::new(
            "192.168.1.5:3848".parse().unwrap(),
            Some("s3cret".into()),
            8 << 20
        )
        .is_ok()
    );
    for bad_token in ["", "has space", "line1\nline2", "tab\there"] {
        assert!(
            ServeConfig::new(
                "127.0.0.1:3848".parse().unwrap(),
                Some(bad_token.into()),
                8 << 20
            )
            .is_err(),
            "{bad_token:?}"
        );
    }
}

#[test]
fn body_limit_fits_base64_plus_a_mebibyte() {
    assert_eq!(body_limit(3), 4 + (1 << 20));
    assert_eq!(body_limit(8 << 20), 11_184_812 + (1 << 20));
    assert_eq!(body_limit(usize::MAX), usize::MAX);
}

#[tokio::test]
async fn nts_lists_without_a_token_on_loopback() {
    let reg = crate::mcp::tests::registry(true);
    let app = router(reg, &cfg("127.0.0.1:3848", None), CancellationToken::new());
    let (status, v) = get(&app, "/nts", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        v,
        json!([{ "name": "nt-0077", "identity": "11112-0077", "firmware": "1.21.0", "status": "connected" }])
    );
}

#[tokio::test]
async fn bearer_token_guards_every_route() {
    let reg = crate::mcp::tests::registry(true);
    let app = router(
        reg,
        &cfg("0.0.0.0:3848", Some("s3cret")),
        CancellationToken::new(),
    );
    assert_eq!(get(&app, "/nts", None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(
        get(&app, "/nts", Some("wrong")).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(get(&app, "/mcp", None).await.0, StatusCode::UNAUTHORIZED);
    assert_eq!(get(&app, "/nts", Some("s3cret")).await.0, StatusCode::OK);
}

/// The JSON-RPC result from an SSE or JSON response body.
fn rpc_result(body: &[u8]) -> Value {
    let text = String::from_utf8_lossy(body);
    text.lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .filter_map(|d| serde_json::from_str::<Value>(d.trim()).ok())
        .find(|v| v.get("result").is_some() || v.get("error").is_some())
        .or_else(|| serde_json::from_str(&text).ok())
        .unwrap_or_else(|| panic!("no JSON-RPC reply in {text}"))
}

#[tokio::test]
async fn mcp_session_lists_tools_and_calls_one() {
    let reg = crate::mcp::tests::registry(true);
    let app = router(reg, &cfg("127.0.0.1:3848", None), CancellationToken::new());
    let post = |body: Value, session: Option<String>| {
        let mut req = HttpRequest::post("/mcp")
            .header(header::HOST, "127.0.0.1:3848")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::ACCEPT, "application/json, text/event-stream");
        if let Some(s) = session {
            req = req
                .header("mcp-session-id", s)
                .header("mcp-protocol-version", "2025-11-25");
        }
        req.body(Body::from(body.to_string())).unwrap()
    };
    let res = app
        .clone()
        .oneshot(post(
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocolVersion":"2025-11-25","capabilities":{},
                "clientInfo":{"name":"test","version":"0"}}}),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let session = res
        .headers()
        .get("mcp-session-id")
        .expect("a session id")
        .to_str()
        .unwrap()
        .to_string();
    let init = rpc_result(&to_bytes(res.into_body(), 1 << 20).await.unwrap());
    assert_eq!(init["result"]["serverInfo"]["name"], "nt-bridge");

    let res = app
        .clone()
        .oneshot(post(
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            Some(session.clone()),
        ))
        .await
        .unwrap();
    assert!(res.status().is_success());

    let res = app
        .clone()
        .oneshot(post(
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{
                "name":"show_preset","arguments":{}}}),
            Some(session),
        ))
        .await
        .unwrap();
    let v = rpc_result(&to_bytes(res.into_body(), 1 << 20).await.unwrap());
    assert_eq!(v["result"]["structuredContent"]["name"], "Huron");
    assert_eq!(v["result"]["isError"], false);
}

#[tokio::test]
async fn mcp_refuses_a_foreign_host_on_loopback() {
    let reg = crate::mcp::tests::registry(true);
    let app = router(reg, &cfg("127.0.0.1:3848", None), CancellationToken::new());
    let req = HttpRequest::post("/mcp")
        .header(header::HOST, "evil.example")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .body(Body::from(
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocolVersion":"2025-11-25","capabilities":{},
                "clientInfo":{"name":"test","version":"0"}}})
            .to_string(),
        ))
        .unwrap();
    let res = app.oneshot(req).await.unwrap();
    assert!(res.status().is_client_error(), "{}", res.status());
}

fn post_mcp(host: &str, auth: Option<&str>, body: String) -> HttpRequest<Body> {
    let mut req = HttpRequest::post("/mcp")
        .header(header::HOST, host)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream");
    if let Some(a) = auth {
        req = req.header(header::AUTHORIZATION, a);
    }
    req.body(Body::from(body)).unwrap()
}

fn initialize() -> String {
    json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-11-25","capabilities":{},
        "clientInfo":{"name":"test","version":"0"}}})
    .to_string()
}

#[tokio::test]
async fn token_on_the_lan_any_host_and_scheme_case() {
    let reg = crate::mcp::tests::registry(true);
    let app = router(
        reg,
        &cfg("0.0.0.0:3848", Some("s3cret")),
        CancellationToken::new(),
    );
    let status = |r: Response| r.status();
    let res = app
        .clone()
        .oneshot(post_mcp("bridge.local:3848", None, initialize()))
        .await
        .unwrap();
    assert_eq!(
        status(res),
        StatusCode::UNAUTHORIZED,
        "POST /mcp needs the token too"
    );
    let res = app
        .clone()
        .oneshot(post_mcp(
            "bridge.local:3848",
            Some("bearer s3cret"),
            initialize(),
        ))
        .await
        .unwrap();
    assert_eq!(
        status(res),
        StatusCode::OK,
        "any Host on the LAN; scheme case-insensitive"
    );
    let res = app
        .clone()
        .oneshot(post_mcp(
            "bridge.local:3848",
            Some("Bearer s3cret "),
            initialize(),
        ))
        .await
        .unwrap();
    assert_eq!(
        status(res),
        StatusCode::UNAUTHORIZED,
        "the token is compared exactly"
    );
    let res = app
        .clone()
        .oneshot(post_mcp(
            "bridge.local:3848",
            Some("Basic s3cret"),
            initialize(),
        ))
        .await
        .unwrap();
    assert_eq!(status(res), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn loopback_refuses_browser_origins_and_foreign_hosts_everywhere() {
    let reg = crate::mcp::tests::registry(true);
    let app = router(reg, &cfg("127.0.0.1:3848", None), CancellationToken::new());
    let mut req = post_mcp("127.0.0.1:3848", None, initialize());
    req.headers_mut()
        .insert(header::ORIGIN, "https://evil.example".parse().unwrap());
    assert_eq!(
        app.clone().oneshot(req).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    for bad in [
        "evil.example:3848",
        "[::1]evil.example",
        "[localhost]foo",
        "[::1",
        "[::1]:+3848",
        "localhost:+3848",
        "localhost:notaport",
        "user@localhost:3848",
    ] {
        let req = HttpRequest::get("/nts")
            .header(header::HOST, bad)
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::FORBIDDEN,
            "{bad}"
        );
    }
    for host in [
        "localhost:3848",
        "LOCALHOST:3848",
        "[::1]:3848",
        "127.0.0.1",
        "127.0.0.2:3848",
    ] {
        let req = HttpRequest::get("/nts")
            .header(header::HOST, host)
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            app.clone().oneshot(req).await.unwrap().status(),
            StatusCode::OK,
            "{host}"
        );
    }
}

#[tokio::test]
async fn bodies_over_the_limit_are_refused() {
    let reg = crate::mcp::tests::registry(true);
    let c = cfg("127.0.0.1:3848", None).with_max_body(1024);
    let app = router(reg, &c, CancellationToken::new());
    let big = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"ping","params":{{"pad":"{}"}}}}"#,
        "x".repeat(4096)
    );
    let res = app
        .oneshot(post_mcp("127.0.0.1:3848", None, big))
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[test]
fn comparison_and_scheme() {
    assert!(same(b"abc", b"abc"));
    assert!(!same(b"abd", b"abc"));
    assert!(!same(b"abcd", b"abc"));
    assert!(!same(b"ab", b"abc"));
    assert!(!same(b"", b"abc"));
    assert_eq!(bearer("BEARER  tok"), Some("tok"));
    assert_eq!(bearer("Bearer"), None);
    assert_eq!(bearer("Token tok"), None);
}

#[tokio::test]
async fn duplicate_host_and_authorization_headers_are_refused() {
    let reg = crate::mcp::tests::registry(true);
    let app = router(
        reg.clone(),
        &cfg("127.0.0.1:3848", None),
        CancellationToken::new(),
    );
    let req = HttpRequest::get("/nts")
        .header(header::HOST, "127.0.0.1:3848")
        .header(header::HOST, "evil.example")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.oneshot(req).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );

    let app = router(
        reg,
        &cfg("0.0.0.0:3848", Some("s3cret")),
        CancellationToken::new(),
    );
    let req = HttpRequest::get("/nts")
        .header(header::HOST, "bridge.local:3848")
        .header(header::AUTHORIZATION, "Bearer s3cret")
        .header(header::AUTHORIZATION, "Bearer wrong")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        app.oneshot(req).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
}
