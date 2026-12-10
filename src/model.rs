//! The NT model: state only, built from observations, never touching wire
//! bytes. Changes between two observations become events.

use crate::protocol::{
    BusUse, IoLayout, LibraryEntry, Mapping, Page, ParamInfo, PerfItem, SettingInfo, SettingValue,
    Value, VisualStyle,
};
use serde::Serialize;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

/// The parameter that loads a program into a dynamic-shape algorithm.
pub const PROGRAM_PARAMETER: &str = "Program";

/// Algorithms whose parameter list comes from the program they load (Lua
/// Script and Three Pot): two slots of one can differ, and one slot changes
/// shape when its "Program" parameter changes. Never cached.
pub fn has_dynamic_shape(guid: &str) -> bool {
    matches!(guid, "lua " | "spin")
}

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
    /// The buses it uses, as the NT reports them (`0x61`, spec §9).
    #[serde(skip)]
    pub buses: BusUse,
}

impl Slot {
    /// Update one parameter's mapping, removing it when inactive.
    pub fn set_mapping(&mut self, param: u16, mapping: Mapping) {
        if mapping.is_active() {
            self.mappings.insert(param, mapping);
        } else {
            self.mappings.remove(&param);
        }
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

impl Preset {
    /// Insert, replace, or remove one performance page item, keeping sorted order.
    pub fn set_perf_item(&mut self, index: u8, item: Option<PerfItem>) {
        self.perf_items.retain(|i| i.index != index);
        if let Some(b) = item {
            self.perf_items.push(b);
            self.perf_items.sort_by_key(|i| i.index);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NtModel {
    pub info: NtInfo,
    pub unit_strings: Vec<String>,
    pub library: Vec<LibraryEntry>,
    /// The NT's own settings (not the preset's), by ID.
    pub settings: Vec<Setting>,
    pub preset: Preset,
    pub revision: u64,
}

/// One of the NT's settings (`0x63`–`0x65`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Setting {
    #[serde(flatten)]
    pub info: SettingInfo,
    /// The menu groups it sits in, outermost first, the root left out
    /// (`["Settings", "UI"]`).
    pub group: Vec<String>,
    pub value: SettingValue,
}

// ---------------------------------------------------------------------------
// Events (spec §5.4)

/// What caused a change, when known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Source {
    /// A confirmed change made for an MCP request.
    Client { request: Arc<str> },
    /// A tunnel client's write.
    Tunnel,
    /// Found by reading the NT: the front panel, or anything else.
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
    SettingChanged {
        id: u16,
        name: String,
        old: SettingValue,
        new: SettingValue,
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
    format!("{} {:?} \"{}\"", s.guid, s.specifications, s.name)
}

/// The changes from `old` to `new`.
///
/// A different list of algorithms (added, removed, moved, or another preset
/// loaded) is one structural change rather than hundreds of value changes.
/// A renamed preset, or a re-specified slot, is reported as such alongside
/// any value changes.
pub fn diff(old: &Preset, new: &Preset) -> Vec<Change> {
    let mut out = Vec::new();
    if old.name != new.name {
        out.push(Change::PresetChanged {
            old: old.name.clone(),
            new: new.name.clone(),
        });
    }
    let same_guids = old.slots.len() == new.slots.len()
        && old
            .slots
            .iter()
            .zip(&new.slots)
            .all(|(a, b)| a.guid == b.guid);
    if !same_guids {
        let labels = |p: &Preset| p.slots.iter().map(slot_label).collect();
        out.push(Change::SlotsChanged {
            before: labels(old),
            after: labels(new),
        });
    } else {
        // A renamed bus renames that entry in every bus parameter's enum
        // strings; that is the bus's change, not each slot's.
        let renamed: Vec<(&str, &str)> = old
            .bus_names
            .iter()
            .zip(&new.bus_names)
            .filter(|(a, b)| a != b)
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        for (i, (a, b)) in old.slots.iter().zip(&new.slots).enumerate() {
            diff_slot(i, a, b, &renamed, &mut out);
        }
    }
    for bus in 0..old.bus_names.len().max(new.bus_names.len()) {
        let (a, b) = (old.bus_names.get(bus), new.bus_names.get(bus));
        if a != b {
            out.push(Change::BusNameChanged {
                bus: bus + 1,
                old: a.cloned().unwrap_or_default(),
                new: b.cloned().unwrap_or_default(),
            });
        }
    }
    fn perf(p: &Preset) -> BTreeMap<u8, &PerfItem> {
        p.perf_items.iter().map(|i| (i.index, i)).collect()
    }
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

/// Whether two shapes differ by more than the renamed buses' names.
fn shape_differs(a: &AlgorithmShape, b: &AlgorithmShape, renamed: &[(&str, &str)]) -> bool {
    if a.pages != b.pages
        || a.output_mode_links != b.output_mode_links
        || a.parameters.len() != b.parameters.len()
    {
        return true;
    }
    a.parameters.iter().zip(&b.parameters).any(|(p, q)| {
        p.info != q.info
            || p.enums.len() != q.enums.len()
            || p.enums
                .iter()
                .zip(&q.enums)
                .any(|(x, y)| x != y && !renamed.contains(&(x.as_str(), y.as_str())))
    })
}

fn diff_slot(slot: usize, a: &Slot, b: &Slot, renamed: &[(&str, &str)], out: &mut Vec<Change>) {
    let shape_changed = if Arc::ptr_eq(&a.shape, &b.shape) {
        false
    } else if renamed.is_empty() {
        a.shape != b.shape
    } else {
        shape_differs(&a.shape, &b.shape, renamed)
    };
    if a.name != b.name
        || a.style != b.style
        || a.specifications != b.specifications
        || shape_changed
    {
        out.push(Change::SlotChanged {
            slot,
            guid: b.guid.clone(),
            specifications: b.specifications.clone(),
            name: b.name.clone(),
        });
    }
    // Values, strings and mappings are compared by number only while the
    // numbers still mean the same parameters: the same names, or new ones
    // appended. A re-specify may renumber and rename (Mixer Stereo puts new
    // sends ahead of its channels), so otherwise the slot_changed above is
    // the whole report and the client re-reads the slot.
    let n_common = comparable_params(a, b);
    for i in 0..n_common {
        if let (Some(va), Some(vb)) = (a.values.get(i), b.values.get(i))
            && va != vb
        {
            out.push(Change::ValueChanged {
                slot,
                parameter: i as u16,
                old: *va,
                new: *vb,
            });
        }
    }
    for i in 0..n_common {
        let p = i as u16;
        let (x, y) = (a.value_strings.get(&p), b.value_strings.get(&p));
        if x != y {
            out.push(Change::ValueStringChanged {
                slot,
                parameter: p,
                old: x.cloned(),
                new: y.cloned(),
            });
        }
    }
    for i in 0..n_common {
        let p = i as u16;
        if a.mappings.get(&p) != b.mappings.get(&p) {
            out.push(Change::MappingChanged { slot, parameter: p });
        }
    }
}

/// How many leading parameter indices still refer to the same parameters
/// across `a` and `b`. Numbers hold when only names changed (a text parameter
/// renames the parameters it heads), and when new parameters were appended.
/// A re-specify can renumber, and a new Lua Script / Three Pot program brings
/// a different parameter list.
fn comparable_params(a: &Slot, b: &Slot) -> usize {
    let had = a.values.len().max(a.shape.parameters.len());
    let count = b.values.len().max(b.shape.parameters.len());
    if Arc::ptr_eq(&a.shape, &b.shape) {
        return had.min(count);
    }
    let (pa, pb) = (&a.shape.parameters, &b.shape.parameters);
    let renamed_only =
        a.specifications == b.specifications && pa.len() == pb.len() && !has_dynamic_shape(&b.guid);
    if !renamed_only && pa.iter().zip(pb).any(|(x, y)| x.info.name != y.info.name) {
        return 0;
    }
    had.min(count)
}

/// Bounded event history (spec §5.4).
#[derive(Debug)]
pub struct EventLog {
    events: VecDeque<Event>,
    capacity: usize,
    revision: u64,
    /// The newest revision with at least one event evicted.
    dropped_through: u64,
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
            dropped_through: 0,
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
            if self.events.len() == self.capacity
                && let Some(evicted) = self.events.pop_front()
            {
                self.dropped_through = evicted.revision;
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
        // Complete only if no event after `revision` has been evicted. A
        // revision from the future means the Bridge restarted: re-read.
        let truncated = revision < self.dropped_through || revision > self.revision;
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

/// The settings whose values differ from `old` to `new` (both by ID).
pub fn diff_settings(old: &[Setting], new: &[Setting]) -> Vec<Change> {
    new.iter()
        .filter_map(|n| {
            let o = old.iter().find(|o| o.info.id == n.info.id)?;
            (o.value != n.value).then(|| Change::SettingChanged {
                id: n.info.id,
                name: n.info.name.clone(),
                old: o.value.clone(),
                new: n.value.clone(),
            })
        })
        .collect()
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
            buses: Default::default(),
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
    fn respecify_is_a_slot_change_and_rename_keeps_value_changes() {
        let a = preset(vec![slot("clck", &[1])]);
        let mut b = a.clone();
        b.slots[0].specifications = vec![2];
        b.slots[0].values.push(Value {
            raw: 0,
            disabled: false,
        });
        b.name = "Renamed".into();
        b.slots[0].values[0].raw = 9;
        let d = diff(&a, &b);
        assert!(d.contains(&Change::PresetChanged {
            old: "P".into(),
            new: "Renamed".into()
        }));
        assert!(d.iter().any(|c| matches!(c, Change::SlotChanged { slot: 0, specifications, .. } if specifications == &vec![2])));
        assert!(
            d.iter()
                .any(|c| matches!(c, Change::ValueChanged { parameter: 0, .. }))
        );
        assert!(!d.iter().any(|c| matches!(c, Change::SlotsChanged { .. })));
    }

    #[test]
    fn bus_count_change_is_reported() {
        let a = preset(vec![]);
        let mut b = a.clone();
        b.bus_names.push("Input 2".into());
        assert_eq!(
            diff(&a, &b),
            vec![Change::BusNameChanged {
                bus: 2,
                old: String::new(),
                new: "Input 2".into()
            }]
        );
    }

    #[test]
    fn value_string_change() {
        let a = preset(vec![slot("lua ", &[0])]);
        let mut b = a.clone();
        b.slots[0].value_strings.insert(0, "beat.lua".into());
        assert!(matches!(
            &diff(&a, &b)[0],
            Change::ValueStringChanged {
                parameter: 0,
                old: None,
                ..
            }
        ));
    }

    #[test]
    fn log_reports_truncation_when_a_revision_is_partly_evicted() {
        let mut log = EventLog::new(3);
        let e = |i| Change::PerfPageChanged { index: i };
        log.record(Source::Outside, vec![e(1), e(2)]);
        log.record(Source::Outside, vec![e(3), e(4)]);
        assert!(log.since(0).truncated, "event 1 of revision 1 was evicted");
        assert!(log.since(9).truncated, "a revision from before a restart");
        assert!(!log.since(1).truncated);
        assert_eq!(log.since(1).events.len(), 2);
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

    /// A slot whose one parameter picks a bus, with these enum strings.
    fn bus_slot(enums: &[&str]) -> Slot {
        let mut s = slot("clck", &[1]);
        s.shape = Arc::new(AlgorithmShape {
            parameters: vec![Parameter {
                info: ParamInfo {
                    number: 0,
                    name: "Input".into(),
                    min: 0,
                    max: enums.len() as i32 - 1,
                    default: 0,
                    unit: 1,
                    power_of_ten: 0,
                    io_flags: 1,
                },
                enums: enums.iter().map(|e| e.to_string()).collect(),
            }],
            pages: vec![],
            output_mode_links: BTreeMap::new(),
        });
        s
    }

    #[test]
    fn a_renamed_bus_is_not_a_change_to_every_slot() {
        let a = preset(vec![bus_slot(&["None", "Input 1"])]);
        let mut b = a.clone();
        b.bus_names[0] = "Kick".into();
        b.slots[0] = bus_slot(&["None", "Kick"]);
        assert_eq!(
            diff(&a, &b),
            vec![Change::BusNameChanged {
                bus: 1,
                old: "Input 1".into(),
                new: "Kick".into()
            }]
        );
        // Any other difference in the enum strings is still the slot's.
        b.slots[0] = bus_slot(&["Off", "Kick"]);
        assert!(
            diff(&a, &b)
                .iter()
                .any(|c| matches!(c, Change::SlotChanged { slot: 0, .. }))
        );
    }

    /// A slot with these parameter names and values.
    fn named_slot(params: &[(&str, i32)]) -> Slot {
        let mut s = slot("mix2", &params.iter().map(|p| p.1).collect::<Vec<_>>());
        s.shape = Arc::new(AlgorithmShape {
            parameters: params
                .iter()
                .enumerate()
                .map(|(n, (name, _))| Parameter {
                    info: ParamInfo {
                        number: n as u16,
                        name: name.to_string(),
                        min: -1000,
                        max: 1000,
                        default: 0,
                        unit: 0,
                        power_of_ten: 0,
                        io_flags: 0,
                    },
                    enums: vec![],
                })
                .collect(),
            pages: vec![],
            output_mode_links: BTreeMap::new(),
        });
        s
    }

    #[test]
    fn a_renumbered_slot_is_reported_as_a_slot_change_only() {
        // Mixer Stereo with no sends, then with one: the send comes first,
        // so every number after it now means another parameter.
        let a = preset(vec![named_slot(&[("Gain", -700), ("Pan", 5)])]);
        let mut b = preset(vec![named_slot(&[
            ("1:Destination", 13),
            ("Gain", -700),
            ("Pan", 6),
        ])]);
        b.slots[0].specifications = vec![1];
        let d = diff(&a, &b);
        assert_eq!(d.len(), 1, "{d:?}");
        assert!(matches!(d[0], Change::SlotChanged { slot: 0, .. }));
        // New parameters appended keep the old numbers' meaning.
        let mut c = preset(vec![named_slot(&[("Gain", -600), ("Pan", 5), ("Gain", 0)])]);
        c.slots[0].specifications = vec![2];
        let d = diff(&a, &c);
        assert_eq!(d.len(), 2, "{d:?}");
        assert_eq!(
            d[1],
            Change::ValueChanged {
                slot: 0,
                parameter: 0,
                old: Value {
                    raw: -700,
                    disabled: false
                },
                new: Value {
                    raw: -600,
                    disabled: false
                },
            }
        );
    }

    #[test]
    fn a_renamed_channel_keeps_its_parameter_numbers() {
        // Naming a mixer channel renames its parameters, numbers unchanged.
        let a = preset(vec![named_slot(&[("1:Gain", -700), ("1:Name", 0)])]);
        let mut b = preset(vec![named_slot(&[("Kick:Gain", -600), ("Kick:Name", 0)])]);
        b.slots[0].value_strings.insert(1, "Kick".into());
        let d = diff(&a, &b);
        assert!(matches!(d[0], Change::SlotChanged { slot: 0, .. }), "{d:?}");
        assert!(d.contains(&Change::ValueChanged {
            slot: 0,
            parameter: 0,
            old: Value {
                raw: -700,
                disabled: false
            },
            new: Value {
                raw: -600,
                disabled: false
            },
        }));
        assert!(d.contains(&Change::ValueStringChanged {
            slot: 0,
            parameter: 1,
            old: None,
            new: Some("Kick".into()),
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
