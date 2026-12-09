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

/// Insert effects: no output parameter; each input but a sidechain is
/// processed in place, replacing its bus.
const INSERT: &[&str] = &["satu", "comp", "nsgt"];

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

/// The highest bus number; above it, bus parameters name other things
/// (Multi-Switch macros).
pub fn max_bus(io: &IoLayout) -> u16 {
    io.inputs as u16 + io.outputs as u16 + io.aux as u16
}

fn bus_name(model: &NtModel, io: &IoLayout, bus: u16) -> String {
    model
        .preset
        .bus_names
        .get((bus as usize).wrapping_sub(1))
        .cloned()
        .unwrap_or_else(|| default_bus_name(io, bus))
}

/// The value of a parameter that is in force: on a page (when the slot has
/// pages) and not disabled.
fn active(s: &Slot, on_page: &Option<BTreeSet<u16>>, n: u16) -> Option<i32> {
    if on_page.as_ref().is_some_and(|on| !on.contains(&n)) {
        return None;
    }
    s.values
        .get(n as usize)
        .filter(|v| !v.disabled)
        .map(|v| v.raw)
}

fn page_of(s: &Slot, n: u16) -> Option<&crate::protocol::Page> {
    s.shape.pages.iter().find(|p| p.parameters.contains(&n))
}

fn is_input(flags: u8) -> bool {
    flags & io::INPUT != 0 && flags & io::OUTPUT == 0
}

/// How many consecutive buses an output covers: two when it is a send
/// whose "Width" (same channel prefix, same Send page) is set to Stereo.
fn width(s: &Slot, on_page: &Option<BTreeSet<u16>>, n: u16) -> u16 {
    let Some(page) = page_of(s, n).filter(|p| p.name.starts_with("Send")) else {
        return 1;
    };
    let name = &s.shape.parameters[n as usize].info.name;
    let stereo = page.parameters.iter().any(|&w| {
        let Some(p) = s.shape.parameters.get(w as usize) else {
            return false;
        };
        role(&p.info.name) == "Width"
            && prefix(&p.info.name) == prefix(name)
            && active(s, on_page, w)
                .and_then(|v| usize::try_from(v).ok())
                .and_then(|v| p.enums.get(v))
                .is_some_and(|e| e.trim() == "Stereo")
    });
    if stereo { 2 } else { 1 }
}

/// The bus an in-place output set to None replaces: the active input with
/// its channel prefix, preferring one on its own page.
fn in_place_source(s: &Slot, on_page: &Option<BTreeSet<u16>>, n: u16) -> Option<i32> {
    let name = &s.shape.parameters[n as usize].info.name;
    let page = page_of(s, n);
    let candidates: Vec<(u16, i32)> = s
        .shape
        .parameters
        .iter()
        .filter(|q| is_input(q.info.io_flags) && prefix(&q.info.name) == prefix(name))
        .filter_map(|q| Some((q.info.number, active(s, on_page, q.info.number)?)))
        .filter(|(_, bus)| *bus > 0)
        .collect();
    candidates
        .iter()
        .find(|(q, _)| page.is_some_and(|p| p.parameters.contains(q)))
        .or(candidates.first())
        .map(|(_, bus)| *bus)
}

/// The buses one slot reads and writes.
pub fn slot_routing(index: usize, s: &Slot, io: &IoLayout) -> SlotRouting {
    let shape = &s.shape;
    let guid = s.guid.as_str();
    let (mut reads, mut writes) = (Vec::new(), Vec::new());
    let max = max_bus(io) as i32;
    if !NO_ROUTING.contains(&guid) {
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
        for p in &shape.parameters {
            let n = p.info.number;
            let quirk = INPUT_QUIRKS
                .iter()
                .any(|(g, name)| *g == guid && *name == role(&p.info.name));
            let flags = p.info.io_flags;
            let output = flags & io::OUTPUT != 0 && !quirk;
            let input = (flags & io::INPUT != 0 || quirk) && !output;
            if !input && !output {
                continue;
            }
            let Some(mut bus) = active(s, &on_page, n) else {
                continue;
            };
            let mut mode = None;
            if output {
                let governed = mode_of.get(&n).and_then(|m| active(s, &on_page, *m));
                mode = Some(match governed {
                    Some(1) => Mode::Replace,
                    Some(_) => Mode::Add,
                    None if ALWAYS_REPLACE.contains(&guid) => Mode::Replace,
                    None => Mode::Add,
                });
                if bus == 0 && IN_PLACE.contains(&guid) {
                    // None: the result replaces the input it came from.
                    bus = in_place_source(s, &on_page, n).unwrap_or(0);
                    mode = Some(Mode::Replace);
                }
            }
            // 0 is none; above the last bus are macros and the like.
            if !(1..=max).contains(&bus) {
                continue;
            }
            let width = if output { width(s, &on_page, n) } else { 1 };
            for b in (bus..bus + width as i32).filter(|b| *b <= max) {
                let u = Use {
                    bus: b as u16,
                    parameter: n,
                    name: p.info.name.clone(),
                    mode,
                };
                if output {
                    writes.push(u);
                } else {
                    let sidechain = p.info.name.to_lowercase().contains("sidechain");
                    if INSERT.contains(&guid) && !sidechain {
                        writes.push(Use {
                            mode: Some(Mode::Replace),
                            ..u.clone()
                        });
                    }
                    reads.push(u);
                }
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
        .map(|(i, s)| slot_routing(i, s, &io))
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
/// "routing changed" side effect of an edit. `moved` gives each old slot's
/// new position (None when it was removed), so slots are compared by
/// identity: a move that leaves every bus in order changes nothing, and two
/// alike slots swapping places does.
pub fn changed(before: &Routing, after: &Routing, moved: &[Option<usize>]) -> Vec<BusChange> {
    let flows = |r: &Routing| -> BTreeMap<u16, Vec<Step>> {
        r.buses.iter().map(|b| (b.bus, b.steps.clone())).collect()
    };
    let (a, b) = (flows(before), flows(after));
    let buses: BTreeSet<u16> = a.keys().chain(b.keys()).copied().collect();
    buses
        .into_iter()
        .filter_map(|bus| {
            let x = a.get(&bus).cloned().unwrap_or_default();
            let y = b.get(&bus).cloned().unwrap_or_default();
            let renumbered: Vec<_> = x
                .iter()
                .map(|st| {
                    let slot = moved.get(st.slot).copied().flatten();
                    (slot, st.access, st.parameter)
                })
                .collect();
            let now: Vec<_> = y
                .iter()
                .map(|st| (Some(st.slot), st.access, st.parameter))
                .collect();
            (renumbered != now).then_some(BusChange {
                bus,
                before: x,
                after: y,
            })
        })
        .collect()
}

/// Where each of `len` slots ends up after an edit: the slot renumbering a
/// structural edit makes, for `changed`.
pub fn renumbering(len: usize, edit: &crate::edit::Edit) -> Vec<Option<usize>> {
    use crate::edit::Edit;
    let mut order: Vec<Option<usize>> = (0..len).map(Some).collect();
    match *edit {
        Edit::AddAlgorithm { position, .. } => {
            let at = position.unwrap_or(len).min(len);
            order.insert(at, None);
        }
        Edit::RemoveAlgorithm { slot } if slot < len => {
            order.remove(slot);
        }
        Edit::MoveAlgorithm { slot, to } if slot < len && to < len => {
            let s = order.remove(slot);
            order.insert(to, s);
        }
        _ => {}
    }
    // `order` lists, by new position, the old slot there; invert it.
    let mut moved = vec![None; len];
    for (new, old) in order.into_iter().enumerate() {
        if let Some(old) = old {
            moved[old] = Some(new);
        }
    }
    moved
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BusChange {
    pub bus: u16,
    pub before: Vec<Step>,
    pub after: Vec<Step>,
}

#[cfg(test)]
mod tests;
