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
            parameter: None,
            name: Some("gain".into()),
            occurrence: Some(2),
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

    let v = ok(mcp.show_routing(Parameters(NtArgs { nt: None })).await);
    for key in ["slots", "buses", "warnings", "revision"] {
        assert!(v.get(key).is_some(), "{key} missing: {v}");
    }
    assert_eq!(v["slots"][0]["slot"], 0);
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
        "show_settings",
        "show_routing",
        "show_screen",
        "show_cpu",
        "check_memory",
        "list_sd",
        "read_sd_file",
        "write_sd_file",
        "delete_sd_file",
        "make_sd_directory",
        "rename_sd",
        "remount_sd",
        "install_plugin",
        "changes_since",
        "refresh",
        "set_parameter",
        "set_mapping",
        "rename_slot",
        "set_visual_style",
        "add_algorithm",
        "remove_algorithm",
        "move_algorithm",
        "respecify_algorithm",
        "rename_preset",
        "load_preset",
        "new_preset",
        "rename_bus",
        "reset_bus_name",
        "save_preset",
        "set_setting",
        "set_display_mode",
        "remote_control",
        "revert_settings",
        "focus_parameter",
        "wake",
        "send_tuning",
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

#[test]
fn set_parameter_takes_exactly_one_value() {
    use crate::edit::ValueSpec;
    assert_eq!(value_spec(Some(3), None, None).unwrap(), ValueSpec::Raw(3));
    assert_eq!(
        value_spec(None, Some(1.5), None).unwrap(),
        ValueSpec::Scaled(1.5)
    );
    assert_eq!(
        value_spec(None, None, Some("On".into())).unwrap(),
        ValueSpec::Text("On".into())
    );
    for (v, x, t) in [
        (None, None, None),
        (Some(1), Some(1.0), None),
        (Some(1), None, Some("On".to_string())),
    ] {
        assert_eq!(value_spec(v, x, t).unwrap_err().code, "invalid_argument");
    }
}

#[test]
fn remote_control_arguments() {
    use crate::edit::Remote;
    let args = |control, index, action, amount| RemoteArgs {
        nt: None,
        control,
        index,
        action,
        amount,
    };
    let ok = |a| remote_action(&a).unwrap();
    let bad = |a| remote_action(&a).unwrap_err().code;
    assert_eq!(
        ok(args(Control::Button, 3, Action::Press, None)),
        Remote::Press(3)
    );
    assert_eq!(
        ok(args(Control::Button, 3, Action::Release, None)),
        Remote::Release(3)
    );
    assert_eq!(
        ok(args(Control::Encoder, 1, Action::Turn, Some(-5))),
        Remote::Turn {
            encoder: 1,
            delta: -5
        }
    );
    assert_eq!(
        ok(args(Control::Pot, 2, Action::Set, Some(4095))),
        Remote::Pot {
            pot: 2,
            value: 4095
        }
    );
    assert_eq!(
        bad(args(Control::Encoder, 0, Action::Turn, None)),
        "invalid_argument"
    );
    assert_eq!(
        bad(args(Control::Pot, 0, Action::Set, Some(-1))),
        "invalid_argument"
    );
    assert_eq!(
        bad(args(Control::Button, 0, Action::Turn, Some(1))),
        "invalid_argument"
    );
    assert_eq!(
        bad(args(Control::Encoder, 0, Action::Press, None)),
        "invalid_argument"
    );
}

#[tokio::test]
async fn file_tools_check_their_arguments_before_the_nt() {
    let mcp = NtMcp::new(registry(true)).with_max_file(10);
    let v = err(mcp
        .list_sd(Parameters(ListSdArgs {
            nt: None,
            path: Some("presets".into()),
            offset: None,
            limit: None,
        }))
        .await);
    assert_eq!(v["code"], "invalid_argument");
    let write = |text: Option<&str>, base64: Option<&str>| WriteSdArgs {
        nt: None,
        path: "/a.txt".into(),
        text: text.map(Into::into),
        base64: base64.map(Into::into),
        overwrite: None,
    };
    let v = err(mcp
        .write_sd_file(Parameters(write(Some("x"), Some("eA=="))))
        .await);
    assert!(
        v["message"]
            .as_str()
            .unwrap()
            .contains("`text` or `base64`")
    );
    let v = err(mcp.write_sd_file(Parameters(write(None, Some("!!")))).await);
    assert!(v["message"].as_str().unwrap().contains("base64"));
    let v = err(mcp
        .write_sd_file(Parameters(write(Some("more than ten bytes"), None)))
        .await);
    assert_eq!(v["code"], "too_large");
    let v = err(mcp
        .show_screen(Parameters(ScreenArgs {
            nt: None,
            scale: Some(9),
        }))
        .await);
    assert_eq!(v["code"], "invalid_argument");
}

#[tokio::test]
async fn show_guide_works_without_any_connected_nt() {
    let mcp = NtMcp::new(Arc::new(Registry::default()));
    let v = ok(mcp
        .show_guide(Parameters(GuideArgs {
            topic: None,
            query: None,
        }))
        .await);
    assert_eq!(v["topic"], "overview");
    assert!(v["content"].as_str().unwrap().contains("64-bus"));

    let v = ok(mcp
        .show_guide(Parameters(GuideArgs {
            topic: Some("mappings".into()),
            query: None,
        }))
        .await);
    assert_eq!(v["topic"], "mappings");
    assert!(v["content"].as_str().unwrap().contains("CV_voltage"));

    let v = ok(mcp
        .show_guide(Parameters(GuideArgs {
            topic: None,
            query: Some("Tintinnabuli".into()),
        }))
        .await);
    assert_eq!(v["matches"][0]["topic"], "polysynths");

    let v = err(mcp
        .show_guide(Parameters(GuideArgs {
            topic: Some("bogus".into()),
            query: None,
        }))
        .await);
    assert_eq!(v["code"], "not_found");
    assert!(v["message"].as_str().unwrap().contains("signal-flow"));
}

#[test]
fn unknown_tool_arguments_are_rejected() {
    // Bug report #2: calling save_preset with {"name": "..."} must fail
    // instead of silently ignoring `name`.
    let e = serde_json::from_value::<SaveArgs>(json!({ "name": "Bak261210" })).unwrap_err();
    assert!(e.to_string().contains("unknown field `name`"), "{e}");

    let e = serde_json::from_value::<SetParameterArgs>(json!({
        "slot": 0,
        "parameter": 1,
        "value": 5,
        "bogus": true
    }))
    .unwrap_err();
    assert!(e.to_string().contains("unknown field `bogus`"), "{e}");

    let e = serde_json::from_value::<SetMappingArgs>(json!({
        "slot": 0,
        "parameter": 1,
        "kind": "cv",
        "delta": -40,
        "extra": 1
    }))
    .unwrap_err();
    assert!(e.to_string().contains("unknown field `extra`"), "{e}");

    // Negative signed i16 delta parses cleanly; out-of-range unsigned value is rejected.
    let ok_map: SetMappingArgs = serde_json::from_value(json!({
        "slot": 0,
        "parameter": 1,
        "kind": "cv",
        "delta": -40
    }))
    .unwrap();
    assert_eq!(ok_map.delta, Some(-40));
    assert!(
        serde_json::from_value::<SetMappingArgs>(json!({
            "slot": 0,
            "parameter": 1,
            "kind": "cv",
            "delta": 65496
        }))
        .is_err()
    );

    // Every tool schema with parameters advertises additionalProperties: false.
    let mcp = NtMcp::new(Arc::new(Registry::default()));
    for tool in mcp.tool_router.list_all() {
        if tool.name == "list_nts" {
            continue;
        }
        assert_eq!(
            tool.input_schema.get("additionalProperties"),
            Some(&json!(false)),
            "tool {} should reject unknown fields in its schema",
            tool.name
        );
    }
}

#[tokio::test]
async fn operations_need_a_supported_nt() {
    let mcp = NtMcp::new(registry(false));
    let v = err(mcp.show_cpu(Parameters(NtArgs { nt: None })).await);
    assert_eq!(v["code"], "nt_unsupported");
}
