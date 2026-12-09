//! Layer 3: the NT model (spec §5). State only, built from observations;
//! never sees bytes. Changes between two observations become events.

use crate::protocol::{
    IoLayout, LibraryEntry, Mapping, Page, ParamInfo, PerfItem, Value, VisualStyle,
};
use serde::Serialize;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NtInfo {
    pub name: String,
    pub identity: String,
    pub sysex_id: u8,
    pub firmware: String,
    pub io: Option<IoLayout>,
}

/// The parameter layout of a slot: fixed by firmware, algorithm and
/// specifications.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AlgorithmShape {
    pub parameters: Vec<Parameter>,
    pub pages: Vec<Page>,
    /// Output-mode parameter → the output parameters it governs (`0x55`).
    pub output_mode_links: BTreeMap<u16, Vec<u16>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Parameter {
    #[serde(flatten)]
    pub info: ParamInfo,
    /// For enum parameters (unit 1).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub enums: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Slot {
    pub guid: String,
    pub name: String,
    pub specifications: Vec<i32>,
    pub style: Option<VisualStyle>,
    pub shape: Arc<AlgorithmShape>,
    pub values: Vec<Value>,
    /// Display text of string-valued parameters (`0x50`), by parameter.
    pub value_strings: BTreeMap<u16, String>,
    /// Active mappings, by parameter.
    pub mappings: BTreeMap<u16, Mapping>,
}

impl Slot {
    /// Algorithm guid and specifications: what `expect` checks (spec §5.2).
    pub fn algorithm_key(&self) -> (&str, &[i32]) {
        (&self.guid, &self.specifications)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Preset {
    pub name: String,
    /// Bus 1 first.
    pub bus_names: Vec<String>,
    pub slots: Vec<Slot>,
    /// Used performance page items only.
    pub perf_items: Vec<PerfItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NtModel {
    pub info: NtInfo,
    pub unit_strings: Vec<String>,
    pub library: Vec<LibraryEntry>,
    pub preset: Preset,
    pub revision: u64,
}

// ---------------------------------------------------------------------------
// Events (spec §5.4)

/// What caused a change, when known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Source {
    /// A confirmed change made for an MCP request.
    Client { request: String },
    /// A tunnel client's write.
    Tunnel,
    /// Found by a sweep: the front panel, or anything else.
    Outside,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Change {
    ValueChanged {
        slot: usize,
        parameter: u16,
        old: Value,
        new: Value,
    },
    ValueStringChanged {
        slot: usize,
        parameter: u16,
        old: Option<String>,
        new: Option<String>,
    },
    SlotChanged {
        slot: usize,
        guid: String,
        specifications: Vec<i32>,
        name: String,
    },
    SlotsChanged {
        before: Vec<String>,
        after: Vec<String>,
    },
    PresetChanged {
        old: String,
        new: String,
    },
    MappingChanged {
        slot: usize,
        parameter: u16,
    },
    BusNameChanged {
        bus: usize,
        old: String,
        new: String,
    },
    PerfPageChanged {
        index: u8,
    },
    Health {
        state: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Event {
    pub revision: u64,
    pub source: Source,
    #[serde(flatten)]
    pub change: Change,
}

fn slot_label(s: &Slot) -> String {
    format!("{} \"{}\"", s.guid, s.name)
}

/// The changes from `old` to `new`.
///
/// A different preset name, or a different list of algorithms, is reported
/// as one structural change rather than as hundreds of value changes.
pub fn diff(old: &Preset, new: &Preset) -> Vec<Change> {
    let mut out = Vec::new();
    if old.name != new.name {
        out.push(Change::PresetChanged {
            old: old.name.clone(),
            new: new.name.clone(),
        });
    }
    let algorithms = |p: &Preset| {
        p.slots
            .iter()
            .map(|s| (s.guid.clone(), s.specifications.clone()))
            .collect::<Vec<_>>()
    };
    let structural = old.name != new.name || algorithms(old) != algorithms(new);
    if structural {
        let labels = |p: &Preset| p.slots.iter().map(slot_label).collect();
        out.push(Change::SlotsChanged {
            before: labels(old),
            after: labels(new),
        });
    } else {
        for (i, (a, b)) in old.slots.iter().zip(&new.slots).enumerate() {
            diff_slot(i, a, b, &mut out);
        }
    }
    for (bus, (a, b)) in old.bus_names.iter().zip(&new.bus_names).enumerate() {
        if a != b {
            out.push(Change::BusNameChanged {
                bus: bus + 1,
                old: a.clone(),
                new: b.clone(),
            });
        }
    }
    let perf = |p: &Preset| {
        p.perf_items
            .iter()
            .map(|i| (i.index, i.clone()))
            .collect::<BTreeMap<_, _>>()
    };
    let (pa, pb) = (perf(old), perf(new));
    for index in pa
        .keys()
        .chain(pb.keys())
        .copied()
        .collect::<std::collections::BTreeSet<_>>()
    {
        if pa.get(&index) != pb.get(&index) {
            out.push(Change::PerfPageChanged { index });
        }
    }
    out
}

fn diff_slot(slot: usize, a: &Slot, b: &Slot, out: &mut Vec<Change>) {
    let shape_changed = !Arc::ptr_eq(&a.shape, &b.shape) && a.shape != b.shape;
    if a.name != b.name || a.style != b.style || shape_changed {
        out.push(Change::SlotChanged {
            slot,
            guid: b.guid.clone(),
            specifications: b.specifications.clone(),
            name: b.name.clone(),
        });
    }
    for (p, (va, vb)) in a.values.iter().zip(&b.values).enumerate() {
        if va != vb {
            out.push(Change::ValueChanged {
                slot,
                parameter: p as u16,
                old: *va,
                new: *vb,
            });
        }
    }
    let keys: std::collections::BTreeSet<u16> = a
        .value_strings
        .keys()
        .chain(b.value_strings.keys())
        .copied()
        .collect();
    for parameter in keys {
        let (x, y) = (
            a.value_strings.get(&parameter),
            b.value_strings.get(&parameter),
        );
        if x != y {
            out.push(Change::ValueStringChanged {
                slot,
                parameter,
                old: x.cloned(),
                new: y.cloned(),
            });
        }
    }
    let keys: std::collections::BTreeSet<u16> = a
        .mappings
        .keys()
        .chain(b.mappings.keys())
        .copied()
        .collect();
    for parameter in keys {
        if a.mappings.get(&parameter) != b.mappings.get(&parameter) {
            out.push(Change::MappingChanged { slot, parameter });
        }
    }
}

/// Bounded event history (spec §5.4).
#[derive(Debug)]
pub struct EventLog {
    events: VecDeque<Event>,
    capacity: usize,
    revision: u64,
}

/// The answer to `changes_since`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Changes {
    pub revision: u64,
    pub events: Vec<Event>,
    /// The requested revision is older than the history: re-read.
    pub truncated: bool,
}

impl EventLog {
    pub fn new(capacity: usize) -> EventLog {
        EventLog {
            events: VecDeque::new(),
            capacity: capacity.max(1),
            revision: 0,
        }
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Record a batch of changes under one new revision. Returns it.
    pub fn record(&mut self, source: Source, changes: Vec<Change>) -> u64 {
        if changes.is_empty() {
            return self.revision;
        }
        self.revision += 1;
        for change in changes {
            if self.events.len() == self.capacity {
                self.events.pop_front();
            }
            self.events.push_back(Event {
                revision: self.revision,
                source: source.clone(),
                change,
            });
        }
        self.revision
    }

    pub fn since(&self, revision: u64) -> Changes {
        let oldest_kept = self
            .events
            .front()
            .map_or(self.revision + 1, |e| e.revision);
        // Complete only if every event after `revision` is still held.
        let truncated = revision + 1 < oldest_kept && revision < self.revision;
        Changes {
            revision: self.revision,
            events: self
                .events
                .iter()
                .filter(|e| e.revision > revision)
                .cloned()
                .collect(),
            truncated,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(guid: &str, values: &[i32]) -> Slot {
        Slot {
            guid: guid.into(),
            name: guid.into(),
            specifications: vec![],
            style: None,
            shape: Arc::new(AlgorithmShape {
                parameters: vec![],
                pages: vec![],
                output_mode_links: BTreeMap::new(),
            }),
            values: values
                .iter()
                .map(|&raw| Value {
                    raw,
                    disabled: false,
                })
                .collect(),
            value_strings: BTreeMap::new(),
            mappings: BTreeMap::new(),
        }
    }

    fn preset(slots: Vec<Slot>) -> Preset {
        Preset {
            name: "P".into(),
            bus_names: vec!["Input 1".into()],
            slots,
            perf_items: vec![],
        }
    }

    #[test]
    fn value_change_is_reported_per_parameter() {
        let a = preset(vec![slot("clck", &[1, 2, 3])]);
        let mut b = a.clone();
        b.slots[0].values[1].raw = 20;
        b.slots[0].values[2].disabled = true;
        let d = diff(&a, &b);
        assert_eq!(d.len(), 2);
        assert!(matches!(
            d[0],
            Change::ValueChanged {
                slot: 0,
                parameter: 1,
                ..
            }
        ));
    }

    #[test]
    fn algorithm_change_is_one_structural_change() {
        let a = preset(vec![slot("clck", &[1]), slot("attn", &[2])]);
        let b = preset(vec![slot("attn", &[2]), slot("clck", &[1])]);
        let d = diff(&a, &b);
        assert_eq!(d.len(), 1);
        assert!(
            matches!(&d[0], Change::SlotsChanged { before, after } if before[0].starts_with("clck") && after[0].starts_with("attn"))
        );
    }

    #[test]
    fn bus_and_name_changes() {
        let a = preset(vec![]);
        let mut b = a.clone();
        b.bus_names[0] = "Kick".into();
        b.name = "Q".into();
        let d = diff(&a, &b);
        assert!(d.contains(&Change::PresetChanged {
            old: "P".into(),
            new: "Q".into()
        }));
        assert!(d.contains(&Change::BusNameChanged {
            bus: 1,
            old: "Input 1".into(),
            new: "Kick".into()
        }));
    }

    #[test]
    fn log_is_bounded_and_reports_truncation() {
        let mut log = EventLog::new(3);
        for i in 0..5 {
            log.record(Source::Outside, vec![Change::PerfPageChanged { index: i }]);
        }
        assert_eq!(log.revision(), 5);
        let c = log.since(4);
        assert_eq!((c.events.len(), c.truncated), (1, false));
        let c = log.since(2);
        assert_eq!((c.events.len(), c.truncated), (3, false));
        let c = log.since(1);
        assert!(c.truncated);
        assert!(!log.since(5).truncated);
        assert_eq!(
            log.record(Source::Tunnel, vec![]),
            5,
            "no change, no new revision"
        );
    }
}
