//! Typed decoders for NT reply payloads (the bytes after the command byte).
//! Pure functions: `None` means the payload could not be read.

use crate::codec::{cstr, cstr_strict, decode_i16, decode_u21, decode_u64_le};
use serde::Serialize;

fn u16_at(p: &[u8], at: usize) -> Option<u16> {
    u16::try_from(decode_u21(p.get(at..)?)?).ok()
}

fn i16_at(p: &[u8], at: usize) -> Option<i32> {
    decode_i16(p.get(at..)?)
}

/// Read `n` null-terminated strings from `at`.
fn strings(p: &[u8], mut at: usize, n: usize) -> Option<(Vec<String>, usize)> {
    let mut v = Vec::with_capacity(n);
    for _ in 0..n {
        let (s, used) = cstr_strict(p.get(at..)?)?;
        v.push(s);
        at += used;
    }
    Some((v, at))
}

/// `0x60`: slot count and I/O layout (typically 12 inputs, 8 outputs, 44 aux).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct SlotCount {
    pub slots: u8,
    pub io: Option<IoLayout>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct IoLayout {
    pub inputs: u8,
    pub outputs: u8,
    pub aux: u8,
}

impl Default for IoLayout {
    fn default() -> Self {
        IoLayout {
            inputs: 12,
            outputs: 8,
            aux: 44,
        }
    }
}

impl IoLayout {
    /// The highest 1-based bus number; values above it name other things
    /// (such as Multi-Switch macros).
    pub fn max_bus(&self) -> u16 {
        self.inputs as u16 + self.outputs as u16 + self.aux as u16
    }

    /// Default name for a 1-based bus number when the preset has not renamed it.
    pub fn default_bus_name(&self, bus: u16) -> String {
        let (i, o) = (self.inputs as u16, self.outputs as u16);
        if bus == 0 {
            "None".into()
        } else if bus <= i {
            format!("Input {bus}")
        } else if bus <= i + o {
            format!("Output {}", bus - i)
        } else {
            format!("Aux {}", bus - i - o)
        }
    }
}

pub fn slot_count(p: &[u8]) -> Option<SlotCount> {
    let slots = *p.first()?;
    let io = match p.get(1..4) {
        Some(&[inputs, outputs, aux]) => Some(IoLayout {
            inputs,
            outputs,
            aux,
        }),
        _ => None,
    };
    Some(SlotCount { slots, io })
}

/// `0x41`.
pub fn preset_name(p: &[u8]) -> Option<String> {
    Some(cstr_strict(p)?.0.trim_end().to_string())
}

/// `0x30`.
pub fn algorithm_count(p: &[u8]) -> Option<u32> {
    decode_u21(p)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SpecificationInfo {
    pub name: String,
    pub min: i32,
    pub max: i32,
    pub default: i32,
    pub kind: u8,
}

/// An algorithm that can be added (`0x31`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LibraryEntry {
    pub index: u32,
    pub guid: String,
    pub name: String,
    pub specifications: Vec<SpecificationInfo>,
    pub is_plugin: bool,
    pub is_loaded: bool,
    pub filename: Option<String>,
}

pub fn algorithm_info(p: &[u8]) -> Option<LibraryEntry> {
    let index = decode_u21(p)?;
    let guid = String::from_utf8_lossy(p.get(3..7)?).into_owned();
    let n = *p.get(7)? as usize;
    let mut at = 8;
    let mut specs = Vec::with_capacity(n);
    for _ in 0..n {
        let (min, max, default) = (i16_at(p, at)?, i16_at(p, at + 3)?, i16_at(p, at + 6)?);
        let kind = *p.get(at + 9)?;
        specs.push(SpecificationInfo {
            name: String::new(),
            min,
            max,
            default,
            kind,
        });
        at += 10;
    }
    let (names, mut at) = strings(p, at, n + 1)?;
    let name = names[0].clone();
    for (s, n) in specs.iter_mut().zip(names.into_iter().skip(1)) {
        s.name = n;
    }
    let is_plugin = p.get(at).is_some_and(|&b| b != 0);
    at += 1;
    let is_loaded = p.get(at).is_none_or(|&b| b != 0);
    at += 1;
    let filename = p.get(at..).map(|r| cstr(r).0).filter(|f| !f.is_empty());
    Some(LibraryEntry {
        index,
        guid,
        name,
        specifications: specs,
        is_plugin,
        is_loaded,
        filename,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct VisualStyle {
    pub left_indent: u8,
    pub right_indent: u8,
    pub line_above: bool,
    pub line_below: bool,
    pub bracket: u8,
}

/// The algorithm in a slot (`0x40`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SlotHeader {
    pub slot: u8,
    pub guid: String,
    pub name: String,
    pub style: Option<VisualStyle>,
    /// Present on fw 1.21+.
    pub specifications: Option<Vec<i32>>,
}

const NAME_AT: usize = 5;
const NAME_MAX: usize = 24;

pub fn slot_header(p: &[u8]) -> Option<SlotHeader> {
    let slot = *p.first()?;
    let guid = String::from_utf8_lossy(p.get(1..5)?).into_owned();
    let limit = p.len().min(NAME_AT + NAME_MAX);
    let end = (NAME_AT..limit).find(|&i| p[i] == 0).unwrap_or(limit);
    let name = String::from_utf8_lossy(p.get(NAME_AT..end)?)
        .trim()
        .to_string();
    let style_at = if end < limit { end + 1 } else { limit };
    let style = p.get(style_at..style_at + 6).and_then(|b| {
        (b[0] == 1 && b[1] <= 15 && b[2] <= 15).then_some(VisualStyle {
            left_indent: b[1],
            right_indent: b[2],
            line_above: b[3] != 0,
            line_below: b[4] != 0,
            bracket: b[5],
        })
    });
    let specifications = style.and_then(|_| {
        let at = style_at + 6;
        let n = *p.get(at)? as usize;
        if p.len() != at + 1 + n * 3 {
            return None;
        }
        (0..n)
            .map(|i| i16_at(p, at + 1 + i * 3))
            .collect::<Option<Vec<_>>>()
    });
    Some(SlotHeader {
        slot,
        guid,
        name,
        style,
        specifications,
    })
}

/// `0x42`.
pub fn parameter_count(p: &[u8]) -> Option<u16> {
    u16_at(p, 1)
}

/// I/O role bits of a parameter (`0x43` flags byte, bits 2–5).
pub mod io {
    pub const INPUT: u8 = 1;
    pub const OUTPUT: u8 = 2;
    pub const AUDIO: u8 = 4;
    pub const OUTPUT_MODE: u8 = 8;
}

/// The buses one slot uses, as the NT works them out (`0x61`, spec §9).
/// Bit `i` is bus `i + 1`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BusUse {
    /// Buses it reads as signals.
    pub reads: u64,
    /// Buses it writes.
    pub writes: u64,
    /// Those of `writes` it replaces rather than adds to.
    pub replaces: u64,
    /// Buses it reads through CV mappings.
    pub mapped: u64,
}

/// `0x61`: the slot and its bus use. Six masks, of which the NT's own
/// preset editor reads four (0 reads, 1 writes, 2 replaces, 5 mapped).
/// Each is 35 bits in five 7-bit bytes, shifted one bit up in the short
/// form of fw before 1.15 (28 buses); fw 1.15+ adds five more bytes per
/// mask for the bits above 35.
pub fn bus_use(p: &[u8]) -> Option<(u8, BusUse)> {
    let slot = *p.first()?;
    let long = p.len() > 31;
    let bits = |at: usize| -> Option<u128> {
        let b = p.get(at..at + 5)?;
        Some(
            b.iter()
                .enumerate()
                .fold(0u128, |v, (i, x)| v | (u128::from(x & 0x7F) << (7 * i))),
        )
    };
    let mut masks = [0u64; 6];
    let mut at = 1;
    for m in &mut masks {
        let mut v = bits(at)?;
        if long {
            at += 5;
            v |= bits(at)? << 35;
        } else {
            v >>= 1;
        }
        at += 5;
        *m = v as u64;
    }
    Some((
        slot,
        BusUse {
            reads: masks[0],
            writes: masks[1],
            replaces: masks[2],
            mapped: masks[5],
        },
    ))
}

/// Units with a special meaning (modern scheme, fw 1.13+).
pub mod unit {
    pub const ENUM: u8 = 1;
    pub const HAS_STRINGS: u8 = 16;
    pub const CONFIRM: u8 = 17;
    pub const TEXT_INPUT: u8 = 18;

    /// Parameters whose display text comes from `0x50`.
    pub fn is_string_valued(u: u8) -> bool {
        matches!(u, HAS_STRINGS | CONFIRM | TEXT_INPUT)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ParamInfo {
    pub number: u16,
    pub name: String,
    pub min: i32,
    pub max: i32,
    pub default: i32,
    pub unit: u8,
    /// Display value = raw / 10^power_of_ten.
    pub power_of_ten: u8,
    pub io_flags: u8,
}

/// `0x43`.
pub fn param_info(p: &[u8]) -> Option<ParamInfo> {
    let (name, used) = cstr_strict(p.get(14..)?)?;
    let flags = *p.get(14 + used)?;
    Some(ParamInfo {
        number: u16_at(p, 1)?,
        name,
        min: i16_at(p, 4)?,
        max: i16_at(p, 7)?,
        default: i16_at(p, 10)?,
        unit: *p.get(13)?,
        power_of_ten: flags & 0x03,
        io_flags: (flags >> 2) & 0x0F,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Value {
    pub raw: i32,
    pub disabled: bool,
}

fn value_at(p: &[u8], at: usize) -> Option<Value> {
    let b = p.get(at..at + 3)?;
    Some(Value {
        raw: decode_i16(b)?,
        disabled: (b[0] >> 2) & 0x1F == 1,
    })
}

/// `0x44`: every value in a slot.
pub fn all_values(p: &[u8]) -> Option<(u8, Vec<Value>)> {
    let slot = *p.first()?;
    let body = &p[1..];
    if !body.len().is_multiple_of(3) {
        return None;
    }
    let values = (0..body.len() / 3)
        .map(|i| value_at(body, i * 3))
        .collect::<Option<Vec<_>>>()?;
    Some((slot, values))
}

/// `0x49`.
pub fn enum_strings(p: &[u8]) -> Option<(u16, Vec<String>)> {
    let n = *p.get(4)? as usize;
    Some((u16_at(p, 1)?, strings(p, 5, n)?.0))
}

/// `0x50`.
pub fn value_string(p: &[u8]) -> Option<(u16, String)> {
    Some((u16_at(p, 1)?, cstr_strict(p.get(4..)?)?.0))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Page {
    pub name: String,
    pub parameters: Vec<u16>,
}

/// `0x52` with a slot.
pub fn pages(p: &[u8]) -> Option<Vec<Page>> {
    let n = *p.get(1)? as usize;
    let mut at = 2;
    let mut pages = Vec::with_capacity(n);
    for _ in 0..n {
        let (name, used) = cstr_strict(p.get(at..)?)?;
        at += used;
        let count = *p.get(at)? as usize;
        at += 1;
        let mut parameters = Vec::with_capacity(count);
        for _ in 0..count {
            let b = p.get(at..at + 2)?;
            parameters.push((((b[0] & 0x7F) as u16) << 7) | (b[1] & 0x7F) as u16);
            at += 2;
        }
        pages.push(Page { name, parameters });
    }
    Some(pages)
}

/// `0x55`: the output-mode parameter and the outputs it governs.
pub fn output_mode_usage(p: &[u8]) -> Option<(u16, Vec<u16>)> {
    let n = *p.get(4)? as usize;
    let used = (0..n)
        .map(|i| u16_at(p, 5 + i * 3))
        .collect::<Option<Vec<_>>>()?;
    Some((u16_at(p, 1)?, used))
}

/// A parameter's CV, MIDI and I2C mappings (`0x4B`). Decoded for mapping
/// versions 6+; the raw bytes are kept either way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Mapping {
    pub version: u8,
    pub raw: Vec<u8>,
    pub cv: Option<CvMapping>,
    pub midi: Option<MidiMapping>,
    pub i2c: Option<I2cMapping>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct CvMapping {
    pub source: u8,
    pub input: u8,
    pub unipolar: bool,
    pub gate: bool,
    pub volts: u8,
    pub delta: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct MidiMapping {
    pub cc: u8,
    pub channel: u8,
    pub kind: u8,
    pub enabled: bool,
    pub symmetric: bool,
    pub relative: bool,
    pub min: i32,
    pub max: i32,
    /// Mapping v8+: changing the parameter by MIDI switches the view to it.
    pub view_change: bool,
    /// Mapping v8+.
    pub ignore_when_bypassed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct I2cMapping {
    pub cc: u8,
    pub enabled: bool,
    pub symmetric: bool,
    pub min: i32,
    pub max: i32,
    /// Mapping v8+.
    pub ignore_when_bypassed: bool,
}

impl Mapping {
    /// Whether any mapping is set up.
    pub fn is_active(&self) -> bool {
        self.cv.is_some_and(|c| c.input != 0)
            || self.midi.is_some_and(|m| m.enabled)
            || self.i2c.is_some_and(|i| i.enabled)
    }
}

pub fn mapping(p: &[u8]) -> Option<(u16, Mapping)> {
    let number = u16_at(p, 1)?;
    let version = *p.get(4)?;
    let d = p.get(5..)?;
    let mut m = Mapping {
        version,
        raw: d.to_vec(),
        cv: None,
        midi: None,
        i2c: None,
    };
    if version >= 6 && d.len() >= 25 {
        m.cv = Some(CvMapping {
            source: d[0],
            input: d[1],
            unipolar: d[2] & 1 != 0,
            gate: d[2] & 2 != 0,
            volts: d[3],
            delta: u16_at(d, 4)?,
        });
        let (flags, flags2) = (d[8], d[9]);
        let v8 = version >= 8;
        m.midi = Some(MidiMapping {
            cc: d[7],
            channel: (flags >> 3) & 0x0F,
            kind: flags2 >> 2,
            enabled: flags & 1 != 0,
            symmetric: flags & 2 != 0,
            relative: flags2 & 1 != 0,
            min: i16_at(d, 10)?,
            max: i16_at(d, 13)?,
            // In v8 the view change is the inverse of MIDI flags bit 2.
            view_change: v8 && flags & 4 == 0,
            ignore_when_bypassed: v8 && flags2 & 2 != 0,
        });
        m.i2c = Some(I2cMapping {
            cc: d[16] | ((d[17] & 1) << 7),
            enabled: d[18] & 1 != 0,
            symmetric: d[18] & 2 != 0,
            min: i16_at(d, 19)?,
            max: i16_at(d, 22)?,
            ignore_when_bypassed: v8 && d[18] & 4 != 0,
        });
    }
    Some((number, m))
}

/// The number of performance page items.
pub const PERF_ITEMS: u8 = 30;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PerfItem {
    pub index: u8,
    pub used: bool,
    pub slot: u8,
    pub parameter: u16,
    pub min: i32,
    pub max: i32,
    pub upper_label: String,
    pub lower_label: String,
}

/// `0x57`: `<version> <index> <flags> [<slot> <param> <min> <max> <s> <s>]`.
pub fn perf_item(p: &[u8]) -> Option<PerfItem> {
    if *p.first()? != 1 {
        return None;
    }
    let index = *p.get(1)?;
    let used = p.get(2)? & 1 != 0;
    if !used {
        return Some(PerfItem {
            index,
            used,
            slot: 0,
            parameter: 0,
            min: 0,
            max: 0,
            upper_label: String::new(),
            lower_label: String::new(),
        });
    }
    let (labels, _) = strings(p, 13, 2)?;
    Some(PerfItem {
        index,
        used,
        slot: *p.get(3)?,
        parameter: u16_at(p, 4)?,
        min: i16_at(p, 7)?,
        max: i16_at(p, 10)?,
        // The NT pads labels with spaces.
        upper_label: labels[0].trim_end().to_string(),
        lower_label: labels[1].trim_end().to_string(),
    })
}

/// `0x59 01`: bus names, bus 1 first.
pub fn bus_names(p: &[u8]) -> Option<Vec<String>> {
    if p.first() != Some(&1) || p.get(1) != Some(&1) {
        return None;
    }
    let n = *p.get(2)? as usize;
    Some(strings(p, 3, n)?.0)
}

/// `0x48`: the unit strings that parameter units index into.
pub fn unit_strings(p: &[u8]) -> Option<Vec<String>> {
    let n = *p.first()? as usize;
    Some(strings(p, 1, n)?.0)
}

// ---------------------------------------------------------------------------
// Module settings (`0x63`–`0x67`, settings protocol v1)

/// Setting value types (`0x64`): these hold text or bits; the others a
/// number with its display text.
pub mod setting_type {
    /// A name, padded with spaces to its maximum length.
    pub const NAME: u8 = 4;
    /// A path; read-only.
    pub const PATH: u8 = 5;
    /// A 64-bit set.
    pub const BITS: u8 = 6;
}

/// Setting flags (`0x64`).
pub mod setting_flag {
    /// A change restarts the audio engine.
    pub const RESTART: u8 = 1;
    /// A change takes effect after a reboot.
    pub const REBOOT: u8 = 2;
    pub const READ_ONLY: u8 = 4;
}

/// One entry of a settings menu group, in menu order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingChild {
    Group(u8),
    Setting(u16),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingGroup {
    pub id: u8,
    pub name: String,
    pub children: Vec<SettingChild>,
}

/// `0x63`: how many settings there are, and the menu groups that hold
/// them (group 0 is the root). `None` for a protocol version other than 1.
pub fn setting_groups(p: &[u8]) -> Option<(u16, Vec<SettingGroup>)> {
    if p.first() != Some(&1) {
        return None;
    }
    let count = u16_at(p, 1)?;
    let n = *p.get(4)? as usize;
    let mut at = 5;
    let mut groups = Vec::with_capacity(n);
    for _ in 0..n {
        let id = *p.get(at)?;
        let (name, used) = cstr_strict(p.get(at + 1..)?)?;
        at += 1 + used;
        let k = *p.get(at)? as usize;
        at += 1;
        let mut children = Vec::with_capacity(k);
        for _ in 0..k {
            let (kind, child) = (*p.get(at)?, *p.get(at + 1)?);
            children.push(if kind == 1 {
                SettingChild::Group(child)
            } else {
                SettingChild::Setting(child as u16)
            });
            at += 2;
        }
        groups.push(SettingGroup { id, name, children });
    }
    Some((count, groups))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SettingInfo {
    pub id: u16,
    pub name: String,
    #[serde(rename = "type")]
    pub kind: u8,
    pub unit: u8,
    pub flags: u8,
    pub min: i32,
    pub max: i32,
    pub default: i32,
    /// For names: the most characters.
    pub max_length: i32,
    /// For unit 1: the value's labels, indexed by the value.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub enums: Vec<String>,
}

/// `0x64`: one setting's description.
pub fn setting_info(p: &[u8]) -> Option<SettingInfo> {
    let (name, used) = cstr_strict(p.get(18..)?)?;
    let unit = *p.get(13)?;
    let enums = if unit == 1 {
        let n = *p.get(18 + used)? as usize;
        strings(p, 19 + used, n)?.0
    } else {
        vec![]
    };
    Some(SettingInfo {
        id: u16_at(p, 0)?,
        name,
        kind: *p.get(12)?,
        unit,
        flags: *p.get(14)?,
        min: i16_at(p, 3)?,
        max: i16_at(p, 6)?,
        default: i16_at(p, 9)?,
        max_length: i16_at(p, 15)?,
        enums,
    })
}

/// A setting's value: a number (or a set, as bits) and how the NT shows it,
/// or text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SettingValue {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<i64>,
    pub display: String,
}

/// `0x65`: a setting's ID and value, read as its type says.
pub fn setting_value(p: &[u8], kind: u8) -> Option<(u16, SettingValue)> {
    let id = u16_at(p, 0)?;
    let v = match kind {
        setting_type::NAME | setting_type::PATH => SettingValue {
            raw: None,
            // Names are padded with spaces.
            display: cstr_strict(p.get(3..)?)?.0.trim_end().to_string(),
        },
        setting_type::BITS => {
            let bits = decode_u64_le(p.get(3..)?)?;
            // All 64 bits in text: a signed raw would turn bit 63 negative.
            SettingValue {
                raw: None,
                display: format!("{bits:#x}"),
            }
        }
        _ => SettingValue {
            raw: Some(i16_at(p, 3)? as i64),
            display: cstr_strict(p.get(6..)?)?.0,
        },
    };
    Some((id, v))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::encode16;

    /// Decode hex-encoded reply payload bytes for fixtures.
    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn settings_as_the_nt_sends_them() {
        let (count, groups) = setting_groups(&hex(
            "0100004015004d656e75000301010102011201507265736574730002003c003d0253657474696e6773000b010301070108010a010b010c010d010e01100111003803446973706c6179000b0000000100020003000400050006003e0104010501060442797061737300020007000805506572666f726d616e6365207061676500030009000a000b064578706572742073657474696e67730006000c000d000e000f001000110755490007001200130014001500160017001808456e67696e6500040019001a001b0109094e54582d3843560003001c001d001e0a476c6f62616c730001001f0b53746172747570000100200c506c75672d696e73000100210d53656c65637420427573000100220e4d494449000c0023002400250026002700280029002a002b002c002d010f0f466f7277617264696e670007002e002f00300031003200330034104932430002003500361155534200010037124d697363000201130114134d494449206d6f6e69746f720002003a003f14493243206d6f6e69746f720001003b",
        ))
        .unwrap();
        assert_eq!(count, 64);
        assert_eq!(groups.len(), 21);
        assert_eq!(groups[0].name, "Menu");
        assert_eq!(
            groups[0].children,
            vec![
                SettingChild::Group(1),
                SettingChild::Group(2),
                SettingChild::Group(18)
            ]
        );
        assert_eq!(groups[7].name, "UI");
        assert!(groups[7].children.contains(&SettingChild::Setting(23)));
        assert!(
            setting_groups(&hex("02000040")).is_none(),
            "another version"
        );

        let i = setting_info(&hex(
            "00001700000000000100000000010000000041646420616c676f726974686d7320627970617373656400024e6f0059657300",
        ))
        .unwrap();
        assert_eq!(
            (i.id, i.name.as_str(), i.kind, i.unit, i.min, i.max),
            (23, "Add algorithms bypassed", 0, 1, 0, 1)
        );
        assert_eq!(i.enums, vec!["No", "Yes"]);
        let v = setting_value(&hex("00001700000159657300"), i.kind).unwrap();
        assert_eq!(
            v,
            (
                23,
                SettingValue {
                    raw: Some(1),
                    display: "Yes".into()
                }
            )
        );

        let rate = setting_info(&hex(
            "00001900000000000400000203010100000053616d706c652072617465000533326b487a0034342e316b487a0034386b487a0038382e326b487a0039366b487a00",
        ))
        .unwrap();
        assert_eq!(rate.flags, setting_flag::RESTART);
        assert_eq!(rate.enums.len(), 5);

        let tuning = setting_info(&hex(
            "00001f00031000037400033801050000000054756e696e6720413d00",
        ))
        .unwrap();
        assert_eq!((tuning.min, tuning.max, tuning.default), (400, 500, 440));
        assert_eq!(
            setting_value(&hex("00001f00033834343000"), tuning.kind)
                .unwrap()
                .1,
            SettingValue {
                raw: Some(440),
                display: "440".into()
            }
        );

        let bits = setting_info(&hex(
            "00001e0000000000000000000600000000004368616e6e656c20656e61626c657300",
        ))
        .unwrap();
        assert_eq!(bits.kind, setting_type::BITS);
        assert_eq!(
            setting_value(&hex("00001e7f010000000000000000"), bits.kind)
                .unwrap()
                .1,
            SettingValue {
                raw: None,
                display: "0xff".into()
            }
        );
        assert_eq!(
            setting_value(&hex("00001e7f7f7f7f7f7f7f7f7f01"), bits.kind)
                .unwrap()
                .1
                .display,
            "0xffffffffffffffff",
            "bit 63 kept"
        );
        assert!(setting_value(&hex("00001e00000000000000000002"), bits.kind).is_none());

        let path = setting_info(&hex(
            "00003800000000000000000005120400017f417564696f207265636f7264696e677320666f6c64657200",
        ))
        .unwrap();
        assert_eq!((path.kind, path.flags, path.max_length), (5, 4, 255));
        assert_eq!(
            setting_value(&hex("0000382f7265636f7264696e677300"), path.kind)
                .unwrap()
                .1,
            SettingValue {
                raw: None,
                display: "/recordings".into()
            }
        );
        assert_eq!(
            setting_value(&hex("00003d4162632020202000"), setting_type::NAME)
                .unwrap()
                .1
                .display,
            "Abc",
            "padding trimmed"
        );
    }

    #[test]
    fn slot_header_with_style_and_specs() {
        // Slot 0 as the probe saw it on fw 1.21.0beta.
        let mut p = vec![0x00];
        p.extend(b"clck");
        p.extend(b"Carol Clock            ");
        p.push(0);
        p.extend([1, 0, 0, 0, 0, 0]);
        p.extend([1, 0, 0, 1]);
        let h = slot_header(&p).unwrap();
        assert_eq!((h.guid.as_str(), h.name.as_str()), ("clck", "Carol Clock"));
        assert_eq!(h.specifications, Some(vec![1]));
        assert!(h.style.is_some());
    }

    #[test]
    fn slot_header_without_specs() {
        let mut p = vec![2];
        p.extend(b"xaoc");
        p.extend(b"Weather");
        p.push(0);
        let h = slot_header(&p).unwrap();
        assert_eq!(h.name, "Weather");
        assert_eq!(h.specifications, None);
    }

    #[test]
    fn values_with_disabled_flag() {
        let mut p = vec![3];
        p.extend(encode16(1300));
        let mut d = encode16(-5);
        d[0] |= 1 << 2;
        p.extend(d);
        let (slot, v) = all_values(&p).unwrap();
        assert_eq!(slot, 3);
        assert_eq!(
            v,
            vec![
                Value {
                    raw: 1300,
                    disabled: false
                },
                Value {
                    raw: -5,
                    disabled: true
                }
            ]
        );
        assert!(all_values(&[3, 0, 0]).is_none());
    }

    #[test]
    fn param_info_flags() {
        let mut p = vec![0];
        p.extend(encode16(7));
        p.extend(encode16(-100));
        p.extend(encode16(100));
        p.extend(encode16(0));
        p.push(1);
        p.extend(b"Output\0");
        p.push((io::OUTPUT | io::OUTPUT_MODE) << 2 | 2);
        let i = param_info(&p).unwrap();
        assert_eq!(
            (i.number, i.min, i.max, i.unit, i.name.as_str()),
            (7, -100, 100, 1, "Output")
        );
        assert_eq!(
            (i.power_of_ten, i.io_flags),
            (2, io::OUTPUT | io::OUTPUT_MODE)
        );
    }

    #[test]
    fn enums_pages_outputs() {
        let mut p = vec![0];
        p.extend(encode16(0));
        p.push(2);
        p.extend(b"Off \0On\0");
        assert_eq!(
            enum_strings(&p).unwrap().1,
            vec!["Off ".to_string(), "On".to_string()]
        );

        let mut p = vec![0, 2];
        p.extend(b"Common\0");
        p.extend([2, 0, 1, 1, 0]);
        p.extend(b"Out\0");
        p.extend([0]);
        let pg = pages(&p).unwrap();
        assert_eq!(pg[0].parameters, vec![1, 128]);
        assert!(pg[1].parameters.is_empty());

        let mut p = vec![0];
        p.extend(encode16(19));
        p.push(1);
        p.extend(encode16(18));
        assert_eq!(output_mode_usage(&p).unwrap(), (19, vec![18]));
    }

    #[test]
    fn algorithm_info_with_spec() {
        let mut p = encode16(5).to_vec();
        p.extend(b"clck");
        p.push(1);
        p.extend(encode16(1));
        p.extend(encode16(8));
        p.extend(encode16(1));
        p.push(0);
        p.extend(b"Clock\0Outputs\0");
        p.extend([1, 0]);
        p.extend(b"/programs/plug-ins/x.o\0");
        let e = algorithm_info(&p).unwrap();
        assert_eq!(
            (e.index, e.guid.as_str(), e.name.as_str()),
            (5, "clck", "Clock")
        );
        assert_eq!(e.specifications[0].name, "Outputs");
        assert_eq!(e.specifications[0].max, 8);
        assert!(e.is_plugin && !e.is_loaded);
        assert_eq!(e.filename.as_deref(), Some("/programs/plug-ins/x.o"));
    }

    #[test]
    fn perf_items_bus_names_units_slot_count() {
        assert!(!perf_item(&[1, 0, 0]).unwrap().used);
        let mut p = vec![1, 4, 1, 13];
        p.extend(encode16(2));
        p.extend(encode16(300));
        p.extend(encode16(2400));
        // Labels as the NT pads them (fw 1.21).
        p.extend(b"Tempo         \0clck          \0");
        let it = perf_item(&p).unwrap();
        assert_eq!((it.index, it.slot, it.parameter, it.max), (4, 13, 2, 2400));
        assert_eq!(
            (it.upper_label.as_str(), it.lower_label.as_str()),
            ("Tempo", "clck")
        );

        let mut p = vec![1, 1, 2];
        p.extend(b"Input 1\0Aux 44\0");
        assert_eq!(bus_names(&p).unwrap(), vec!["Input 1", "Aux 44"]);
        assert!(bus_names(&[0, 1, 1, 1, 1]).is_none());

        assert_eq!(unit_strings(b"\x02\0dB\0").unwrap(), vec!["", "dB"]);
        let c = slot_count(&[13, 12, 8, 44]).unwrap();
        assert_eq!((c.slots, c.io.unwrap().aux), (13, 44));
    }

    #[test]
    fn mapping_v8_midi() {
        let mut d = vec![0u8, 0, 0, 0];
        d.extend(encode16(0));
        d.push(117);
        d.push((15 << 3) | 1);
        d.push(0);
        d.extend(encode16(300));
        d.extend(encode16(2400));
        d.extend([0, 0, 0]);
        d.extend(encode16(0));
        d.extend(encode16(0));
        let mut p = vec![13];
        p.extend(encode16(2));
        p.push(8);
        p.extend(&d);
        let (n, m) = mapping(&p).unwrap();
        assert_eq!(n, 2);
        let midi = m.midi.unwrap();
        assert_eq!(
            (midi.cc, midi.channel, midi.enabled, midi.max),
            (117, 15, true, 2400)
        );
        assert!(midi.view_change && !midi.ignore_when_bypassed);
        assert!(m.is_active());
    }

    #[test]
    fn truncated_strings_are_rejected() {
        let mut p = vec![0];
        p.extend(encode16(0));
        p.push(2);
        p.extend(b"Off\0On"); // second string has no terminator
        assert!(enum_strings(&p).is_none());
        let mut p = vec![0];
        p.extend(encode16(7));
        p.extend(encode16(0));
        p.extend(encode16(1));
        p.extend(encode16(0));
        p.push(0);
        p.extend(b"Out\0"); // flags byte missing
        assert!(param_info(&p).is_none());
        assert!(perf_item(&[2, 0, 0]).is_none(), "unknown perf item version");
    }

    #[test]
    fn short_payloads_never_panic() {
        for len in 0..40 {
            let p = vec![1u8; len];
            let _ = (
                slot_count(&p),
                preset_name(&p),
                algorithm_count(&p),
                parameter_count(&p),
                slot_header(&p),
                param_info(&p),
                all_values(&p),
                enum_strings(&p),
                pages(&p),
                output_mode_usage(&p),
                mapping(&p),
                perf_item(&p),
                bus_names(&p),
                bus_use(&p),
                unit_strings(&p),
                algorithm_info(&p),
                value_string(&p),
                setting_groups(&p),
                setting_info(&p),
                setting_value(&p, 0),
                setting_value(&p, setting_type::NAME),
                setting_value(&p, setting_type::BITS),
            );
        }
        assert!(preset_name(&[]).is_none());
        assert!(preset_name(b"NoNul").is_none());
        assert!(u16_at(&[0x04, 0x00, 0x00], 0).is_none()); // 65536 overflows u16
    }

    #[test]
    fn bus_use_long_and_short() {
        // LexiVerb reading Inputs 1–2 and adding to Outputs 7–8 (buses 19–20).
        let long = hex(concat!(
            "00",
            "03000000000000000000",
            "00003000000000000000",
            "00000000000000000000",
            "00030000000000000000",
            "00000030000000000000",
            "00000000000000000000",
        ));
        assert_eq!(
            bus_use(&long),
            Some((
                0,
                BusUse {
                    reads: 0b11,
                    writes: 0b11 << 18,
                    replaces: 0,
                    mapped: 0,
                }
            ))
        );
        // The short form (before fw 1.15): one bit up, 28 buses. Slot 2
        // replacing bus 3 and reading bus 1 through a CV mapping.
        let mut short = vec![2];
        for m in [0u64, 0b100, 0b100, 0, 0, 0b1] {
            let v = m << 1;
            short.extend((0..5).map(|i| ((v >> (7 * i)) & 0x7F) as u8));
        }
        assert_eq!(
            bus_use(&short),
            Some((
                2,
                BusUse {
                    reads: 0,
                    writes: 0b100,
                    replaces: 0b100,
                    mapped: 0b1,
                }
            ))
        );
        assert_eq!(bus_use(&short[..20]), None, "cut short");
    }
}
