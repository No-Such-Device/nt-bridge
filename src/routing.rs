//! Routing (spec §9): which buses each slot reads and writes, the order of
//! reads and writes on each bus, and two warnings. Derived from the NT model
//! on demand; nt_helper keeps its full routing engine.

use crate::model::{NtModel, Slot};
use crate::protocol::{IoLayout, io};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// How an output puts its signal on a bus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    Add,
    Replace,
}

/// One bus a slot reads or writes, and the parameter that chooses it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Use {
    pub bus: u16,
    pub parameter: u16,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<Mode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SlotRouting {
    pub slot: usize,
    pub name: String,
    pub reads: Vec<Use>,
    pub writes: Vec<Use>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BusKind {
    Input,
    Output,
    Aux,
}

/// One read or write of a bus, in processing order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Step {
    pub slot: usize,
    /// `read`, `add` or `replace`.
    pub access: &'static str,
    pub parameter: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BusFlow {
    pub bus: u16,
    pub name: String,
    pub kind: BusKind,
    pub steps: Vec<Step>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Warning {
    /// A slot reads a bus that is not an input and that no earlier slot
    /// writes: it reads silence (or last cycle's leftovers).
    ReadBeforeWrite {
        slot: usize,
        bus: u16,
        parameter: u16,
    },
    /// A replace overwrites what an earlier slot wrote before anything read
    /// it: that signal is lost.
    LostWrite {
        bus: u16,
        /// The slot whose write is lost.
        slot: usize,
        /// The slot that replaces it.
        by: usize,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Routing {
    pub slots: Vec<SlotRouting>,
    /// Buses that something reads or writes, lowest first.
    pub buses: Vec<BusFlow>,
    pub warnings: Vec<Warning>,
}

/// Firmware ioFlags bugs: parameters that are bus inputs though their flags
/// do not say so (spec §9). Algorithm guid, parameter name without its
/// channel prefix ("1:").
const INPUT_QUIRKS: &[(&str, &str)] = &[
    ("logi", "Input X"),
    ("logi", "Input Y"),
    ("musw", "In control source"),
    ("musw", "Out control source"),
    ("musw", "Reset source"),
];

/// Algorithms whose outputs, when set to None, replace their input's bus
/// (the input with the same channel prefix).
const IN_PLACE: &[&str] = &["attn", "absv", "vcam", "enfo", "slew", "debo", "eqpa"];

/// Algorithms whose outputs always replace when no mode parameter governs them.
const ALWAYS_REPLACE: &[&str] = &["quan", "cali"];

/// Algorithms with no bus parameters to speak of.
const NO_ROUTING: &[&str] = &["note"];

/// A parameter name without its channel prefix: "1:Input" → "Input".
fn role(name: &str) -> &str {
    name.rsplit_once(':').map_or(name, |(_, r)| r)
}

fn prefix(name: &str) -> &str {
    name.rsplit_once(':').map_or("", |(p, _)| p)
}

/// The I/O layout, or the standard one of fw 1.15+.
pub fn layout(model: &NtModel) -> IoLayout {
    model.info.io.unwrap_or(IoLayout {
        inputs: 12,
        outputs: 8,
        aux: 44,
    })
}

pub fn bus_kind(io: &IoLayout, bus: u16) -> BusKind {
    let (i, o) = (io.inputs as u16, io.outputs as u16);
    if bus <= i {
        BusKind::Input
    } else if bus <= i + o {
        BusKind::Output
    } else {
        BusKind::Aux
    }
}

/// The name a bus has when nobody renamed it.
pub fn default_bus_name(io: &IoLayout, bus: u16) -> String {
    let (i, o) = (io.inputs as u16, io.outputs as u16);
    match bus_kind(io, bus) {
        BusKind::Input => format!("Input {bus}"),
        BusKind::Output => format!("Output {}", bus - i),
        BusKind::Aux => format!("Aux {}", bus - i - o),
    }
}

fn bus_name(model: &NtModel, io: &IoLayout, bus: u16) -> String {
    model
        .preset
        .bus_names
        .get(bus as usize - 1)
        .cloned()
        .unwrap_or_else(|| default_bus_name(io, bus))
}

/// How many consecutive buses a bus parameter covers: two when a "Width"
/// on its page is set to Stereo (a mixer's send), else one.
fn width(s: &Slot, n: u16) -> u16 {
    let Some(page) = s.shape.pages.iter().find(|p| p.parameters.contains(&n)) else {
        return 1;
    };
    let stereo = page.parameters.iter().any(|&w| {
        let Some(p) = s.shape.parameters.get(w as usize) else {
            return false;
        };
        role(&p.info.name) == "Width"
            && s.values
                .get(w as usize)
                .and_then(|v| p.enums.get(v.raw as usize))
                .is_some_and(|e| e == "Stereo")
    });
    if stereo { 2 } else { 1 }
}

/// The buses one slot reads and writes.
pub fn slot_routing(index: usize, s: &Slot) -> SlotRouting {
    let shape = &s.shape;
    let (mut reads, mut writes) = (Vec::new(), Vec::new());
    if NO_ROUTING.contains(&s.guid.as_str()) {
        return SlotRouting {
            slot: index,
            name: s.name.clone(),
            reads,
            writes,
        };
    }
    // Every parameter counts when the slot has no pages.
    let on_page: Option<BTreeSet<u16>> = (!shape.pages.is_empty()).then(|| {
        shape
            .pages
            .iter()
            .flat_map(|p| p.parameters.iter().copied())
            .collect()
    });
    // Output parameter → its mode parameter.
    let mode_of: BTreeMap<u16, u16> = shape
        .output_mode_links
        .iter()
        .flat_map(|(m, outs)| outs.iter().map(move |o| (*o, *m)))
        .collect();
    let value = |n: u16| s.values.get(n as usize).map(|v| v.raw);
    let in_place = IN_PLACE.contains(&s.guid.as_str());
    for p in &shape.parameters {
        let n = p.info.number;
        if on_page.as_ref().is_some_and(|on| !on.contains(&n)) {
            continue;
        }
        let quirk = INPUT_QUIRKS
            .iter()
            .any(|(g, name)| *g == s.guid && *name == role(&p.info.name));
        let flags = p.info.io_flags;
        let output = flags & io::OUTPUT != 0 && !quirk;
        let input = (flags & io::INPUT != 0 || quirk) && !output;
        if !input && !output {
            continue;
        }
        let Some(mut bus) = value(n) else { continue };
        let mut mode = None;
        if output {
            let governed = mode_of.get(&n).and_then(|m| value(*m));
            mode = Some(match governed {
                Some(1) => Mode::Replace,
                Some(_) => Mode::Add,
                None if ALWAYS_REPLACE.contains(&s.guid.as_str()) => Mode::Replace,
                None => Mode::Add,
            });
            if bus <= 0 && in_place {
                // None: the result replaces the input it came from.
                let source = shape.parameters.iter().find(|q| {
                    q.info.io_flags & io::INPUT != 0
                        && q.info.io_flags & io::OUTPUT == 0
                        && prefix(&q.info.name) == prefix(&p.info.name)
                });
                bus = source.and_then(|q| value(q.info.number)).unwrap_or(0);
                mode = Some(Mode::Replace);
            }
        }
        if bus <= 0 {
            continue;
        }
        for k in 0..width(s, n) {
            let u = Use {
                bus: bus as u16 + k,
                parameter: n,
                name: p.info.name.clone(),
                mode,
            };
            if output {
                writes.push(u)
            } else {
                reads.push(u)
            }
        }
    }
    SlotRouting {
        slot: index,
        name: s.name.clone(),
        reads,
        writes,
    }
}

/// The routing of the whole preset.
pub fn derive(model: &NtModel) -> Routing {
    let io = layout(model);
    let slots: Vec<SlotRouting> = model
        .preset
        .slots
        .iter()
        .enumerate()
        .map(|(i, s)| slot_routing(i, s))
        .collect();
    let mut steps: BTreeMap<u16, Vec<Step>> = BTreeMap::new();
    let mut warnings = Vec::new();
    // Per bus: the slots whose writes nothing has read yet.
    let mut unread: BTreeMap<u16, Vec<usize>> = BTreeMap::new();
    let mut written: BTreeSet<u16> = BTreeSet::new();
    for r in &slots {
        // A slot reads its inputs before it writes its outputs.
        for u in &r.reads {
            steps.entry(u.bus).or_default().push(Step {
                slot: r.slot,
                access: "read",
                parameter: u.parameter,
            });
            unread.remove(&u.bus);
            if bus_kind(&io, u.bus) != BusKind::Input && !written.contains(&u.bus) {
                warnings.push(Warning::ReadBeforeWrite {
                    slot: r.slot,
                    bus: u.bus,
                    parameter: u.parameter,
                });
            }
        }
        for u in &r.writes {
            let replace = u.mode == Some(Mode::Replace);
            steps.entry(u.bus).or_default().push(Step {
                slot: r.slot,
                access: if replace { "replace" } else { "add" },
                parameter: u.parameter,
            });
            let pending = unread.entry(u.bus).or_default();
            if replace {
                for &lost in pending.iter().filter(|s| **s != r.slot) {
                    warnings.push(Warning::LostWrite {
                        bus: u.bus,
                        slot: lost,
                        by: r.slot,
                    });
                }
                pending.clear();
            }
            if !pending.contains(&r.slot) {
                pending.push(r.slot);
            }
            written.insert(u.bus);
        }
    }
    let buses = steps
        .into_iter()
        .map(|(bus, steps)| BusFlow {
            bus,
            name: bus_name(model, &io, bus),
            kind: bus_kind(&io, bus),
            steps,
        })
        .collect();
    Routing {
        slots,
        buses,
        warnings,
    }
}

/// Buses whose reads and writes differ between two derivations: the
/// "routing changed" side effect of an edit. Slots are compared by name and
/// parameter, so a move that leaves every bus's order alone changes nothing.
pub fn changed(before: &Routing, after: &Routing) -> Vec<BusChange> {
    let flows = |r: &Routing| -> BTreeMap<u16, Vec<Step>> {
        r.buses.iter().map(|b| (b.bus, b.steps.clone())).collect()
    };
    let key = |r: &Routing, steps: &[Step]| -> Vec<(String, &'static str, u16)> {
        steps
            .iter()
            .map(|st| {
                let name = r.slots.get(st.slot).map(|s| s.name.clone());
                (name.unwrap_or_default(), st.access, st.parameter)
            })
            .collect()
    };
    let (a, b) = (flows(before), flows(after));
    let buses: BTreeSet<u16> = a.keys().chain(b.keys()).copied().collect();
    buses
        .into_iter()
        .filter_map(|bus| {
            let x = a.get(&bus).cloned().unwrap_or_default();
            let y = b.get(&bus).cloned().unwrap_or_default();
            (key(before, &x) != key(after, &y)).then_some(BusChange {
                bus,
                before: x,
                after: y,
            })
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BusChange {
    pub bus: u16,
    pub before: Vec<Step>,
    pub after: Vec<Step>,
}

#[cfg(test)]
mod tests;
