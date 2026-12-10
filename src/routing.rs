//! Routing (spec §9): which buses each slot reads and writes, the order of
//! reads and writes on each bus, and two warnings. The buses come from the
//! NT itself (`0x61`, `Slot::buses`); the Bridge only names the parameter
//! that chose each one, and orders them. nt_helper keeps its full routing
//! engine for its graph editor.

use crate::model::{NtModel, Parameter, Slot};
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

/// One bus a slot reads or writes, and the parameter that chooses it when
/// one does (not for the further buses of a multichannel input or output).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Use {
    pub bus: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parameter: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<Mode>,
    /// Read through a CV mapping of the parameter, not a bus parameter.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub mapping: bool,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parameter: Option<u16>,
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
        #[serde(skip_serializing_if = "Option::is_none")]
        parameter: Option<u16>,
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

/// The buses of a mask, up to `max` (bit `i` is bus `i + 1`).
fn buses(mask: u64, max: u16) -> impl Iterator<Item = u16> {
    (1..=max.min(64)).filter(move |b| mask >> (b - 1) & 1 == 1)
}

/// A slot's bus parameters in force, in order: on a page (every parameter
/// when the slot has no pages), not disabled, with their bus.
fn bus_parameters(s: &Slot) -> Vec<(&Parameter, i32)> {
    let shape = &s.shape;
    let on_page =
        |n: u16| shape.pages.is_empty() || shape.pages.iter().any(|p| p.parameters.contains(&n));
    shape
        .parameters
        .iter()
        .filter(|p| p.info.io_flags & (io::INPUT | io::OUTPUT) != 0 && on_page(p.info.number))
        .filter_map(|p| {
            let v = s.values.get(p.info.number as usize)?;
            (!v.disabled).then_some((p, v.raw))
        })
        .collect()
}

/// The parameter among those with flag `kind` (any bus parameter for 0)
/// that is set to `bus`.
fn chooser<'a>(params: &[(&'a Parameter, i32)], kind: u8, bus: u16) -> Option<&'a Parameter> {
    params
        .iter()
        .find(|(p, v)| (kind == 0 || p.info.io_flags & kind != 0) && *v == bus as i32)
        .map(|(p, _)| *p)
}

/// The parameter among those with flag `kind` set to the nearest bus below
/// `bus`: a multichannel input or output that runs on into it.
fn spanned<'a>(params: &[(&'a Parameter, i32)], kind: u8, bus: u16) -> Option<&'a Parameter> {
    params
        .iter()
        .filter(|(p, v)| p.info.io_flags & kind != 0 && *v >= 1 && *v < bus as i32)
        .max_by_key(|(_, v)| *v)
        .map(|(p, _)| *p)
}

/// The buses one slot reads and writes.
pub fn slot_routing(index: usize, s: &Slot, io: &IoLayout) -> SlotRouting {
    let max = max_bus(io);
    let params = bus_parameters(s);
    let used = |bus: u16, p: Option<&Parameter>, mode: Option<Mode>, mapping: bool| Use {
        bus,
        parameter: p.map(|p| p.info.number),
        name: p.map(|p| p.info.name.clone()),
        mode,
        mapping,
    };
    let b = &s.buses;
    let mut reads: Vec<Use> = buses(b.reads, max)
        .map(|bus| {
            let p = chooser(&params, io::INPUT, bus)
                .or_else(|| chooser(&params, 0, bus))
                .or_else(|| spanned(&params, io::INPUT, bus));
            used(bus, p, None, false)
        })
        .collect();
    // A CV mapping's bus, where no signal read already covers it.
    for bus in buses(b.mapped & !b.reads, max) {
        let p = s
            .mappings
            .iter()
            .find(|(_, m)| m.cv.is_some_and(|cv| u16::from(cv.input) == bus))
            .and_then(|(n, _)| s.shape.parameters.get(*n as usize));
        reads.push(used(bus, p, None, true));
    }
    reads.sort_by_key(|u| u.bus);
    let writes = buses(b.writes, max)
        .map(|bus| {
            // An output set to it; an input processed in place; or an
            // output whose channels run on into it.
            let p = chooser(&params, io::OUTPUT, bus)
                .or_else(|| chooser(&params, io::INPUT, bus))
                .or_else(|| spanned(&params, io::OUTPUT, bus));
            let mode = if b.replaces >> (bus - 1) & 1 == 1 {
                Mode::Replace
            } else {
                Mode::Add
            };
            used(bus, p, Some(mode), false)
        })
        .collect();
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
