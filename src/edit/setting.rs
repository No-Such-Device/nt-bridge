//! `set_setting`: which of the NT's settings a client means, and the `0x66`
//! write that gives it a value. Pure: the tracker sends it and reads back.

use super::{ascii, invalid, spec16, wire::Msg};
use crate::codec::{encode_u64_le, encode16};
use crate::model::Setting;
use crate::protocol::{SettingInfo, SettingValue, setting_flag, setting_type};
use crate::view::{ToolError, code};
use serde_json::json;

/// The setting that sets the SysEx ID the NT answers to.
pub const SYSEX_ID_SETTING: &str = "SysEx Device ID";

/// Which setting: its ID, or its name, with as much of its menu group in
/// front as tells it apart (`MIDI > CC changes view`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SettingRef {
    pub id: Option<u16>,
    pub name: Option<String>,
}

/// A value for `set_setting`.
#[derive(Debug, Clone, PartialEq)]
pub enum SettingInput {
    /// The number the NT stores.
    Number(i64),
    /// An option's label, a name, or a 64-bit set (`0xff`).
    Text(String),
}

/// What the setting should hold once the NT has the write.
#[derive(Debug, Clone, PartialEq)]
pub enum Want {
    Number(i32),
    Name(String),
    Bits(u64),
}

impl Want {
    pub fn held_by(&self, v: &SettingValue) -> bool {
        match self {
            Want::Number(n) => v.raw == Some(*n),
            // The NT pads names with spaces.
            Want::Name(s) => v.display.trim_end() == s.trim_end(),
            Want::Bits(b) => parse_bits(&v.display) == Some(*b),
        }
    }

    /// The number the setting now stores (an ID, for the SysEx ID).
    pub fn number(&self) -> Option<i32> {
        match self {
            Want::Number(n) => Some(*n),
            _ => None,
        }
    }
}

fn path(s: &Setting) -> String {
    s.group
        .iter()
        .chain(std::iter::once(&s.info.name))
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(" > ")
}

fn similar_settings<'a>(settings: &'a [Setting], want: &str) -> Vec<&'a Setting> {
    let mut hits: Vec<&Setting> = settings
        .iter()
        .filter(|s| {
            let full = path(s).to_lowercase();
            full.contains(want) || want.contains(&s.info.name.to_lowercase())
        })
        .collect();
    if hits.is_empty() {
        let words: Vec<&str> = want
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.len() >= 2)
            .collect();
        if !words.is_empty() {
            hits = settings
                .iter()
                .filter(|s| {
                    let full = path(s).to_lowercase();
                    words.iter().any(|w| full.contains(w))
                })
                .collect();
        }
    }
    hits.truncate(8);
    hits
}

/// The setting `r` names.
pub fn find<'a>(settings: &'a [Setting], r: &SettingRef) -> Result<&'a Setting, ToolError> {
    let by_id = match r.id {
        Some(id) => Some(settings.iter().find(|s| s.info.id == id).ok_or_else(|| {
            ToolError::new(
                code::NOT_FOUND,
                format!(
                    "the NT has no setting {id}; call show_settings to list valid IDs and names"
                ),
            )
        })?),
        None => None,
    };
    let Some(name) = r.name.as_deref() else {
        return by_id.ok_or_else(|| invalid("give either `id` or `name` (see show_settings)"));
    };
    let want = name
        .split('>')
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" > ")
        .to_lowercase();
    let named = |s: &&Setting| {
        let full = path(s).to_lowercase();
        full == want || full.ends_with(&format!(" > {want}"))
    };
    if let Some(s) = by_id {
        return if named(&s) {
            Ok(s)
        } else {
            let full = path(s);
            Err(invalid(format!(
                "setting {} is \"{full}\", not \"{name}\"; omit `name` or pass its exact name",
                s.info.id
            ))
            .with_current(json!({ "id": s.info.id, "name": full })))
        };
    }
    let found: Vec<&Setting> = settings.iter().filter(named).collect();
    match found[..] {
        [s] => Ok(s),
        [] => {
            let similar = similar_settings(settings, &want);
            if similar.is_empty() {
                Err(ToolError::new(
                    code::NOT_FOUND,
                    format!(
                        "the NT has no setting \"{name}\"; call show_settings to list valid settings"
                    ),
                ))
            } else {
                let hints = similar
                    .iter()
                    .take(5)
                    .map(|s| format!("{} (id {})", path(s), s.info.id))
                    .collect::<Vec<_>>()
                    .join(", ");
                let list: Vec<serde_json::Value> = similar
                    .iter()
                    .map(|s| json!({ "id": s.info.id, "name": path(s) }))
                    .collect();
                Err(ToolError::new(
                    code::NOT_FOUND,
                    format!(
                        "the NT has no setting \"{name}\"; similar: {hints} (or call show_settings)"
                    ),
                )
                .with_current(json!({ "similar": list })))
            }
        }
        _ => {
            let matches: Vec<serde_json::Value> = found
                .iter()
                .map(|s| json!({ "id": s.info.id, "name": path(s) }))
                .collect();
            Err(invalid(format!(
                "\"{name}\" matches {}; pass `id` or include the group prefix (e.g. \"{}\")",
                found
                    .iter()
                    .map(|s| format!("{} (id {})", path(s), s.info.id))
                    .collect::<Vec<_>>()
                    .join(", "),
                path(found[0])
            ))
            .with_current(json!({ "matches": matches })))
        }
    }
}

/// Refuse a setting the NT does not let be written, or that the Bridge
/// does not know how to write.
fn writable(info: &SettingInfo) -> Result<(), ToolError> {
    let known = setting_flag::RESTART | setting_flag::REBOOT | setting_flag::READ_ONLY;
    if info.flags & setting_flag::READ_ONLY != 0 || info.kind == setting_type::PATH {
        return Err(invalid(format!(
            "\"{}\" is read-only and cannot be changed with set_setting",
            info.name
        )));
    }
    if info.flags & !known != 0 || info.kind > setting_type::BITS {
        return Err(invalid(format!(
            "\"{}\" has a type or flags the Bridge does not know, so it is not written",
            info.name
        )));
    }
    Ok(())
}

fn parse_bits(s: &str) -> Option<u64> {
    let s = s.trim();
    if s.starts_with('+') {
        return None;
    }
    match s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        Some(hex) if !hex.starts_with('+') => u64::from_str_radix(hex, 16).ok(),
        Some(_) => None,
        None => s.parse().ok(),
    }
}

/// The `0x66` write that gives `info`'s setting `value`, and what it should
/// then hold.
pub fn write(info: &SettingInfo, value: &SettingInput) -> Result<(Msg, Want), ToolError> {
    writable(info)?;
    let mut p = encode16(info.id as i32).to_vec();
    let want = match info.kind {
        setting_type::NAME => {
            let SettingInput::Text(text) = value else {
                return Err(invalid(format!(
                    "\"{}\" is a text setting; pass `text` (up to {} printable ASCII characters) instead of `value`",
                    info.name,
                    info.max_length.max(0)
                )));
            };
            ascii(&info.name, text, info.max_length.max(0) as usize)?;
            p.extend(text.bytes());
            p.push(0);
            Want::Name(text.clone())
        }
        setting_type::BITS => {
            let bits = match value {
                SettingInput::Number(n) => u64::try_from(*n).ok(),
                SettingInput::Text(t) => parse_bits(t),
            }
            .ok_or_else(|| {
                invalid(format!(
                    "\"{}\" is a 64-bit bitmask; pass a non-negative `value` or hex `text` (e.g. \"0xff\")",
                    info.name
                ))
            })?;
            p.extend(encode_u64_le(bits));
            Want::Bits(bits)
        }
        _ => {
            let n = match value {
                SettingInput::Number(n) => *n,
                SettingInput::Text(t) => option(info, t)?,
            };
            if n < info.min as i64 || n > info.max as i64 {
                let mut cur = json!({
                    "min": info.min,
                    "max": info.max,
                    "default": info.default,
                });
                if !info.enums.is_empty() {
                    cur["options"] = json!(info.enums);
                }
                return Err(invalid(format!(
                    "\"{}\" takes {}–{} (default {})",
                    info.name, info.min, info.max, info.default
                ))
                .with_current(cur));
            }
            let n = i32::try_from(n).map_err(|_| {
                invalid(format!("\"{}\" value {n} does not fit 16 bits", info.name))
            })?;
            p.extend(spec16(n)?);
            Want::Number(n)
        }
    };
    Ok(((0x66, p), want))
}

/// An option's number from its label, or a number given as text.
fn option(info: &SettingInfo, text: &str) -> Result<i64, ToolError> {
    let t = text.trim();
    if let Some(i) = info
        .enums
        .iter()
        .position(|e| e.trim().eq_ignore_ascii_case(t))
    {
        return Ok(i as i64);
    }
    t.parse().map_err(|_| {
        if info.enums.is_empty() {
            invalid(format!(
                "\"{}\" takes a number ({}–{}); pass `value`",
                info.name, info.min, info.max
            ))
            .with_current(json!({
                "min": info.min,
                "max": info.max,
                "default": info.default,
            }))
        } else {
            invalid(format!(
                "\"{}\" has no option \"{t}\"; valid options: {}",
                info.name,
                info.enums.join(", ")
            ))
            .with_current(json!({ "options": info.enums }))
        }
    })
}

/// `0x67` action 0: save the settings as they stand, so they survive a
/// power cycle. The NT does not answer it.
pub fn save() -> Msg {
    (0x67, vec![0])
}

/// `0x67` action 2: put every setting back as last saved (an unsaved
/// SysEx ID included). The NT does not answer it.
pub fn revert() -> Msg {
    (0x67, vec![2])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(id: u16, name: &str, kind: u8, flags: u8, enums: &[&str]) -> SettingInfo {
        SettingInfo {
            id,
            name: name.into(),
            kind,
            unit: if enums.is_empty() { 0 } else { 1 },
            flags,
            min: 0,
            max: if enums.is_empty() {
                126
            } else {
                enums.len() as i32 - 1
            },
            default: 0,
            max_length: 21,
            enums: enums.iter().map(|e| e.to_string()).collect(),
        }
    }

    fn setting(i: SettingInfo, group: &[&str]) -> Setting {
        Setting {
            info: i,
            group: group.iter().map(|g| g.to_string()).collect(),
            value: SettingValue {
                raw: Some(0),
                display: "0".into(),
            },
        }
    }

    #[test]
    fn found_by_id_name_or_group_and_name() {
        let all = vec![
            setting(
                info(35, "CC changes view", 0, 0, &["Off", "On"]),
                &["Settings", "MIDI"],
            ),
            setting(
                info(54, "CC changes view", 0, 0, &["Off", "On"]),
                &["Settings", "I2C"],
            ),
            setting(
                info(41, "SysEx Device ID", 0, 0, &[]),
                &["Settings", "MIDI"],
            ),
        ];
        let r = |id: Option<u16>, name: Option<&str>| SettingRef {
            id,
            name: name.map(String::from),
        };
        assert_eq!(find(&all, &r(Some(41), None)).unwrap().info.id, 41);
        assert_eq!(
            find(&all, &r(None, Some("sysex device id")))
                .unwrap()
                .info
                .id,
            41
        );
        assert_eq!(
            find(&all, &r(None, Some("I2C>CC changes view")))
                .unwrap()
                .info
                .id,
            54
        );
        assert_eq!(
            find(&all, &r(None, Some("Settings > MIDI > CC changes view")))
                .unwrap()
                .info
                .id,
            35
        );
        let two = find(&all, &r(None, Some("CC changes view"))).unwrap_err();
        assert!(
            two.message.contains("id 35") && two.message.contains("id 54"),
            "{}",
            two.message
        );
        // Part of a word is not a group.
        assert_eq!(
            find(&all, &r(None, Some("IDI > CC changes view")))
                .unwrap_err()
                .code,
            code::NOT_FOUND
        );
        assert!(find(&all, &r(Some(41), Some("CC changes view"))).is_err());
        assert_eq!(
            find(&all, &r(Some(99), None)).unwrap_err().code,
            code::NOT_FOUND
        );
        assert!(find(&all, &r(None, None)).is_err());
    }

    #[test]
    fn numbers_and_options() {
        let rate = info(
            25,
            "Sample rate",
            3,
            setting_flag::RESTART,
            &["32kHz", "44.1kHz", "48kHz"],
        );
        let ((cmd, p), want) = write(&rate, &SettingInput::Text("44.1khz".into())).unwrap();
        assert_eq!((cmd, p), (0x66, vec![0, 0, 25, 0, 0, 1]));
        assert_eq!(want, Want::Number(1));
        assert!(want.held_by(&SettingValue {
            raw: Some(1),
            display: "44.1kHz".into()
        }));
        assert_eq!(
            write(&rate, &SettingInput::Number(2)).unwrap().1,
            Want::Number(2)
        );
        let e = write(&rate, &SettingInput::Number(3)).unwrap_err();
        assert!(e.message.contains("0–2"), "{}", e.message);
        let e = write(&rate, &SettingInput::Text("50kHz".into())).unwrap_err();
        assert!(e.message.contains("32kHz, 44.1kHz, 48kHz"), "{}", e.message);
        assert_eq!(
            e.current.unwrap()["options"],
            serde_json::json!(["32kHz", "44.1kHz", "48kHz"])
        );
        let padded = info(26, "Padded", 0, 0, &["Off ", " On "]);
        assert_eq!(
            write(&padded, &SettingInput::Text("on".into())).unwrap().1,
            Want::Number(1)
        );
        // Labels are indexed by the value, whatever the minimum.
        let mut from_one = info(5, "From one", 0, 0, &["A", "B", "C"]);
        from_one.min = 1;
        assert_eq!(
            write(&from_one, &SettingInput::Text("B".into())).unwrap().1,
            Want::Number(1)
        );
        assert!(write(&from_one, &SettingInput::Text("A".into())).is_err());
        let id = info(41, "SysEx Device ID", 0, 0, &[]);
        assert_eq!(
            write(&id, &SettingInput::Text("5".into())).unwrap().1,
            Want::Number(5)
        );
        assert!(write(&id, &SettingInput::Text("five".into())).is_err());
        assert!(write(&id, &SettingInput::Number(-1)).is_err());
    }

    #[test]
    fn names_bits_and_what_is_not_written() {
        let author = info(61, "Author name", setting_type::NAME, 0, &[]);
        let ((_, p), want) = write(&author, &SettingInput::Text("Abc".into())).unwrap();
        assert_eq!(p, [0, 0, 61, b'A', b'b', b'c', 0]);
        assert!(want.held_by(&SettingValue {
            raw: None,
            display: "Abc   ".into()
        }));
        assert!(write(&author, &SettingInput::Number(1)).is_err());
        assert!(write(&author, &SettingInput::Text("x".repeat(22))).is_err());

        let enables = info(30, "Channel enables", setting_type::BITS, 0, &[]);
        let ((_, p), want) =
            write(&enables, &SettingInput::Text("0x8000000000000081".into())).unwrap();
        assert_eq!(p, [0, 0, 30, 1, 1, 0, 0, 0, 0, 0, 0, 0, 1]);
        assert!(want.held_by(&SettingValue {
            raw: None,
            display: "0x8000000000000081".into()
        }));
        assert_eq!(
            write(&enables, &SettingInput::Number(255)).unwrap().1,
            Want::Bits(255)
        );
        assert!(write(&enables, &SettingInput::Number(-1)).is_err());
        assert!(write(&enables, &SettingInput::Text("+10".into())).is_err());
        assert!(write(&enables, &SettingInput::Text("0x+ff".into())).is_err());

        let folder = info(
            56,
            "Audio recordings folder",
            setting_type::PATH,
            setting_flag::READ_ONLY,
            &[],
        );
        assert!(write(&folder, &SettingInput::Text("/x".into())).is_err());
        let locked = info(1, "Locked", 0, setting_flag::READ_ONLY, &[]);
        assert!(write(&locked, &SettingInput::Number(1)).is_err());
        let odd = info(2, "Odd", 0, 8, &[]);
        assert!(write(&odd, &SettingInput::Number(1)).is_err());
        let future = info(3, "Future", 7, 0, &[]);
        assert!(write(&future, &SettingInput::Number(1)).is_err());
        // Restart and reboot flags do not stop a write.
        let reboot = info(4, "Mode", 0, setting_flag::REBOOT, &["A", "B"]);
        assert!(write(&reboot, &SettingInput::Text("B".into())).is_ok());
        assert_eq!(save(), (0x67, vec![0]));
    }

    #[test]
    fn find_errors_suggest_similar_and_ambiguous_settings() {
        let all = vec![
            setting(
                info(35, "CC changes view", 0, 0, &["Off", "On"]),
                &["Settings", "MIDI"],
            ),
            setting(
                info(54, "CC changes view", 0, 0, &["Off", "On"]),
                &["Settings", "I2C"],
            ),
            setting(
                info(41, "SysEx Device ID", 0, 0, &[]),
                &["Settings", "MIDI"],
            ),
        ];
        let r = |id: Option<u16>, name: Option<&str>| SettingRef {
            id,
            name: name.map(String::from),
        };
        let e = find(&all, &r(None, Some("sysex"))).unwrap_err();
        assert_eq!(e.code, code::NOT_FOUND);
        assert!(
            e.message.contains("SysEx Device ID (id 41)"),
            "{}",
            e.message
        );
        assert_eq!(
            e.current.unwrap()["similar"],
            json!([{ "id": 41, "name": "Settings > MIDI > SysEx Device ID" }])
        );

        let e = find(&all, &r(None, Some("CC changes view"))).unwrap_err();
        assert_eq!(e.code, code::INVALID);
        assert_eq!(e.current.unwrap()["matches"].as_array().unwrap().len(), 2);

        let e = find(&all, &r(Some(41), Some("Wrong"))).unwrap_err();
        assert_eq!(e.code, code::INVALID);
        assert_eq!(e.current.unwrap()["id"], json!(41));
    }
}
