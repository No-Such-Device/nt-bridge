use super::*;
use crate::edit::Edit;
use crate::model::{AlgorithmShape, NtInfo, Parameter, Preset};
use crate::protocol::{Page, ParamInfo, Value};
use std::sync::Arc;

const IN: u8 = io::INPUT;
const OUT: u8 = io::OUTPUT;
const MODE: u8 = io::OUTPUT_MODE;

/// A slot with parameters (name, io flags, value); all on one page unless
/// `hidden` names them.
fn slot(name: &str, params: &[(&str, u8, i32)], links: &[(u16, &[u16])], hidden: &[u16]) -> Slot {
    let parameters = params
        .iter()
        .enumerate()
        .map(|(i, (n, flags, _))| Parameter {
            info: ParamInfo {
                number: i as u16,
                name: (*n).into(),
                min: 0,
                max: 64,
                default: 0,
                unit: 1,
                power_of_ten: 0,
                io_flags: *flags,
            },
            enums: vec![],
        })
        .collect();
    Slot {
        guid: name.into(),
        name: name.into(),
        specifications: vec![],
        style: None,
        shape: Arc::new(AlgorithmShape {
            parameters,
            pages: vec![Page {
                name: "Routing".into(),
                parameters: (0..params.len() as u16)
                    .filter(|n| !hidden.contains(n))
                    .collect(),
            }],
            output_mode_links: links.iter().map(|(m, o)| (*m, o.to_vec())).collect(),
        }),
        values: params
            .iter()
            .map(|(_, _, v)| Value {
                raw: *v,
                disabled: false,
            })
            .collect(),
        value_strings: BTreeMap::new(),
        mappings: BTreeMap::new(),
    }
}

fn model(slots: Vec<Slot>) -> NtModel {
    let io = IoLayout {
        inputs: 12,
        outputs: 8,
        aux: 44,
    };
    NtModel {
        settings: vec![],
        info: NtInfo {
            name: "nt".into(),
            identity: "x".into(),
            sysex_id: 0,
            firmware: "1.21".into(),
            io: Some(io),
        },
        unit_strings: vec![],
        library: vec![],
        preset: Preset {
            name: "P".into(),
            bus_names: (1..=64).map(|b| default_bus_name(&io, b)).collect(),
            slots,
            perf_items: vec![],
        },
        revision: 0,
    }
}

/// An oscillator writing `out` with mode `mode` (0 add, 1 replace).
fn osc(name: &str, out: i32, mode: i32) -> Slot {
    slot(
        name,
        &[("Output", OUT, out), ("Output mode", MODE, mode)],
        &[(1, &[0])],
        &[],
    )
}

fn vca(name: &str, input: i32, out: i32, mode: i32) -> Slot {
    slot(
        name,
        &[
            ("Input", IN, input),
            ("Output", OUT, out),
            ("Output mode", MODE, mode),
        ],
        &[(2, &[1])],
        &[],
    )
}

#[test]
fn slots_read_and_write_buses_with_add_or_replace() {
    let m = model(vec![osc("Osc", 21, 1), vca("VCA", 21, 13, 0)]);
    let r = derive(&m);
    assert_eq!(r.slots[0].reads, vec![]);
    assert_eq!(
        r.slots[0].writes,
        vec![Use {
            bus: 21,
            parameter: 0,
            name: "Output".into(),
            mode: Some(Mode::Replace)
        }]
    );
    assert_eq!(r.slots[1].reads[0].bus, 21);
    assert_eq!(r.slots[1].writes[0].mode, Some(Mode::Add));
    let aux1 = &r.buses[1];
    assert_eq!(
        (aux1.bus, aux1.name.as_str(), aux1.kind),
        (21, "Aux 1", BusKind::Aux)
    );
    let steps: Vec<_> = aux1.steps.iter().map(|s| (s.slot, s.access)).collect();
    assert_eq!(steps, vec![(0, "replace"), (1, "read")]);
    assert_eq!(r.buses[0].bus, 13);
    assert_eq!(r.buses[0].kind, BusKind::Output);
    assert!(r.warnings.is_empty(), "{:?}", r.warnings);
}

#[test]
fn bus_zero_hidden_parameters_and_plain_parameters_are_not_routing() {
    let s = slot(
        "X",
        &[
            ("Input", IN, 0),
            ("Hidden in", IN, 5),
            ("Gain", 0, 7),
            ("Output", OUT, 14),
        ],
        &[],
        &[1],
    );
    let r = derive(&model(vec![s]));
    assert!(r.slots[0].reads.is_empty());
    assert_eq!(r.slots[0].writes.len(), 1);
    assert_eq!(
        r.slots[0].writes[0].mode,
        Some(Mode::Add),
        "an output no mode governs adds"
    );
}

#[test]
fn quirk_parameters_are_inputs() {
    let s = slot(
        "logi",
        &[("Input X", OUT, 3), ("Input Y", 0, 4), ("Output", OUT, 21)],
        &[],
        &[],
    );
    let r = derive(&model(vec![s]));
    let reads: Vec<u16> = r.slots[0].reads.iter().map(|u| u.bus).collect();
    assert_eq!(reads, vec![3, 4]);
    assert_eq!(r.slots[0].writes.len(), 1);
}

#[test]
fn reading_an_unwritten_non_input_bus_warns() {
    let m = model(vec![
        vca("VCA", 22, 13, 0),
        osc("Osc", 22, 0),
        vca("Late", 3, 14, 0),
    ]);
    let r = derive(&m);
    assert_eq!(
        r.warnings,
        vec![Warning::ReadBeforeWrite {
            slot: 0,
            bus: 22,
            parameter: 0
        }],
        "inputs are always there"
    );
}

#[test]
fn a_replace_over_an_unread_write_warns() {
    let m = model(vec![
        osc("A", 21, 0),
        osc("B", 21, 0),
        osc("C", 21, 1),
        vca("D", 21, 13, 0),
        osc("E", 21, 1),
    ]);
    let r = derive(&m);
    assert_eq!(
        r.warnings,
        vec![
            Warning::LostWrite {
                bus: 21,
                slot: 0,
                by: 2
            },
            Warning::LostWrite {
                bus: 21,
                slot: 1,
                by: 2
            },
        ],
        "E replaces after D read C: nothing lost"
    );
}

#[test]
fn a_move_that_keeps_every_bus_in_order_changes_no_routing() {
    let a = model(vec![osc("A", 21, 1), vca("B", 21, 13, 0), osc("C", 22, 1)]);
    let b = model(vec![osc("C", 22, 1), osc("A", 21, 1), vca("B", 21, 13, 0)]);
    let up = renumbering(3, &Edit::MoveAlgorithm { slot: 2, to: 0 });
    assert_eq!(up, vec![Some(1), Some(2), Some(0)]);
    assert!(changed(&derive(&a), &derive(&b), &up).is_empty());
    let c = model(vec![vca("B", 21, 13, 0), osc("A", 21, 1), osc("C", 22, 1)]);
    let swap = renumbering(3, &Edit::MoveAlgorithm { slot: 1, to: 0 });
    let ch = changed(&derive(&a), &derive(&c), &swap);
    assert_eq!(ch.len(), 1);
    assert_eq!(ch[0].bus, 21);
    let after: Vec<_> = ch[0].after.iter().map(|s| (s.slot, s.access)).collect();
    assert_eq!(after, vec![(0, "read"), (1, "replace")]);
}

#[test]
fn bus_names_and_kinds() {
    let io = IoLayout {
        inputs: 12,
        outputs: 8,
        aux: 44,
    };
    assert_eq!(default_bus_name(&io, 1), "Input 1");
    assert_eq!(default_bus_name(&io, 13), "Output 1");
    assert_eq!(default_bus_name(&io, 20), "Output 8");
    assert_eq!(default_bus_name(&io, 21), "Aux 1");
    assert_eq!(default_bus_name(&io, 64), "Aux 44");
    let mut m = model(vec![osc("A", 21, 1)]);
    m.preset.bus_names[20] = "Kick".into();
    assert_eq!(derive(&m).buses[0].name, "Kick");
}

#[test]
fn quirks_ignore_the_channel_prefix() {
    let s = slot("musw", &[("2:Reset source", 0, 5)], &[], &[]);
    assert_eq!(derive(&model(vec![s])).slots[0].reads[0].bus, 5);
}

#[test]
fn a_stereo_send_writes_two_buses() {
    let mut s = slot(
        "mix2",
        &[
            ("Left output", OUT, 19),
            ("1:Destination", OUT, 27),
            ("1:Width", 0, 1),
        ],
        &[],
        &[],
    );
    let mut shape = (*s.shape).clone();
    shape.pages = vec![
        Page {
            name: "Common".into(),
            parameters: vec![0],
        },
        Page {
            name: "Send 1".into(),
            parameters: vec![1, 2],
        },
    ];
    shape.parameters[2].enums = vec!["Mono".into(), "Stereo".into()];
    s.shape = Arc::new(shape);
    let r = derive(&model(vec![s.clone()]));
    let w: Vec<u16> = r.slots[0].writes.iter().map(|u| u.bus).collect();
    assert_eq!(
        w,
        vec![19, 27, 28],
        "the main output is not on the send's page"
    );
    s.values[2].raw = 0;
    let r = derive(&model(vec![s]));
    assert_eq!(r.slots[0].writes.len(), 2, "mono");
}

#[test]
fn an_in_place_algorithm_with_no_output_replaces_its_input() {
    let s = slot(
        "attn",
        &[
            ("1:Input", IN, 29),
            ("1:Output", OUT, 0),
            ("1:Output mode", MODE, 0),
            ("2:Input", IN, 3),
            ("2:Output", OUT, 30),
            ("2:Output mode", MODE, 0),
        ],
        &[(2, &[1]), (5, &[4])],
        &[],
    );
    let r = derive(&model(vec![osc("A", 29, 1), s]));
    let w: Vec<_> = r.slots[1].writes.iter().map(|u| (u.bus, u.mode)).collect();
    assert_eq!(w, vec![(29, Some(Mode::Replace)), (30, Some(Mode::Add))]);
    assert!(r.warnings.is_empty(), "it read the bus before replacing it");
}

#[test]
fn quantizers_replace_without_a_mode_parameter() {
    let s = slot("quan", &[("Input", IN, 21), ("Output", OUT, 22)], &[], &[]);
    let r = derive(&model(vec![s]));
    assert_eq!(r.slots[0].writes[0].mode, Some(Mode::Replace));
}

fn with_pages(mut s: Slot, pages: &[(&str, &[u16])]) -> Slot {
    let mut shape = (*s.shape).clone();
    shape.pages = pages
        .iter()
        .map(|(n, p)| Page {
            name: (*n).into(),
            parameters: p.to_vec(),
        })
        .collect();
    s.shape = Arc::new(shape);
    s
}

fn stereo_enum(mut s: Slot, n: usize, names: &[&str]) -> Slot {
    let mut shape = (*s.shape).clone();
    shape.parameters[n].enums = names.iter().map(|e| (*e).into()).collect();
    s.shape = Arc::new(shape);
    s
}

#[test]
fn disabled_bus_parameters_are_not_routing() {
    let mut s = slot(
        "clck",
        &[("Clock input", IN, 1), ("Output", OUT, 21)],
        &[],
        &[],
    );
    s.values[0].disabled = true;
    let r = derive(&model(vec![s]));
    assert!(r.slots[0].reads.is_empty(), "the internal source is in use");
    assert_eq!(r.slots[0].writes.len(), 1);
}

#[test]
fn values_beyond_the_last_bus_are_not_buses() {
    let s = slot(
        "musw",
        &[("In control source", 0, 65), ("Reset source", 0, 70000)],
        &[],
        &[],
    );
    let r = derive(&model(vec![s]));
    assert!(r.slots[0].reads.is_empty(), "macros, and nonsense");
    assert!(r.warnings.is_empty());
}

fn mixer(dest: i32, width: i32, width2: i32, padded: bool) -> Slot {
    let s = slot(
        "mix2",
        &[
            ("Left output", OUT, 19),
            ("1:Destination", OUT, dest),
            ("1:Width", 0, width),
            ("2:Destination", OUT, 40),
            ("2:Width", 0, width2),
            ("1:Input left", IN, 5),
        ],
        &[],
        &[],
    );
    // The NT may pad enum strings with spaces.
    let names: &[&str] = if padded {
        &["Mono  ", "Stereo  "]
    } else {
        &["Mono", "Stereo"]
    };
    let s = stereo_enum(stereo_enum(s, 2, names), 4, names);
    with_pages(
        s,
        &[
            ("Common", &[0]),
            ("Send 1", &[1, 2, 3, 4]),
            ("Channel 1", &[5]),
        ],
    )
}

#[test]
fn a_stereo_send_covers_two_buses_and_only_its_own() {
    let w = |s: Slot| -> Vec<u16> {
        derive(&model(vec![s])).slots[0]
            .writes
            .iter()
            .map(|u| u.bus)
            .collect()
    };
    assert_eq!(
        w(mixer(27, 1, 0, false)),
        vec![19, 27, 28, 40],
        "send 2 is mono"
    );
    assert_eq!(
        w(mixer(27, 1, 0, true)),
        vec![19, 27, 28, 40],
        "padded enum text"
    );
    assert_eq!(w(mixer(64, 1, 0, false)), vec![19, 64, 40], "no bus 65");
    let r = derive(&model(vec![mixer(27, 1, 1, false)]));
    assert_eq!(r.slots[0].reads.len(), 1, "an input is never widened");
}

#[test]
fn in_place_takes_an_active_input_on_its_own_page() {
    // A common CV input with no prefix, and the channel's own input.
    let s = slot(
        "vcam",
        &[
            ("Input", IN, 5),
            ("Hidden input", IN, 9),
            ("Input", IN, 0),
            ("Input", IN, 3),
            ("Output", OUT, 0),
        ],
        &[],
        &[],
    );
    let s = with_pages(s, &[("Common", &[0]), ("Channel 1", &[2, 3, 4])]);
    let r = derive(&model(vec![s]));
    let w: Vec<_> = r.slots[0].writes.iter().map(|u| (u.bus, u.mode)).collect();
    assert_eq!(
        w,
        vec![(3, Some(Mode::Replace))],
        "not the common input, the hidden one or the one set to None"
    );
}

#[test]
fn insert_effects_replace_their_inputs_but_not_a_sidechain() {
    let s = slot(
        "comp",
        &[("Input", IN, 21), ("Sidechain input", IN, 22)],
        &[],
        &[],
    );
    let m = model(vec![osc("A", 21, 1), osc("B", 22, 1), s, osc("C", 21, 1)]);
    let r = derive(&m);
    let w: Vec<_> = r.slots[2].writes.iter().map(|u| (u.bus, u.mode)).collect();
    assert_eq!(w, vec![(21, Some(Mode::Replace))]);
    assert_eq!(
        r.warnings,
        vec![Warning::LostWrite {
            bus: 21,
            slot: 2,
            by: 3
        }],
        "C replaces the compressed signal before anything reads it"
    );
}

#[test]
fn note_has_no_routing_and_cali_replaces() {
    let n = slot("note", &[("Output", OUT, 21)], &[], &[]);
    let c = slot("cali", &[("Input", IN, 1), ("Output", OUT, 13)], &[], &[]);
    let r = derive(&model(vec![n, c]));
    assert!(r.slots[0].writes.is_empty());
    assert_eq!(r.slots[1].writes[0].mode, Some(Mode::Replace));
}

#[test]
fn a_slot_with_no_pages_counts_every_parameter() {
    let s = with_pages(slot("x", &[("Input", IN, 3)], &[], &[]), &[]);
    assert_eq!(derive(&model(vec![s])).slots[0].reads.len(), 1);
}

#[test]
fn alike_slots_swapping_places_change_the_routing() {
    let a = vca("Attenuverter", 21, 21, 1);
    let b = vca("Attenuverter", 21, 21, 1);
    let m = model(vec![osc("Osc", 21, 1), a, b]);
    let swap = renumbering(3, &Edit::MoveAlgorithm { slot: 1, to: 2 });
    assert_eq!(changed(&derive(&m), &derive(&m), &swap).len(), 1);
}

#[test]
fn renumbering_for_add_and_remove() {
    let add = Edit::AddAlgorithm {
        guid: "x".into(),
        specifications: None,
        position: Some(1),
    };
    assert_eq!(renumbering(3, &add), vec![Some(0), Some(2), Some(3)]);
    let end = Edit::AddAlgorithm {
        guid: "x".into(),
        specifications: None,
        position: None,
    };
    assert_eq!(renumbering(2, &end), vec![Some(0), Some(1)]);
    let rm = Edit::RemoveAlgorithm { slot: 1 };
    assert_eq!(renumbering(3, &rm), vec![Some(0), None, Some(1)]);
}
