use super::*;
use crate::session::SessionConfig;
use crate::session::tests::fake;
use crate::tracker::ModelHandle;

pub(crate) fn registry(supported: bool) -> Arc<Registry> {
    let (session, _) = fake(0, SessionConfig::default(), |_, _, _, _| vec![]);
    Arc::new(Registry::new(vec![NtEntry {
        name: "nt-0077".into(),
        identity: "11112-0077".into(),
        port: "disting NT".into(),
        firmware: if supported { "1.21.0" } else { "1.10.0" }.into(),
        session,
        model: supported.then(|| ModelHandle::fixed(crate::view::tests::model())),
    }]))
}

fn ok(r: CallToolResult) -> Value {
    assert_eq!(r.is_error, Some(false), "{:?}", r.structured_content);
    r.structured_content.unwrap()
}

fn err(r: CallToolResult) -> Value {
    assert_eq!(r.is_error, Some(true), "{:?}", r.structured_content);
    r.structured_content.unwrap()
}

#[tokio::test]
async fn read_tools() {
    let mcp = NtMcp::new(registry(true));
    let v = ok(mcp.list_nts().await);
    assert_eq!(v["nts"][0]["name"], "nt-0077");
    assert_eq!(v["nts"][0]["status"], "connected");
    assert_eq!(v["nts"][0]["revision"], 7);

    let v = ok(mcp.show_preset(Parameters(NtArgs { nt: None })).await);
    assert_eq!(v["name"], "Huron");
    assert_eq!(v["revision"], 7);

    let v = ok(mcp
        .show_slot(Parameters(ShowSlotArgs {
            nt: Some("11112-0077".into()),
            slot: 0,
            detail: None,
            offset: None,
            limit: Some(2),
            expect: None,
        }))
        .await);
    assert_eq!(v["parameter_list"][1]["display"], "72.0 BPM");

    let v = ok(mcp
        .show_parameter(Parameters(ShowParameterArgs {
            nt: None,
            slot: 0,
            parameter: ParamRef {
                parameter: None,
                name: Some("gain".into()),
                occurrence: Some(2),
            },
            expect: None,
        }))
        .await);
    assert_eq!(v["number"], 3);

    let v = ok(mcp
        .search_parameters(Parameters(SearchArgs {
            nt: None,
            query: "tempo".into(),
            slot: None,
            offset: None,
            limit: None,
        }))
        .await);
    assert_eq!(v["matches"][0]["number"], 1);

    let v = ok(mcp
        .list_algorithms(Parameters(AlgorithmsArgs {
            nt: None,
            query: None,
            offset: None,
            limit: Some(1),
        }))
        .await);
    assert_eq!(v["page"]["next_offset"], 1);

    let v = ok(mcp
        .changes_since(Parameters(ChangesArgs {
            nt: None,
            revision: 0,
        }))
        .await);
    assert_eq!(v["truncated"], false);
}

#[tokio::test]
async fn structured_errors() {
    let mcp = NtMcp::new(registry(true));
    let v = err(mcp
        .show_preset(Parameters(NtArgs {
            nt: Some("nt-9999".into()),
        }))
        .await);
    assert_eq!(v["code"], "not_found");
    let v = err(mcp
        .show_slot(Parameters(ShowSlotArgs {
            nt: None,
            slot: 0,
            detail: None,
            offset: None,
            limit: None,
            expect: Some(Expect {
                guid: "lfo ".into(),
                specifications: None,
            }),
        }))
        .await);
    assert_eq!(v["code"], "stale_expectation");
    assert_eq!(v["current"]["guid"], "clck");

    let mcp = NtMcp::new(registry(false));
    let v = err(mcp.show_preset(Parameters(NtArgs { nt: None })).await);
    assert_eq!(v["code"], "nt_unsupported");
    let v = err(mcp
        .show_preset(Parameters(NtArgs {
            nt: Some("nt-0077".into()),
        }))
        .await);
    assert_eq!(v["code"], "nt_unsupported");
    let v = ok(mcp.list_nts().await);
    assert_eq!(v["nts"][0]["status"], "unsupported");
}

#[test]
fn every_tool_has_a_schema() {
    let names: Vec<String> = NtMcp::tool_router()
        .list_all()
        .into_iter()
        .map(|t| t.name.to_string())
        .collect();
    for want in [
        "list_nts",
        "show_preset",
        "show_slot",
        "show_parameter",
        "search_parameters",
        "list_algorithms",
        "changes_since",
        "refresh",
    ] {
        assert!(
            names.iter().any(|n| n == want),
            "{want} missing from {names:?}"
        );
    }
}

fn entry(name: &str, model: Option<ModelHandle>) -> NtEntry {
    let (session, _) = fake(0, SessionConfig::default(), |_, _, _, _| vec![]);
    NtEntry {
        name: name.into(),
        identity: format!("serial-{name}"),
        port: "disting NT".into(),
        firmware: "1.21.0".into(),
        session,
        model,
    }
}

#[tokio::test]
async fn nt_selection() {
    let none = NtMcp::new(Arc::new(Registry::new(vec![])));
    let v = err(none.show_preset(Parameters(NtArgs { nt: None })).await);
    assert_eq!(v["code"], "nt_absent");

    let two = NtMcp::new(Arc::new(Registry::new(vec![
        entry("a", Some(ModelHandle::fixed(crate::view::tests::model()))),
        entry("b", Some(ModelHandle::fixed(crate::view::tests::model()))),
    ])));
    let v = err(two.show_preset(Parameters(NtArgs { nt: None })).await);
    assert_eq!(v["code"], "not_found");
    assert!(v["message"].as_str().unwrap().contains("a, b"));
    ok(two
        .show_preset(Parameters(NtArgs {
            nt: Some("b".into()),
        }))
        .await);
    ok(two
        .show_preset(Parameters(NtArgs {
            nt: Some("serial-a".into()),
        }))
        .await);
}

#[tokio::test]
async fn before_the_initial_read_tools_say_so() {
    let mcp = NtMcp::new(Arc::new(Registry::new(vec![entry(
        "a",
        Some(ModelHandle::pending()),
    )])));
    let v = err(mcp.show_preset(Parameters(NtArgs { nt: None })).await);
    assert_eq!(v["code"], "nt_unresponsive");
    assert!(v["message"].as_str().unwrap().contains("first time"));
}

#[tokio::test]
async fn refresh_without_a_tracker_reports_the_nt_absent() {
    let mcp = NtMcp::new(registry(true));
    let v = err(mcp.refresh(Parameters(NtArgs { nt: None })).await);
    assert_eq!(v["code"], "nt_absent");
}

#[tokio::test(start_paused = true)]
async fn replies_from_an_unresponsive_nt_carry_its_status() {
    let reg = registry(true);
    let session = reg.all()[0].session.clone();
    let _ = session
        .request(
            crate::session::Request::new(0x60, &[]),
            crate::session::Priority::Client,
        )
        .await;
    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    assert_eq!(reg.all()[0].status(), NtStatus::Unresponsive);
    let mcp = NtMcp::new(reg);
    let v = ok(mcp.show_preset(Parameters(NtArgs { nt: None })).await);
    assert_eq!(v["status"], "unresponsive", "the model is served, flagged");
}

#[test]
fn read_errors_map_to_codes() {
    use crate::reader::ReadError;
    use crate::session::SessionError;
    let c = |e| ToolError::from_read(&e).code;
    assert_eq!(
        c(ReadError::Session(SessionError::Timeout)),
        "nt_unresponsive"
    );
    assert_eq!(c(ReadError::Session(SessionError::Closed)), "nt_absent");
    assert_eq!(
        c(ReadError::Session(SessionError::Nt("x".into()))),
        "nt_error"
    );
    assert_eq!(c(ReadError::Malformed(0x43)), "nt_error");
}
