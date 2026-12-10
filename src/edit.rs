//! Edits (spec §6, §8): what a client may change, the SysEx that does it,
//! and how a mapping is changed without losing bits we do not understand.
//! Pure: the tracker sends these and reads back.

use crate::codec::encode16;
use crate::protocol::VisualStyle;
use crate::view::{Expect, ParamRef, ToolError, code};
use schemars::JsonSchema;
use serde::Deserialize;

pub mod setting;

/// A value for `set_parameter`.
#[derive(Debug, Clone, PartialEq)]
pub enum ValueSpec {
    /// The raw number the NT stores.
    Raw(i32),
    /// As displayed, before power-of-ten scaling (e.g. 72.5 for 725).
    Scaled(f64),
    /// An enum string, or the text of a text-input parameter.
    Text(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MappingKind {
    Cv,
    Midi,
    I2c,
    PerfPage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MidiType {
    Cc,
    NoteMomentary,
    NoteToggle,
    Cc14BitLow,
    Cc14BitHigh,
    PitchBend,
    ChannelPressure,
}

impl MidiType {
    fn code(self) -> u8 {
        self as u8
    }
}

/// `set_mapping`'s fields. Anything omitted keeps its current value.
#[derive(Debug, Clone, Default, PartialEq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MappingFields {
    /// CV: where the input bus is read: 0 = as it is just before this slot,
    /// 1 = the module's inputs, n ≥ 2 = the outputs of slot n−2. The NT
    /// keeps it pointing at the same slot through moves.
    pub source: Option<u8>,
    /// CV: the bus to read, 0 = none (unmapped).
    pub input: Option<u8>,
    /// CV: unipolar.
    pub unipolar: Option<bool>,
    /// CV: gate.
    pub gate: Option<bool>,
    /// CV: volts for the full range.
    pub volts: Option<u8>,
    /// CV: signed delta, -32768–32767 (negative values invert modulation).
    pub delta: Option<i16>,
    /// MIDI: channel 0–15.
    pub channel: Option<u8>,
    /// MIDI: CC or note number 0–127; I2C: control 0–255.
    pub cc: Option<u16>,
    /// MIDI: what the mapping responds to.
    pub midi_type: Option<MidiType>,
    /// MIDI, I2C, perf page: on or off.
    pub enabled: Option<bool>,
    /// MIDI, I2C: symmetric.
    pub symmetric: Option<bool>,
    /// MIDI: relative.
    pub relative: Option<bool>,
    /// MIDI, I2C, perf page: range minimum.
    pub min: Option<i32>,
    /// MIDI, I2C, perf page: range maximum.
    pub max: Option<i32>,
    /// MIDI: show the parameter when it changes.
    pub view_change: Option<bool>,
    /// MIDI, I2C: ignore while the algorithm is bypassed.
    pub ignore_when_bypassed: Option<bool>,
    /// Perf page: item 0–29.
    pub item: Option<u8>,
    /// Perf page: upper label, up to 14 printable ASCII characters.
    pub upper_label: Option<String>,
    /// Perf page: lower label, up to 14 printable ASCII characters.
    pub lower_label: Option<String>,
}

impl MappingKind {
    pub fn as_str(self) -> &'static str {
        match self {
            MappingKind::Cv => "cv",
            MappingKind::Midi => "midi",
            MappingKind::I2c => "i2c",
            MappingKind::PerfPage => "perf_page",
        }
    }

    pub fn allowed_fields(self) -> &'static [&'static str] {
        match self {
            MappingKind::Cv => &["source", "input", "unipolar", "gate", "volts", "delta"],
            MappingKind::Midi => &[
                "channel",
                "cc",
                "midi_type",
                "enabled",
                "symmetric",
                "relative",
                "min",
                "max",
                "view_change",
                "ignore_when_bypassed",
            ],
            MappingKind::I2c => &[
                "cc",
                "enabled",
                "symmetric",
                "min",
                "max",
                "ignore_when_bypassed",
            ],
            MappingKind::PerfPage => &[
                "item",
                "enabled",
                "min",
                "max",
                "upper_label",
                "lower_label",
            ],
        }
    }
}

impl MappingFields {
    /// Validate that at least one field is set and every set field belongs to `kind`.
    pub fn validate(&self, kind: MappingKind) -> Result<(), ToolError> {
        let allowed = kind.allowed_fields();
        let kind_name = kind.as_str();
        let current = || {
            serde_json::json!({
                "kind": kind_name,
                "allowed_fields": allowed,
            })
        };
        if *self == MappingFields::default() {
            return Err(invalid(format!(
                "give at least one `{kind_name}` mapping field: {}",
                allowed.join(", ")
            ))
            .with_current(current()));
        }
        let wrong = misplaced(kind, self);
        if !wrong.is_empty() {
            return Err(invalid(format!(
                "not valid for a `{kind_name}` mapping: {}; allowed fields for `{kind_name}`: {}",
                wrong.join(", "),
                allowed.join(", ")
            ))
            .with_current(current()));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DisplayMode {
    Parameters,
    AlgorithmUi,
    Overview,
    OverviewVus,
}

/// One remote-control action (`0x78`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Remote {
    Press(u8),
    Release(u8),
    Turn { encoder: u8, delta: i32 },
    Pot { pot: u8, value: u16 },
}

/// A visual style change: omitted fields keep the slot's current values
/// (merged in the tracker, against the model as it is when the edit runs).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct StylePatch {
    pub left_indent: Option<u8>,
    pub right_indent: Option<u8>,
    pub line_above: Option<bool>,
    pub line_below: Option<bool>,
    pub bracket: Option<u8>,
}

impl StylePatch {
    /// The style this patch makes of `current`.
    pub fn apply(&self, current: Option<VisualStyle>) -> Result<VisualStyle, ToolError> {
        let c = current.unwrap_or(VisualStyle {
            left_indent: 0,
            right_indent: 0,
            line_above: false,
            line_below: false,
            bracket: 0,
        });
        let style = VisualStyle {
            left_indent: self.left_indent.unwrap_or(c.left_indent),
            right_indent: self.right_indent.unwrap_or(c.right_indent),
            line_above: self.line_above.unwrap_or(c.line_above),
            line_below: self.line_below.unwrap_or(c.line_below),
            bracket: self.bracket.unwrap_or(c.bracket),
        };
        // The NT's header carries indents 0–15 (`protocol::slot_header`).
        if style.left_indent > 15 || style.right_indent > 15 {
            return Err(invalid("`left_indent` and `right_indent` must be 0–15"));
        }
        if style.bracket > 127 {
            return Err(invalid("`bracket` must be 0–127"));
        }
        Ok(style)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Edit {
    SetParameter {
        slot: usize,
        parameter: ParamRef,
        value: ValueSpec,
        expect_value: Option<i32>,
    },
    SetMapping {
        slot: usize,
        parameter: ParamRef,
        kind: MappingKind,
        fields: MappingFields,
    },
    RenameSlot {
        slot: usize,
        name: String,
    },
    SetVisualStyle {
        slot: usize,
        style: StylePatch,
    },
    AddAlgorithm {
        guid: String,
        specifications: Option<Vec<i32>>,
        position: Option<usize>,
    },
    RemoveAlgorithm {
        slot: usize,
    },
    MoveAlgorithm {
        slot: usize,
        to: usize,
    },
    RespecifyAlgorithm {
        slot: usize,
        specifications: Vec<i32>,
    },
    RenamePreset {
        name: String,
    },
    LoadPreset {
        path: String,
        append: bool,
    },
    NewPreset,
    RenameBus {
        bus: usize,
        name: String,
    },
    SavePreset {
        overwrite: bool,
    },
    SetDisplayMode {
        mode: DisplayMode,
    },
    RemoteControl {
        action: Remote,
    },
    /// Give one of the NT's own settings a value; `save` keeps every
    /// setting as it then stands through a power cycle.
    SetSetting {
        setting: setting::SettingRef,
        value: setting::SettingInput,
        save: bool,
    },
    /// Put every setting back as last saved (`0x67` action 2).
    RevertSettings,
    /// Show a parameter on the NT's display (`0x4A`).
    FocusParameter {
        slot: usize,
        parameter: ParamRef,
    },
    /// Wake the NT's display from its screensaver (`0x07`).
    Wake,
    /// Send Scala tuning files' text (`0x11` .scl, `0x12` .kbm), for the
    /// NT's microtuning "From SysEx".
    SendTuning {
        scl: Option<String>,
        kbm: Option<String>,
    },
    /// Write a plug-in to `/programs/plug-ins/<filename>`, rescan, and read
    /// the library again.
    InstallPlugin {
        filename: String,
        bytes: Vec<u8>,
        overwrite: bool,
    },
    /// Load a plug-in into memory (`0x38`) without adding it to the preset, so
    /// its specifications and memory requirements can be inspected first.
    LoadPlugin {
        guid: String,
    },
}

impl Edit {
    /// The slot an `expect` refers to.
    pub fn slot(&self) -> Option<usize> {
        match self {
            Edit::SetParameter { slot, .. }
            | Edit::SetMapping { slot, .. }
            | Edit::FocusParameter { slot, .. }
            | Edit::RenameSlot { slot, .. }
            | Edit::SetVisualStyle { slot, .. }
            | Edit::RemoveAlgorithm { slot }
            | Edit::MoveAlgorithm { slot, .. }
            | Edit::RespecifyAlgorithm { slot, .. } => Some(*slot),
            _ => None,
        }
    }
    /// Where each of `len` slots ends up after this edit: the slot renumbering
    /// a structural edit makes, for `routing::changed`.
    pub fn renumbering(&self, len: usize) -> Vec<Option<usize>> {
        let mut order: Vec<Option<usize>> = (0..len).map(Some).collect();
        match *self {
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
}
#[derive(Debug, Clone)]
pub struct EditRequest {
    /// Names the request in change events (`source: client`).
    pub request: String,
    pub expect: Option<Expect>,
    pub edit: Edit,
}

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::new(code::INVALID, message)
}

/// Printable ASCII of at most `max` characters (the NT's names).
pub fn ascii(what: &str, s: &str, max: usize) -> Result<(), ToolError> {
    if s.bytes().any(|b| !(0x20..=0x7E).contains(&b)) {
        return Err(invalid(format!("{what} may contain only printable ASCII")));
    }
    if s.len() > max {
        return Err(invalid(format!("{what} may be at most {max} characters")));
    }
    Ok(())
}

fn cstring(s: &str) -> Vec<u8> {
    assert!(
        s.bytes().all(|b| (1..0x80).contains(&b)),
        "SysEx string must be 7-bit ASCII without embedded NUL"
    );
    let mut v = Vec::with_capacity(s.len() + 1);
    v.extend_from_slice(s.as_bytes());
    v.push(0);
    v
}

pub(crate) fn spec16(v: i32) -> Result<[u8; 3], ToolError> {
    if !(-0x8000..=0x7FFF).contains(&v) {
        return Err(invalid(format!(
            "{v} does not fit signed 16-bit range (-32768–32767)"
        )));
    }
    Ok(encode16(v))
}

pub fn slot7(slot: usize) -> Result<u8, ToolError> {
    u8::try_from(slot)
        .ok()
        .filter(|s| *s < 0x80)
        .ok_or_else(|| invalid(format!("slot {slot} is out of range")))
}

/// The largest Scala file `send_tuning` sends. Scala files are text of a
/// few kilobytes; the NT's own limit for them is not known.
pub const TUNING_MAX: usize = 64 * 1024;

/// The SysEx commands (command byte, payload).
pub mod wire {
    use super::*;

    pub type Msg = (u8, Vec<u8>);

    pub fn set_value(slot: u8, parameter: u16, value: i32) -> Result<Msg, ToolError> {
        if slot >= 0x80 {
            return Err(invalid(format!("slot {slot} is out of range")));
        }
        let mut p = vec![slot];
        p.extend(encode16(parameter as i32));
        p.extend(spec16(value)?);
        Ok((0x46, p))
    }

    pub fn focus(slot: u8, parameter: u16) -> Msg {
        assert!(slot < 0x80, "slot byte must be 7-bit");
        let mut p = vec![slot];
        p.extend(encode16(parameter as i32));
        (0x4A, p)
    }

    pub fn wake() -> Msg {
        (0x07, vec![])
    }

    /// A Scala file's text for `0x11` (.scl) or `0x12` (.kbm): a 0, then
    /// the text, as Expert Sleepers' Scala tool sends it. 7-bit text only.
    pub fn tuning(cmd: u8, text: &str) -> Result<Msg, ToolError> {
        if text.len() > TUNING_MAX {
            return Err(invalid(format!(
                "a Scala file of {} bytes is over the {TUNING_MAX}-byte limit",
                text.len()
            )));
        }
        if text.trim().is_empty() {
            return Err(invalid(
                "Scala file is empty; provide a .scl or .kbm file body in `scl` or `kbm`",
            ));
        }
        if !text
            .bytes()
            .all(|b| (0x20..0x7F).contains(&b) || matches!(b, b'\n' | b'\r' | b'\t'))
        {
            return Err(invalid(
                "Scala files must be printable ASCII text (spaces, tabs, and newlines allowed)",
            ));
        }
        let mut p = vec![0];
        p.extend(text.as_bytes());
        Ok((cmd, p))
    }

    pub fn set_string(slot: u8, parameter: u16, text: &str) -> Msg {
        assert!(slot < 0x80, "slot byte must be 7-bit");
        let mut p = vec![slot];
        p.extend(encode16(parameter as i32));
        p.extend(cstring(text));
        (0x53, p)
    }

    pub fn slot_name(slot: u8, name: &str) -> Msg {
        assert!(slot < 0x80, "slot byte must be 7-bit");
        let mut p = vec![slot];
        p.extend(cstring(name));
        (0x51, p)
    }

    pub fn visual_style(slot: u8, s: &VisualStyle) -> Msg {
        assert!(slot < 0x80, "slot byte must be 7-bit");
        (
            0x54,
            vec![
                slot,
                1,
                s.left_indent & 0x7F,
                s.right_indent & 0x7F,
                u8::from(s.line_above),
                u8::from(s.line_below),
                s.bracket & 0x7F,
            ],
        )
    }

    pub fn add(guid: &str, specifications: &[i32]) -> Result<Msg, ToolError> {
        let mut p = guid_bytes(guid)?;
        for v in specifications {
            p.extend(spec16(*v)?);
        }
        Ok((0x32, p))
    }

    pub fn load_plugin(guid: &str) -> Result<Msg, ToolError> {
        Ok((0x38, guid_bytes(guid)?))
    }

    pub fn remove(slot: u8) -> Msg {
        assert!(slot < 0x80, "slot byte must be 7-bit");
        (0x33, vec![slot])
    }

    pub fn move_to(slot: u8, to: u8) -> Msg {
        assert!(slot < 0x80 && to < 0x80, "slot bytes must be 7-bit");
        (0x37, vec![slot, to])
    }

    pub fn respecify(slot: u8, specifications: &[i32]) -> Result<Msg, ToolError> {
        if slot >= 0x80 {
            return Err(invalid(format!("slot {slot} is out of range")));
        }
        let n = u8::try_from(specifications.len())
            .ok()
            .filter(|n| *n < 0x80)
            .ok_or_else(|| invalid("too many specifications"))?;
        let mut p = vec![slot, n];
        for v in specifications {
            p.extend(spec16(*v)?);
        }
        Ok((0x3A, p))
    }

    pub fn preset_name(name: &str) -> Msg {
        (0x47, cstring(name))
    }

    pub fn load_preset(path: &str, append: bool) -> Msg {
        let mut p = vec![u8::from(append)];
        p.extend(cstring(path));
        (0x34, p)
    }

    /// `0x04`: set the NT's clock to `secs` since 1970, 32 bits as five
    /// 7-bit groups, most significant first. The NT has no time zone: it
    /// stamps files with the time as sent, so send local time.
    pub fn set_clock(secs: u32) -> Msg {
        (
            0x04,
            vec![
                (secs >> 28) as u8 & 0x0F,
                (secs >> 21) as u8 & 0x7F,
                (secs >> 14) as u8 & 0x7F,
                (secs >> 7) as u8 & 0x7F,
                secs as u8 & 0x7F,
            ],
        )
    }

    /// Now on this computer's clock, as local time counted from 1970 as if
    /// it were UTC: what the NT's clock is set to.
    pub fn local_now() -> u32 {
        let now = chrono::Local::now();
        (now.timestamp() + now.offset().local_minus_utc() as i64) as u32
    }

    pub fn new_preset() -> Msg {
        (0x35, vec![])
    }

    /// Option 1 never overwrites, 2 always does. 0 (prompt on the module)
    /// is never sent.
    pub fn save_preset(overwrite: bool) -> Msg {
        (0x36, vec![if overwrite { 2 } else { 1 }])
    }

    /// `bus` from 1. An empty name restores the default.
    pub fn bus_name(bus: u8, name: &str) -> Msg {
        assert!(bus < 0x80, "bus byte must be 7-bit");
        let mut p = vec![1, 1, bus];
        p.extend(cstring(name));
        (0x5A, p)
    }

    pub fn display_mode(mode: DisplayMode) -> Msg {
        (0x20, vec![mode as u8])
    }

    /// One remote action; a large encoder turn becomes several messages.
    pub fn remote(action: Remote) -> Result<Vec<Msg>, ToolError> {
        Ok(match action {
            Remote::Press(i) if i <= 8 => vec![(0x78, vec![0x01, i])],
            Remote::Release(i) if i <= 8 => vec![(0x78, vec![0x02, i])],
            Remote::Turn { encoder, delta } if encoder <= 1 => {
                if delta == 0 || !(-6400..=6400).contains(&delta) {
                    return Err(invalid(
                        "encoder `amount` must be non-zero in -6400..=6400 steps",
                    ));
                }
                let mut out = Vec::new();
                let mut left = delta;
                while left != 0 {
                    let step = left.clamp(-64, 63);
                    out.push((0x78, vec![0x03, encoder, (step as u8) & 0x7F]));
                    left -= step;
                }
                out
            }
            Remote::Pot { pot, value } if pot <= 2 && value <= 4095 => {
                vec![(
                    0x78,
                    vec![0x04, pot, (value & 0x7F) as u8, (value >> 7) as u8],
                )]
            }
            Remote::Press(_) | Remote::Release(_) => {
                return Err(invalid("button `index` must be 0–8"));
            }
            Remote::Turn { .. } => return Err(invalid("encoder `index` must be 0–1")),
            Remote::Pot { .. } => {
                return Err(invalid("pot `index` must be 0–2 and `amount` 0–4095"));
            }
        })
    }

    fn guid_bytes(guid: &str) -> Result<Vec<u8>, ToolError> {
        if guid.len() != 4 || !guid.bytes().all(|b| (0x20..0x7F).contains(&b)) {
            return Err(invalid(format!("\"{guid}\" is not a 4-character GUID")));
        }
        Ok(guid.bytes().collect())
    }

    /// `0x4D`/`0x4E`/`0x4F`: one section of a mapping.
    pub fn mapping(slot: u8, parameter: u16, kind: MappingKind, version: u8, raw: &[u8]) -> Msg {
        assert!(
            slot < 0x80 && version < 0x80,
            "mapping header bytes must be 7-bit"
        );
        let (cmd, range) = match kind {
            MappingKind::Cv => (0x4D, 0..7),
            MappingKind::Midi => (0x4E, 7..16),
            MappingKind::I2c | MappingKind::PerfPage => (0x4F, 16..25),
        };
        let slice = &raw[range];
        assert!(
            slice.iter().all(|&b| b < 0x80),
            "mapping payload bytes must be 7-bit"
        );
        let mut p = vec![slot];
        p.extend(encode16(parameter as i32));
        p.push(version);
        p.extend(slice);
        (cmd, p)
    }

    /// `0x58`: a performance page item. `None` clears it.
    pub fn perf_item(
        index: u8,
        item: Option<(u8, u16, i32, i32, &str, &str)>,
    ) -> Result<Msg, ToolError> {
        if index >= 0x80 {
            return Err(invalid(format!("perf item {index} is out of range")));
        }
        let mut p = vec![1, index];
        match item {
            None => p.push(0),
            Some((slot, parameter, min, max, upper, lower)) => {
                if slot >= 0x80 {
                    return Err(invalid(format!("slot {slot} is out of range")));
                }
                p.extend([1, slot]);
                p.extend(encode16(parameter as i32));
                p.extend(spec16(min)?);
                p.extend(spec16(max)?);
                p.extend(cstring(upper));
                p.extend(cstring(lower));
            }
        }
        Ok((0x58, p))
    }
}

/// Bytes of the 25-byte v6+ mapping layout touched by each kind.
pub fn section(kind: MappingKind) -> std::ops::Range<usize> {
    match kind {
        MappingKind::Cv => 0..7,
        MappingKind::Midi => 7..16,
        MappingKind::I2c | MappingKind::PerfPage => 16..25,
    }
}

fn put16(raw: &mut [u8], at: usize, v: i32) -> Result<(), ToolError> {
    raw[at..at + 3].copy_from_slice(&spec16(v)?);
    Ok(())
}

fn bit(byte: &mut u8, mask: u8, on: Option<bool>) {
    if let Some(on) = on {
        if on {
            *byte |= mask;
        } else {
            *byte &= !mask;
        }
    }
}

/// Apply `f` to a mapping's 25 bytes (version 6 or later), keeping every
/// bit `f` does not name. Returns the new bytes.
pub fn change_mapping(
    version: u8,
    raw: &[u8],
    kind: MappingKind,
    f: &MappingFields,
) -> Result<Vec<u8>, ToolError> {
    if version < 6 || raw.len() < 25 {
        return Err(ToolError::new(
            code::NT_ERROR,
            format!("mapping layout version {version} is not supported"),
        ));
    }
    let mut d = raw[..25].to_vec();
    let v8 = version >= 8;
    match kind {
        MappingKind::Cv => {
            for (v, at, what) in [
                (f.source, 0, "source"),
                (f.input, 1, "input"),
                (f.volts, 3, "volts"),
            ] {
                if let Some(v) = v {
                    if v > 127 {
                        return Err(invalid(format!("`{what}` must be 0–127")));
                    }
                    d[at] = v;
                }
            }
            bit(&mut d[2], 1, f.unipolar);
            bit(&mut d[2], 2, f.gate);
            if let Some(delta) = f.delta {
                d[4..7].copy_from_slice(&encode16(delta as i32));
            }
        }
        MappingKind::Midi => {
            if let Some(cc) = f.cc {
                if cc > 127 {
                    return Err(invalid("`cc` (MIDI CC or note) must be 0–127"));
                }
                d[7] = cc as u8;
            }
            bit(&mut d[8], 1, f.enabled);
            bit(&mut d[8], 2, f.symmetric);
            if let Some(ch) = f.channel {
                if ch > 15 {
                    return Err(invalid(
                        "`channel` must be 0–15 (0-based MIDI channels 1–16)",
                    ));
                }
                d[8] = (d[8] & !0x78) | (ch << 3);
            }
            if v8 {
                // Stored inverted: bit 2 set means "no view change".
                bit(&mut d[8], 4, f.view_change.map(|v| !v));
                bit(&mut d[9], 2, f.ignore_when_bypassed);
            } else if f.view_change.is_some() || f.ignore_when_bypassed.is_some() {
                return Err(invalid(format!(
                    "view_change and ignore_when_bypassed require mapping layout version 8 or later (NT reports {version})"
                )));
            }
            bit(&mut d[9], 1, f.relative);
            if let Some(t) = f.midi_type {
                d[9] = (d[9] & 0x03) | (t.code() << 2);
                if matches!(t, MidiType::PitchBend | MidiType::ChannelPressure) {
                    d[7] = 0;
                    d[9] &= !1;
                }
            }
            if let Some(m) = f.min {
                put16(&mut d, 10, m)?;
            }
            if let Some(m) = f.max {
                put16(&mut d, 13, m)?;
            }
        }
        MappingKind::I2c => {
            if let Some(cc) = f.cc {
                if cc > 255 {
                    return Err(invalid("`cc` (I2C control) must be 0–255"));
                }
                d[16] = (cc & 0x7F) as u8;
                d[17] = (d[17] & !1) | (cc >> 7) as u8;
            }
            bit(&mut d[18], 1, f.enabled);
            bit(&mut d[18], 2, f.symmetric);
            if v8 {
                bit(&mut d[18], 4, f.ignore_when_bypassed);
            } else if f.ignore_when_bypassed.is_some() {
                return Err(invalid(format!(
                    "ignore_when_bypassed requires mapping layout version 8 or later (NT reports {version})"
                )));
            }
            if let Some(m) = f.min {
                put16(&mut d, 19, m)?;
            }
            if let Some(m) = f.max {
                put16(&mut d, 22, m)?;
            }
        }
        MappingKind::PerfPage => return Err(invalid("perf page items are not in 0x4B")),
    }
    Ok(d)
}

/// Fields that do not apply to `kind`, so a caller learns they were ignored.
pub fn misplaced(kind: MappingKind, f: &MappingFields) -> Vec<&'static str> {
    let mut out = Vec::new();
    let mut not = |set: bool, name: &'static str| {
        if set {
            out.push(name);
        }
    };
    let cv = kind == MappingKind::Cv;
    let midi = kind == MappingKind::Midi;
    let i2c = kind == MappingKind::I2c;
    let perf = kind == MappingKind::PerfPage;
    not(!cv && f.source.is_some(), "source");
    not(!cv && f.input.is_some(), "input");
    not(!cv && f.unipolar.is_some(), "unipolar");
    not(!cv && f.gate.is_some(), "gate");
    not(!cv && f.volts.is_some(), "volts");
    not(!cv && f.delta.is_some(), "delta");
    not(!midi && f.channel.is_some(), "channel");
    not(!(midi || i2c) && f.cc.is_some(), "cc");
    not(!midi && f.midi_type.is_some(), "midi_type");
    not(cv && f.enabled.is_some(), "enabled");
    not(!(midi || i2c) && f.symmetric.is_some(), "symmetric");
    not(!midi && f.relative.is_some(), "relative");
    not(cv && (f.min.is_some() || f.max.is_some()), "min/max");
    not(!midi && f.view_change.is_some(), "view_change");
    not(
        !(midi || i2c) && f.ignore_when_bypassed.is_some(),
        "ignore_when_bypassed",
    );
    not(!perf && f.item.is_some(), "item");
    not(!perf && f.upper_label.is_some(), "upper_label");
    not(!perf && f.lower_label.is_some(), "lower_label");
    out
}

#[cfg(test)]
mod tests;
