use super::*;
use crate::model::{AlgorithmShape, EventLog, NtInfo, Parameter, Preset};
use crate::protocol::{IoLayout, LibraryEntry, Mapping, Page, ParamInfo, Value as PValue};
use std::collections::BTreeMap;
use std::sync::Arc;

fn param(number: u16, name: &str, unit: u8, pot: u8, enums: &[&str]) -> Parameter {
    Parameter {
        info: ParamInfo {
            number,
            name: name.into(),
            min: -100,
            max: 3000,
            default: 0,
            unit,
            power_of_ten: pot,
            io_flags: 0,
        },
        enums: enums.iter().map(|s| s.to_string()).collect(),
    }
}

fn units() -> Vec<String> {
    [
        "",
        "dB",
        "dB",
        "%",
        "Hz",
        " semitones",
        " cents",
        "ms",
        "s",
        " frames",
        "",
        "mV",
        "V",
        " BPM",
        " degrees",
        "",
        "",
        "",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect()
}

pub(crate) fn model() -> NtModel {
    let shape = AlgorithmShape {
        parameters: vec![
            param(0, "Bypass", 1, 0, &["Off            ", "On             "]),
            param(1, "Tempo", 14, 1, &[]),
            param(2, "Gain", 2, 1, &[]),
            param(3, "Gain", 2, 1, &[]),
            param(4, "Program", 16, 0, &[]),
            param(5, "Steps", 0, 0, &[]),
        ],
        pages: vec![Page {
            name: "Common".into(),
            parameters: vec![0, 1, 2, 3, 4, 5],
        }],
        output_mode_links: BTreeMap::new(),
    };
    let v = |raw| PValue {
        raw,
        disabled: false,
    };
    let mut mappings = BTreeMap::new();
    mappings.insert(
        2,
        Mapping {
            version: 8,
            raw: vec![1, 2, 3],
            cv: None,
            midi: None,
            i2c: None,
        },
    );
    let slot = Slot {
        guid: "clck".into(),
        name: "Carol Clock".into(),
        specifications: vec![1],
        style: None,
        shape: Arc::new(shape),
        values: vec![
            v(1),
            v(720),
            v(-30),
            PValue {
                raw: 15,
                disabled: true,
            },
            v(0),
            v(16),
        ],
        value_strings: BTreeMap::from([(4, "beat.lua".to_string())]),
        mappings,
        buses: Default::default(),
    };
    let mut bus_names: Vec<String> = (1..=12).map(|i| format!("Input {i}")).collect();
    bus_names.extend((1..=8).map(|i| format!("Output {i}")));
    bus_names.extend((1..=44).map(|i| format!("Aux {i}")));
    bus_names[20] = "Kick".into();
    NtModel {
        settings: vec![],
        info: NtInfo {
            name: "nt-0077".into(),
            identity: "11112-0077".into(),
            sysex_id: 0,
            firmware: "v1.21.0".into(),
            io: Some(IoLayout {
                inputs: 12,
                outputs: 8,
                aux: 44,
            }),
        },
        unit_strings: units(),
        library: vec![
            LibraryEntry {
                index: 0,
                guid: "clck".into(),
                name: "Clock".into(),
                specifications: vec![],
                is_plugin: false,
                is_loaded: true,
                filename: None,
            },
            LibraryEntry {
                index: 1,
                guid: "lfo ".into(),
                name: "LFO".into(),
                specifications: vec![],
                is_plugin: false,
                is_loaded: true,
                filename: None,
            },
        ],
        preset: Preset {
            name: "Huron".into(),
            bus_names,
            slots: vec![slot],
            perf_items: vec![],
        },
        revision: 7,
    }
}

#[test]
fn display_text() {
    let m = model();
    let s = &m.preset.slots[0];
    let d = |n| display(&m, s, n).unwrap();
    assert_eq!(d(0), "On", "enum strings are trimmed");
    assert_eq!(d(1), "72.0 BPM", "unit n is the NT's string n-1");
    assert_eq!(d(2), "-3.0dB");
    assert_eq!(d(4), "beat.lua", "string-valued parameters use 0x50 text");
    assert_eq!(d(5), "16");
}

#[test]
fn parameters_by_number_name_and_occurrence() {
    let m = model();
    let s = &m.preset.slots[0];
    let r = |parameter, name: Option<&str>, occurrence| ParamRef {
        parameter,
        name: name.map(Into::into),
        occurrence,
    };
    assert_eq!(parameter(s, &r(Some(1), None, None)), Ok(1));
    assert_eq!(parameter(s, &r(None, Some("gain"), None)), Ok(2));
    assert_eq!(parameter(s, &r(None, Some("Gain"), Some(2))), Ok(3));
    let e = parameter(s, &r(None, Some("Gain"), Some(3))).unwrap_err();
    assert_eq!(e.code, code::NOT_FOUND);
    assert!(e.message.contains("occurs 2 times"));
    let e = parameter(s, &r(None, Some("tem"), None)).unwrap_err();
    assert_eq!(e.current, Some(json!({ "similar": ["Tempo"] })));
    assert_eq!(
        parameter(s, &r(Some(6), None, None)).unwrap_err().code,
        code::NOT_FOUND
    );
    let e = parameter(s, &r(None, Some("Gain"), Some(0))).unwrap_err();
    assert_eq!(e.code, code::INVALID);
    assert_eq!(e.message, "occurrence counts from 1");
    assert_eq!(
        parameter(s, &r(None, None, None)).unwrap_err().code,
        code::INVALID
    );
    assert_eq!(
        parameter(s, &r(Some(0), Some("Bypass"), None))
            .unwrap_err()
            .code,
        code::INVALID
    );
    assert_eq!(
        parameter(s, &r(None, Some("   "), None)).unwrap_err().code,
        code::INVALID
    );
}

#[test]
fn expect_refuses_a_different_algorithm() {
    let m = model();
    let ok = Expect {
        guid: "clck".into(),
        specifications: None,
    };
    assert!(slot(&m, 0, Some(&ok)).is_ok());
    let stale = Expect {
        guid: "clck".into(),
        specifications: Some(vec![2]),
    };
    let e = slot(&m, 0, Some(&stale)).unwrap_err();
    assert_eq!(e.code, code::STALE_EXPECTATION);
    assert_eq!(e.current.unwrap()["specifications"], json!([1]));
    assert_eq!(slot(&m, 3, None).unwrap_err().code, code::NOT_FOUND);
}

#[test]
fn preset_shows_only_renamed_buses() {
    let v = preset(&model());
    assert_eq!(v["revision"], 7);
    assert_eq!(v["renamed_buses"], json!({ "21": "Kick" }));
    assert_eq!(v["slots"][0]["algorithm"], "Clock");
    assert_eq!(v["slots"][0]["parameters"], 6);
}

#[test]
fn slot_paging_and_detail() {
    let m = model();
    let v = slot_view(&m, 0, None, false, Paging::new(Some(2), Some(2), 64)).unwrap();
    assert_eq!(
        v["parameters_page"],
        json!({ "total": 6, "offset": 2, "next_offset": 4 })
    );
    let list = v["parameter_list"].as_array().unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["mapped"], true);
    assert_eq!(list[1]["disabled"], true);
    let v = slot_view(&m, 0, None, true, Paging::new(None, None, 64)).unwrap();
    assert!(v["parameters_page"].get("next_offset").is_none());
    assert_eq!(v["parameter_list"][0]["enums"], json!(["Off", "On"]));
    assert_eq!(v["parameter_list"][1]["unit"], "BPM");
    assert!(v["parameter_list"][2]["mapping"].get("raw").is_none());
    assert_eq!(v["pages"][0]["name"], "Common");
}

#[test]
fn parameter_search_and_library() {
    let m = model();
    let v = search(&m, "GAIN", None, Paging::new(None, None, 50)).unwrap();
    assert_eq!(v["page"]["total"], 2);
    assert_eq!(v["matches"][1]["slot_name"], "Carol Clock");
    let v = algorithms(&m, Some("lf"), Paging::new(None, None, 50));
    assert_eq!(v["algorithms"], json!([{ "guid": "lfo ", "name": "LFO" }]));
    let v = parameter_view(
        &m,
        0,
        None,
        &ParamRef {
            parameter: Some(1),
            name: None,
            occurrence: None,
        },
    )
    .unwrap();
    assert_eq!(v["page"], "Common");
    assert_eq!(v["display"], "72.0 BPM");
}

#[test]
fn changes_have_kind_and_source() {
    let mut log = EventLog::new(10);
    log.record(
        Source::Client {
            request: "r1".into(),
        },
        vec![crate::model::Change::PresetChanged {
            old: "A".into(),
            new: "B".into(),
        }],
    );
    let v = changes(&log.since(0));
    assert_eq!(
        v,
        json!({
            "revision": 1, "truncated": false,
            "events": [{ "revision": 1, "kind": "preset_changed", "source": "client", "request": "r1", "old": "A", "new": "B" }]
        })
    );
}

#[test]
fn errors_serialize_with_code() {
    let mut e = ToolError::new(code::NT_ABSENT, "gone");
    assert_eq!(
        e.to_json(),
        json!({ "code": "nt_absent", "message": "gone" })
    );
    e.current = Some(json!(1));
    assert_eq!(e.to_json()["current"], 1);
}

#[test]
fn search_in_a_missing_slot_is_not_found() {
    let m = model();
    let e = search(&m, "gain", Some(9), Paging::new(None, None, 50)).unwrap_err();
    assert_eq!(e.code, code::NOT_FOUND);
    let v = search(&m, "gain", Some(0), Paging::new(None, None, 50)).unwrap();
    assert_eq!(v["page"]["total"], 2);
}

#[test]
fn a_parameter_number_past_the_shape_does_not_panic() {
    let m = model();
    let s = &m.preset.slots[0];
    assert_eq!(parameter_json(&m, s, 99, true), json!({ "number": 99 }));
    assert_eq!(display(&m, s, 99), None);
}

#[test]
fn settings_show_group_options_range_and_flags() {
    use crate::model::Setting;
    use crate::protocol::{SettingInfo, SettingValue};
    let mut m = model();
    let info = |id, name: &str, unit, flags, enums: &[&str]| SettingInfo {
        id,
        name: name.into(),
        kind: 0,
        unit,
        flags,
        min: 0,
        max: 4,
        default: 2,
        max_length: 0,
        enums: enums.iter().map(|e| e.to_string()).collect(),
    };
    m.settings = vec![
        Setting {
            info: info(23, "Add algorithms bypassed", 1, 0, &["No", "Yes"]),
            group: vec!["Settings".into(), "UI".into()],
            value: SettingValue {
                raw: Some(1),
                display: "Yes".into(),
            },
        },
        Setting {
            info: info(25, "Sample rate", 0, 1, &[]),
            group: vec!["Settings".into(), "Engine".into()],
            value: SettingValue {
                raw: Some(2),
                display: "48kHz".into(),
            },
        },
    ];
    let all = settings(&m, None, Paging::new(None, None, 100));
    let s = &all["settings"];
    assert_eq!(s[0]["group"], "Settings > UI");
    assert_eq!(s[0]["options"], json!(["No", "Yes"]));
    assert_eq!(s[0]["display"], "Yes");
    assert_eq!(s[1]["max"], 4);
    assert_eq!(s[1]["flags"], json!(["restarts_audio"]));
    let ui = settings(&m, Some("ui"), Paging::new(None, None, 100));
    assert_eq!(ui["settings"].as_array().unwrap().len(), 1, "by group");
    let path = settings(&m, Some("Settings > UI"), Paging::new(None, None, 100));
    assert_eq!(
        path["settings"].as_array().unwrap().len(),
        1,
        "by the path shown"
    );
}

#[test]
fn lookup_errors_guide_the_caller_to_valid_options() {
    let m = model();

    // Missing slot includes current slots list.
    let e = slot(&m, 5, None).unwrap_err();
    assert_eq!(e.code, code::NOT_FOUND);
    assert!(e.message.contains("0–0"), "{}", e.message);
    assert_eq!(
        e.current.unwrap()["slots"][0]["guid"],
        json!("clck"),
        "missing slot includes current slots"
    );

    // Passing an algorithm name (wrong length -> INVALID) or wrong-case GUID (NOT_FOUND)
    // suggests the real GUID(s).
    let e = algorithm(&m.library, "Clock").unwrap_err();
    assert_eq!(e.code, code::INVALID);
    assert!(e.message.contains("\"clck\""), "{}", e.message);
    assert_eq!(
        e.current.unwrap()["matches"],
        json!([{ "guid": "clck", "name": "Clock" }])
    );

    let e = algorithm(&m.library, "CLCK").unwrap_err();
    assert_eq!(e.code, code::NOT_FOUND);
    assert!(e.message.contains("\"clck\""), "{}", e.message);

    // Wrong specification count or value attaches specification schema.
    let mut entry = m.library[0].clone();
    entry.specifications = vec![crate::protocol::SpecificationInfo {
        name: "Channels".into(),
        min: 1,
        max: 4,
        default: 2,
        kind: 0,
    }];
    let e = resolve_specifications(&entry, Some(&[1, 2]), SpecPolicy::Exact).unwrap_err();
    assert_eq!(e.code, code::INVALID);
    assert!(
        e.message.contains("Channels (1–4, default 2)"),
        "{}",
        e.message
    );
    assert_eq!(e.current.unwrap()["specifications"][0]["default"], json!(2));

    // Parameter occurrence out of range lists valid occurrences.
    let e = parameter(
        &m.preset.slots[0],
        &ParamRef {
            parameter: None,
            name: Some("Gain".into()),
            occurrence: Some(5),
        },
    )
    .unwrap_err();
    assert!(e.message.contains("1–2"), "{}", e.message);
    assert_eq!(e.current.unwrap()["occurrences"], json!([2, 3]));
}
