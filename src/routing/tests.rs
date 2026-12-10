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
        buses: Default::default(),
    }
    .reported()
}

trait Reported {
    /// With the bus use the NT reports for plain parameters: active inputs
    /// read, active outputs write, replacing where their mode says so.
    fn reported(self) -> Self;
}

impl Reported for Slot {
    fn reported(mut self) -> Slot {
        let mut b = crate::protocol::BusUse::default();
        let on_page = |n: u16| {
            self.shape.pages.is_empty()
                || self.shape.pages.iter().any(|p| p.parameters.contains(&n))
        };
        for p in &self.shape.parameters {
            let n = p.info.number;
            let v = &self.values[n as usize];
            if v.disabled || !on_page(n) || !(1..=64).contains(&v.raw) {
                continue;
            }
            let bit = 1u64 << (v.raw - 1);
            if p.info.io_flags & OUT != 0 {
                b.writes |= bit;
                let replace = self
                    .shape
                    .output_mode_links
                    .iter()
                    .any(|(m, outs)| outs.contains(&n) && self.values[*m as usize].raw == 1);
                if replace {
                    b.replaces |= bit;
                }
            } else if p.info.io_flags & IN != 0 {
                b.reads |= bit;
            }
        }
        self.buses = b;
        self
    }
}

/// Bit set of buses.
fn mask(buses: &[u16]) -> u64 {
    buses.iter().fold(0, |m, b| m | 1 << (b - 1))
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
            parameter: Some(0),
            name: Some("Output".into()),
            mode: Some(Mode::Replace),
            mapping: false,
        }]
    );
    assert_eq!(r.slots[1].reads[0].bus, 21);
    assert_eq!(r.slots[1].reads[0].parameter, Some(0));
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
fn routing_is_what_the_nt_reports_whatever_the_parameters_say() {
    // A parameter flagged as an output that the NT reads (a firmware flag
    // bug), and one with no flags at all that it reads too.
    let mut s = slot(
        "logi",
        &[("Input X", OUT, 3), ("Input Y", 0, 4), ("Output", OUT, 21)],
        &[],
        &[],
    );
    s.buses = crate::protocol::BusUse {
        reads: mask(&[3, 4]),
        writes: mask(&[21]),
        ..Default::default()
    };
    let r = derive(&model(vec![s]));
    let reads: Vec<_> = r.slots[0]
        .reads
        .iter()
        .map(|u| (u.bus, u.parameter))
        .collect();
    assert_eq!(reads, vec![(3, Some(0)), (4, None)]);
    assert_eq!(r.slots[0].writes.len(), 1);
    // Nothing reported, nothing routed, whatever the parameters hold.
    let mut quiet = slot("note", &[("Output", OUT, 21)], &[], &[]);
    quiet.buses = Default::default();
    assert!(derive(&model(vec![quiet])).slots[0].writes.is_empty());
}

#[test]
fn further_channels_are_credited_to_the_parameter_they_run_on_from() {
    // DJ Filter at Width 2: Input 1 and Output 1 each cover two buses.
    let mut s = slot(
        "djfi",
        &[("Input", IN, 1), ("Width", 0, 2), ("Output", OUT, 13)],
        &[],
        &[],
    );
    s.buses.reads = mask(&[1, 2]);
    s.buses.writes = mask(&[13, 14]);
    let r = derive(&model(vec![s]));
    let reads: Vec<_> = r.slots[0]
        .reads
        .iter()
        .map(|u| (u.bus, u.parameter))
        .collect();
    assert_eq!(reads, vec![(1, Some(0)), (2, Some(0))]);
    let writes: Vec<_> = r.slots[0]
        .writes
        .iter()
        .map(|u| (u.bus, u.parameter))
        .collect();
    assert_eq!(writes, vec![(13, Some(2)), (14, Some(2))]);
}

#[test]
fn a_write_in_place_is_credited_to_its_input() {
    // Attenuverter with its output at None: it replaces its input's bus.
    let mut s = slot("attn", &[("Input", IN, 5), ("Output", OUT, 0)], &[], &[]);
    s.buses.writes = mask(&[5]);
    s.buses.replaces = mask(&[5]);
    let r = derive(&model(vec![s]));
    let w = &r.slots[0].writes[0];
    assert_eq!(
        (w.bus, w.parameter, w.mode),
        (5, Some(0), Some(Mode::Replace))
    );
}

#[test]
fn a_cv_mapping_read_is_credited_to_the_mapped_parameter() {
    let mut s = slot("vca", &[("Gain", 0, 50), ("Output", OUT, 13)], &[], &[]);
    let mut raw = vec![0u8; 25];
    raw[0] = 22;
    s.mappings.insert(
        0,
        crate::protocol::Mapping {
            version: 5,
            raw,
            cv: Some(crate::protocol::CvMapping {
                source: 0,
                input: 22,
                unipolar: false,
                gate: false,
                volts: 5,
                delta: 0,
            }),
            midi: None,
            i2c: None,
        },
    );
    s.buses.mapped = mask(&[22]);
    let r = derive(&model(vec![s]));
    let u = &r.slots[0].reads[0];
    assert_eq!(
        (u.bus, u.parameter, u.name.as_deref(), u.mapping),
        (22, Some(0), Some("Gain"), true)
    );
    assert_eq!(
        r.warnings,
        vec![Warning::ReadBeforeWrite {
            slot: 0,
            bus: 22,
            parameter: Some(0)
        }],
        "nothing writes Aux 2"
    );
}

#[test]
fn disabled_and_hidden_parameters_are_not_credited() {
    let mut s = slot(
        "clck",
        &[
            ("Clock input", IN, 1),
            ("Hidden", IN, 1),
            ("Output", OUT, 21),
        ],
        &[],
        &[1],
    );
    s.values[0].disabled = true;
    s.buses.reads = mask(&[1]);
    let r = derive(&model(vec![s]));
    assert_eq!(r.slots[0].reads[0].parameter, None);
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
            parameter: Some(0)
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
