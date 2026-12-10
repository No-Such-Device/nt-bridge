//! What the read tools show (spec §8): JSON views of an NT model, with
//! display text, parameter addressing, `expect` checks, paging and the
//! structured errors. Pure functions over the model; no I/O.

use crate::model::{Changes, NtModel, Slot, Source};
use crate::protocol::{LibraryEntry, io, unit};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value, json};

/// A structured tool error: `{code, message, current?}`.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolError {
    pub code: &'static str,
    pub message: String,
    pub current: Option<Value>,
}

pub mod code {
    pub const NOT_FOUND: &str = "not_found";
    pub const STALE_EXPECTATION: &str = "stale_expectation";
    pub const NT_ABSENT: &str = "nt_absent";
    pub const NT_UNRESPONSIVE: &str = "nt_unresponsive";
    pub const NT_UNSUPPORTED: &str = "nt_unsupported";
    pub const NT_ERROR: &str = "nt_error";
    pub const NOT_CONFIRMED: &str = "not_confirmed";
    pub const TOO_LARGE: &str = "too_large";
    /// A request the Bridge cannot send as asked (bad range, wrong kind).
    pub const INVALID: &str = "invalid_argument";
}

impl ToolError {
    pub fn from_session(e: &crate::session::SessionError) -> ToolError {
        use crate::session::SessionError;
        let c = match e {
            SessionError::Timeout | SessionError::Unresponsive => code::NT_UNRESPONSIVE,
            SessionError::Closed => code::NT_ABSENT,
            _ => code::NT_ERROR,
        };
        ToolError::new(c, e.to_string())
    }

    pub fn from_read(e: &crate::reader::ReadError) -> ToolError {
        match e {
            crate::reader::ReadError::Session(s) => ToolError::from_session(s),
            crate::reader::ReadError::Malformed(_) => ToolError::new(code::NT_ERROR, e.to_string()),
        }
    }

    pub fn too_large(what: &str, size: u64, max: usize) -> ToolError {
        ToolError::new(
            code::TOO_LARGE,
            format!(
                "{what} is {size} bytes; the limit is {max} (max_file_mib in the Bridge's config)"
            ),
        )
    }

    pub fn new(code: &'static str, message: impl Into<String>) -> ToolError {
        ToolError {
            code,
            message: message.into(),
            current: None,
        }
    }

    pub fn with_current(mut self, current: Value) -> ToolError {
        self.current = Some(current);
        self
    }

    pub fn to_json(&self) -> Value {
        let mut v = json!({ "code": self.code, "message": self.message });
        if let Some(c) = &self.current {
            v["current"] = c.clone();
        }
        v
    }
}

/// What the caller expects at a slot (spec §5.2). If the slot holds
/// something else, the call is refused.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Expect {
    /// Algorithm GUID, e.g. "clck".
    pub guid: String,
    /// Specification values; omit to accept any.
    pub specifications: Option<Vec<i32>>,
}

/// A parameter by number, or by name plus occurrence (names repeat in
/// multi-channel algorithms).
#[derive(Debug, Clone, Default, PartialEq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ParamRef {
    /// Parameter number within the slot.
    pub parameter: Option<u16>,
    /// Parameter name (case-insensitive); used when `parameter` is omitted.
    pub name: Option<String>,
    /// Which occurrence of `name`, from 1. Default 1.
    pub occurrence: Option<u32>,
}

/// The most items one page holds, whatever `limit` asks for: a page of
/// detailed parameters or search matches stays near 25 KB.
const PAGE_MAX: usize = 100;

/// A page of a longer list.
#[derive(Debug, Clone, Copy)]
pub struct Paging {
    offset: usize,
    limit: usize,
}

impl Paging {
    pub fn new(offset: Option<usize>, limit: Option<usize>, default_limit: usize) -> Paging {
        Paging {
            offset: offset.unwrap_or(0),
            limit: limit.unwrap_or(default_limit).clamp(1, PAGE_MAX),
        }
    }

    /// Slice `items` to this page, mapping only the items on the page, and
    /// return `{total, offset, next_offset?}`.
    pub fn page<T, U>(&self, items: Vec<T>, map: impl FnMut(T) -> U) -> (Vec<U>, Value) {
        let total = items.len();
        let page: Vec<U> = items
            .into_iter()
            .skip(self.offset)
            .take(self.limit)
            .map(map)
            .collect();
        let end = self.offset + page.len();
        let mut info = json!({ "total": total, "offset": self.offset });
        if end < total {
            info["next_offset"] = json!(end);
        }
        (page, info)
    }
}

/// The NT's unit text for a unit number (the list from `0x48` starts at
/// unit 1).
fn unit_text(model: &NtModel, u: u8) -> Option<&str> {
    let s = model.unit_strings.get((u as usize).checked_sub(1)?)?.trim();
    (!s.is_empty()).then_some(s)
}

/// A parameter's value as the NT would show it.
pub fn display(model: &NtModel, slot: &Slot, number: u16) -> Option<String> {
    let p = slot.shape.parameters.get(number as usize)?;
    let raw = slot.values.get(number as usize)?.raw;
    if unit::is_string_valued(p.info.unit) {
        return slot.value_strings.get(&number).cloned();
    }
    if p.info.unit == unit::ENUM {
        return p
            .enums
            .get(usize::try_from(raw).ok()?)
            .map(|s| s.trim().to_string());
    }
    let pot = p.info.power_of_ten as usize;
    let number = if pot == 0 {
        raw.to_string()
    } else {
        let scaled = raw as f64 / 10f64.powi(pot as i32);
        format!("{scaled:.pot$}")
    };
    // The NT's unit strings carry their own spacing (" BPM", "Hz").
    let suffix = (p.info.unit as usize)
        .checked_sub(1)
        .and_then(|idx| model.unit_strings.get(idx))
        .map_or("", String::as_str);
    Some(format!("{number}{suffix}").trim_end().to_string())
}

fn algorithm_name<'a>(model: &'a NtModel, guid: &str) -> Option<&'a str> {
    model
        .library
        .iter()
        .find(|a| a.guid == guid)
        .map(|a| a.name.as_str())
}

/// The slot at `index`, if it matches `expect`.
pub fn slot<'a>(
    model: &'a NtModel,
    index: usize,
    expect: Option<&Expect>,
) -> Result<&'a Slot, ToolError> {
    let Some(s) = model.preset.slots.get(index) else {
        let len = model.preset.slots.len();
        if len == 0 {
            return Err(ToolError::new(
                code::NOT_FOUND,
                format!(
                    "no slot {index}; the preset has no slots (use add_algorithm or load_preset)"
                ),
            ));
        }
        let slots: Vec<Value> = model
            .preset
            .slots
            .iter()
            .enumerate()
            .map(|(i, sl)| json!({ "slot": i, "guid": sl.guid, "name": sl.name }))
            .collect();
        return Err(ToolError::new(
            code::NOT_FOUND,
            format!(
                "no slot {index}; the preset has {len} slots (0–{})",
                len - 1
            ),
        )
        .with_current(json!({ "slots": slots })));
    };
    if let Some(e) = expect {
        let specs_ok = e
            .specifications
            .as_ref()
            .is_none_or(|v| *v == s.specifications);
        if e.guid != s.guid || !specs_ok {
            return Err(ToolError::new(
                code::STALE_EXPECTATION,
                format!(
                    "slot {index} holds {} {:?}, not {} {:?} (re-read with show_slot)",
                    s.guid,
                    s.specifications,
                    e.guid,
                    e.specifications.as_deref().unwrap_or(&[])
                ),
            )
            .with_current(slot_summary(model, index, s)));
        }
    }
    Ok(s)
}

/// Resolve a parameter reference to its number.
pub fn parameter(s: &Slot, r: &ParamRef) -> Result<u16, ToolError> {
    let count = s.shape.parameters.len();
    if r.parameter.is_some() && r.name.is_some() {
        return Err(ToolError::new(
            code::INVALID,
            "give either `parameter` (number) or `name`, not both",
        ));
    }
    if let Some(n) = r.parameter {
        return if (n as usize) < count {
            Ok(n)
        } else {
            let msg = if count == 0 {
                format!("no parameter {n}; slot has no parameters")
            } else {
                format!(
                    "no parameter {n}; slot has {count} parameters (0–{}, see show_slot)",
                    count - 1
                )
            };
            Err(ToolError::new(code::NOT_FOUND, msg))
        };
    }
    let Some(name) = r.name.as_deref() else {
        return Err(ToolError::new(
            code::INVALID,
            "give either `parameter` (number) or `name` (plus optional `occurrence`)",
        ));
    };
    let want = name.trim().to_lowercase();
    if want.is_empty() {
        return Err(ToolError::new(
            code::INVALID,
            "parameter `name` cannot be empty; use show_slot to list parameters",
        ));
    }
    let occurrence = r.occurrence.unwrap_or(1) as usize;
    if occurrence == 0 {
        return Err(ToolError::new(code::INVALID, "occurrence counts from 1"));
    }
    let matches: Vec<u16> = s
        .shape
        .parameters
        .iter()
        .enumerate()
        .filter(|(_, p)| p.info.name.trim().to_lowercase() == want)
        .map(|(n, _)| n as u16)
        .collect();
    if let Some(n) = matches.get(occurrence - 1) {
        return Ok(*n);
    }
    if !matches.is_empty() {
        return Err(ToolError::new(
            code::NOT_FOUND,
            format!(
                "\"{name}\" occurs {} times (use occurrence 1–{}); occurrence {occurrence} does not exist",
                matches.len(),
                matches.len()
            ),
        )
        .with_current(json!({ "occurrences": matches })));
    }
    let mut similar_pairs: Vec<(u16, &str)> = s
        .shape
        .parameters
        .iter()
        .filter(|p| p.info.name.to_lowercase().contains(&want))
        .map(|p| (p.info.number, p.info.name.as_str()))
        .take(10)
        .collect();
    if similar_pairs.is_empty() {
        let words: Vec<&str> = want
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.len() >= 2)
            .collect();
        similar_pairs = s
            .shape
            .parameters
            .iter()
            .filter(|p| {
                let lower = p.info.name.to_lowercase();
                (!lower.is_empty() && want.contains(&lower))
                    || words.iter().any(|w| lower.contains(w))
            })
            .map(|p| (p.info.number, p.info.name.as_str()))
            .take(10)
            .collect();
    }
    let similar: Vec<&str> = similar_pairs.iter().map(|(_, n)| *n).collect();
    let message = if similar_pairs.is_empty() {
        format!(
            "no parameter named \"{name}\" in slot; use show_slot or search_parameters to list parameters"
        )
    } else {
        let hint: Vec<String> = similar_pairs
            .iter()
            .take(5)
            .map(|(num, n)| format!("{num} \"{n}\""))
            .collect();
        format!(
            "no parameter named \"{name}\" in slot; similar: {}",
            hint.join(", ")
        )
    };
    let mut err = ToolError::new(code::NOT_FOUND, message);
    if !similar.is_empty() {
        err = err.with_current(json!({ "similar": similar }));
    }
    Err(err)
}

fn slot_summary(model: &NtModel, index: usize, s: &Slot) -> Value {
    json!({
        "slot": index,
        "guid": s.guid,
        "algorithm": algorithm_name(model, &s.guid),
        "name": s.name,
        "specifications": s.specifications,
        "parameters": s.shape.parameters.len(),
    })
}

fn io_role(flags: u8) -> Option<&'static str> {
    if flags & io::OUTPUT_MODE != 0 {
        Some("output_mode")
    } else if flags & io::INPUT != 0 {
        Some(if flags & io::AUDIO != 0 {
            "audio_input"
        } else {
            "cv_input"
        })
    } else if flags & io::OUTPUT != 0 {
        Some(if flags & io::AUDIO != 0 {
            "audio_output"
        } else {
            "cv_output"
        })
    } else {
        None
    }
}

fn similar_algorithms<'a>(library: &'a [LibraryEntry], query: &str) -> Vec<&'a LibraryEntry> {
    let want = query.trim().to_lowercase();
    if want.is_empty() {
        return Vec::new();
    }
    let mut hits: Vec<&LibraryEntry> = library
        .iter()
        .filter(|a| {
            a.guid.eq_ignore_ascii_case(query)
                || a.name.to_lowercase().contains(&want)
                || (want.len() >= 2 && a.guid.to_lowercase().contains(&want))
        })
        .take(8)
        .collect();
    if hits.is_empty() {
        let words: Vec<&str> = want
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| w.len() >= 2)
            .collect();
        hits = library
            .iter()
            .filter(|a| {
                let lower = a.name.to_lowercase();
                words.iter().any(|w| lower.contains(w))
            })
            .take(8)
            .collect();
    }
    hits
}

/// Look up an algorithm by its 4-character printable-ASCII GUID.
pub(crate) fn algorithm<'a>(
    library: &'a [LibraryEntry],
    guid: &str,
) -> Result<&'a LibraryEntry, ToolError> {
    let format_matches = |hits: &[&LibraryEntry]| -> (String, Value) {
        let hint: Vec<String> = hits
            .iter()
            .take(5)
            .map(|a| format!("\"{}\" ({})", a.guid, a.name))
            .collect();
        let list: Vec<Value> = hits
            .iter()
            .map(|a| json!({ "guid": a.guid, "name": a.name }))
            .collect();
        (hint.join(", "), json!({ "matches": list }))
    };
    if guid.len() != 4 || !guid.bytes().all(|b| (0x20..0x7F).contains(&b)) {
        let hits = similar_algorithms(library, guid);
        if !hits.is_empty() {
            let (hint, current) = format_matches(&hits);
            return Err(ToolError::new(
                code::INVALID,
                format!(
                    "\"{guid}\" is not a 4-character GUID; did you mean {hint}? Pass the 4-character `guid` from list_algorithms"
                ),
            )
            .with_current(current));
        }
        return Err(ToolError::new(
            code::INVALID,
            "a GUID is four printable ASCII characters (e.g. \"clck\"); use list_algorithms to find GUIDs",
        ));
    }
    library.iter().find(|a| a.guid == guid).ok_or_else(|| {
        let hits = similar_algorithms(library, guid);
        if !hits.is_empty() {
            let (hint, current) = format_matches(&hits);
            ToolError::new(
                code::NOT_FOUND,
                format!(
                    "no algorithm with GUID \"{guid}\"; did you mean {hint}? (see list_algorithms)"
                ),
            )
            .with_current(current)
        } else {
            ToolError::new(
                code::NOT_FOUND,
                format!(
                    "no algorithm with GUID \"{guid}\"; use list_algorithms to find valid GUIDs"
                ),
            )
        }
    })
}

fn specs_json(entry: &LibraryEntry) -> Value {
    json!(
        entry
            .specifications
            .iter()
            .map(|s| json!({
                "name": s.name,
                "min": s.min,
                "max": s.max,
                "default": s.default,
            }))
            .collect::<Vec<_>>()
    )
}

fn specs_summary(entry: &LibraryEntry) -> String {
    entry
        .specifications
        .iter()
        .map(|s| {
            let what = if s.name.is_empty() {
                "specification"
            } else {
                &s.name
            };
            format!("{what} ({}–{}, default {})", s.min, s.max, s.default)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// How an algorithm's specification list is validated against its library entry.
pub(crate) enum SpecPolicy {
    /// Must match `entry.specifications.len()` (or use all defaults if `None`).
    Exact,
    /// Prefix of up to `max` specs; omitted trailing specs take their defaults.
    PrefixWithDefaults { max: usize },
}

/// Resolve and range-check specification values against `entry`.
pub(crate) fn resolve_specifications(
    entry: &LibraryEntry,
    specs: Option<&[i32]>,
    policy: SpecPolicy,
) -> Result<Vec<i32>, ToolError> {
    let n = entry.specifications.len();
    let current = || json!({ "specifications": specs_json(entry) });
    let resolved = match policy {
        SpecPolicy::Exact => {
            let full = match specs {
                Some(s) => s.to_vec(),
                None => entry.specifications.iter().map(|s| s.default).collect(),
            };
            if full.len() != n {
                let msg = if n == 0 {
                    format!(
                        "{} takes no specifications; omit `specifications` or pass []",
                        entry.name
                    )
                } else {
                    format!(
                        "{} takes {n} specification(s): {} (or omit `specifications` for defaults)",
                        entry.name,
                        specs_summary(entry)
                    )
                };
                return Err(ToolError::new(code::INVALID, msg).with_current(current()));
            }
            full
        }
        SpecPolicy::PrefixWithDefaults { max } => {
            let given = specs.unwrap_or(&[]);
            if given.len() > n.min(max) {
                let msg = match n {
                    0 => format!(
                        "{} takes no specifications; omit `specifications`",
                        entry.name
                    ),
                    _ if n > max => format!(
                        "the NT takes at most {max} specifications here: {}",
                        specs_summary(entry)
                    ),
                    _ => format!(
                        "{} takes {n} specification(s): {}",
                        entry.name,
                        specs_summary(entry)
                    ),
                };
                return Err(ToolError::new(code::INVALID, msg).with_current(current()));
            }
            entry
                .specifications
                .iter()
                .take(max)
                .enumerate()
                .map(|(i, s)| given.get(i).copied().unwrap_or(s.default))
                .collect()
        }
    };
    for (v, s) in resolved.iter().zip(&entry.specifications) {
        if !(s.min..=s.max).contains(v) {
            let what = if s.name.is_empty() {
                "specification"
            } else {
                &s.name
            };
            return Err(ToolError::new(
                code::INVALID,
                format!("{what} must be {}–{}", s.min, s.max),
            )
            .with_current(current()));
        }
    }
    Ok(resolved)
}

pub(crate) fn mapping_value(m: &crate::protocol::Mapping) -> Value {
    let mut v = serde_json::to_value(m).unwrap_or(Value::Null);
    if let Some(o) = v.as_object_mut() {
        o.remove("raw");
    }
    v
}

pub(crate) fn mapping_json(s: &Slot, number: u16) -> Option<Value> {
    Some(mapping_value(s.mappings.get(&number)?))
}

/// One parameter: compact, or with `detail` its whole definition.
fn parameter_json(model: &NtModel, s: &Slot, number: u16, detail: bool) -> Value {
    let Some(p) = s.shape.parameters.get(number as usize) else {
        return json!({ "number": number });
    };
    let v = s.values.get(number as usize);
    let mut o = Map::new();
    o.insert("number".into(), json!(number));
    o.insert("name".into(), json!(p.info.name));
    o.insert("value".into(), json!(v.map(|v| v.raw)));
    if let Some(d) = display(model, s, number) {
        o.insert("display".into(), json!(d));
    }
    if v.is_some_and(|v| v.disabled) {
        o.insert("disabled".into(), json!(true));
    }
    if detail {
        o.insert("min".into(), json!(p.info.min));
        o.insert("max".into(), json!(p.info.max));
        o.insert("default".into(), json!(p.info.default));
        if p.info.power_of_ten != 0 {
            o.insert("power_of_ten".into(), json!(p.info.power_of_ten));
        }
        if let Some(u) = unit_text(model, p.info.unit) {
            o.insert("unit".into(), json!(u));
        }
        if !p.enums.is_empty() {
            let enums: Vec<&str> = p.enums.iter().map(|e| e.trim()).collect();
            o.insert("enums".into(), json!(enums));
        }
        if let Some(r) = io_role(p.info.io_flags) {
            o.insert("io".into(), json!(r));
        }
        if let Some(m) = mapping_json(s, number) {
            o.insert("mapping".into(), m);
        }
        if let Some(links) = s.shape.output_mode_links.get(&number) {
            o.insert("governs".into(), json!(links));
        }
    } else if s.mappings.contains_key(&number) {
        o.insert("mapped".into(), json!(true));
    }
    Value::Object(o)
}

/// `show_routing`.
pub fn routing(model: &NtModel) -> Value {
    let mut v = serde_json::to_value(crate::routing::derive(model)).unwrap_or_default();
    v["revision"] = json!(model.revision);
    v
}

/// `show_preset`.
pub fn preset(model: &NtModel) -> Value {
    let p = &model.preset;
    let slots: Vec<Value> = p
        .slots
        .iter()
        .enumerate()
        .map(|(i, s)| slot_summary(model, i, s))
        .collect();
    let io = model.info.io.unwrap_or_default();
    let renamed: Map<String, Value> = p
        .bus_names
        .iter()
        .enumerate()
        .map(|(i, n)| (i + 1, n))
        .filter(|(bus, n)| **n != io.default_bus_name(*bus as u16))
        .map(|(bus, n)| (bus.to_string(), json!(n)))
        .collect();
    let perf: Vec<Value> = p
        .perf_items
        .iter()
        .map(|i| {
            json!({
                "index": i.index, "slot": i.slot, "parameter": i.parameter,
                "min": i.min, "max": i.max,
                "upper_label": i.upper_label, "lower_label": i.lower_label,
            })
        })
        .collect();
    json!({
        "revision": model.revision,
        "name": p.name,
        "slots": slots,
        "renamed_buses": renamed,
        "perf_page": perf,
    })
}

/// `show_slot`: resolve the slot (checking `expect`) and return a page of its
/// parameters.
pub fn slot_view(
    model: &NtModel,
    index: usize,
    expect: Option<&Expect>,
    detail: bool,
    paging: Paging,
) -> Result<Value, ToolError> {
    let s = slot(model, index, expect)?;
    let numbers: Vec<u16> = (0..s.shape.parameters.len() as u16).collect();
    let (parameters, info) = paging.page(numbers, |n| parameter_json(model, s, n, detail));
    let mut v = slot_summary(model, index, s);
    v["revision"] = json!(model.revision);
    v["parameters_page"] = info;
    v["parameter_list"] = json!(parameters);
    if detail {
        v["pages"] = json!(s.shape.pages);
        if let Some(style) = &s.style {
            v["visual_style"] = json!(style);
        }
    }
    Ok(v)
}

/// `show_parameter`: resolve slot (`expect`) and parameter reference and return
/// its full definition and value.
pub fn parameter_view(
    model: &NtModel,
    index: usize,
    expect: Option<&Expect>,
    pref: &ParamRef,
) -> Result<Value, ToolError> {
    let s = slot(model, index, expect)?;
    let number = parameter(s, pref)?;
    let mut v = parameter_json(model, s, number, true);
    v["revision"] = json!(model.revision);
    v["slot"] = json!(index);
    let page = s
        .shape
        .pages
        .iter()
        .find(|p| p.parameters.contains(&number))
        .map(|p| p.name.clone());
    if let Some(page) = page {
        v["page"] = json!(page);
    }
    Ok(v)
}

/// `search_parameters`: parameters whose name contains `query`.
pub fn search(
    model: &NtModel,
    query: &str,
    only_slot: Option<usize>,
    paging: Paging,
) -> Result<Value, ToolError> {
    if let Some(i) = only_slot {
        slot(model, i, None)?;
    }
    let want = query.trim().to_lowercase();
    let mut hits: Vec<(usize, &Slot, u16)> = Vec::new();
    for (i, s) in model.preset.slots.iter().enumerate() {
        if only_slot.is_some_and(|o| o != i) {
            continue;
        }
        for (n, p) in s.shape.parameters.iter().enumerate() {
            if p.info.name.to_lowercase().contains(&want) {
                hits.push((i, s, n as u16));
            }
        }
    }
    let (page, info) = paging.page(hits, |(i, s, n)| {
        let mut v = parameter_json(model, s, n, false);
        v["slot"] = json!(i);
        v["slot_name"] = json!(s.name);
        v
    });
    Ok(json!({ "revision": model.revision, "page": info, "matches": page }))
}

/// `list_algorithms`: the library, optionally filtered by name or GUID.
pub fn algorithms(model: &NtModel, query: Option<&str>, paging: Paging) -> Value {
    let want = query.map(|q| q.trim().to_lowercase());
    let matched: Vec<_> = model
        .library
        .iter()
        .filter(|a| {
            want.as_deref().is_none_or(|w| {
                a.name.to_lowercase().contains(w) || a.guid.to_lowercase().contains(w)
            })
        })
        .collect();
    let (page, info) = paging.page(matched, |a| {
        let mut v = json!({ "guid": a.guid, "name": a.name });
        if !a.specifications.is_empty() {
            v["specifications"] = json!(a.specifications);
        }
        if a.is_plugin {
            v["plugin"] = json!(true);
            v["loaded"] = json!(a.is_loaded);
            if let Some(f) = &a.filename {
                v["filename"] = json!(f);
            }
        }
        v
    });
    json!({ "revision": model.revision, "page": info, "algorithms": page })
}

/// `show_settings`: the NT's settings, filtered by name or menu group.
pub fn settings(model: &NtModel, query: Option<&str>, paging: Paging) -> Value {
    use crate::protocol::{setting_flag, setting_type};
    let want = query.map(|q| q.trim().to_lowercase());
    let matched: Vec<_> = model
        .settings
        .iter()
        .filter(|s| {
            want.as_deref().is_none_or(|w| {
                s.info.name.to_lowercase().contains(w)
                    || s.group.join(" > ").to_lowercase().contains(w)
            })
        })
        .collect();
    let (page, info) = paging.page(matched, |s| {
        let mut v = json!({
            "id": s.info.id,
            "group": s.group.join(" > "),
            "name": s.info.name,
            "display": s.value.display,
        });
        if let Some(raw) = s.value.raw {
            v["value"] = json!(raw);
        }
        if !s.info.enums.is_empty() {
            v["options"] = json!(s.info.enums);
        } else if s.info.kind < setting_type::NAME {
            v["min"] = json!(s.info.min);
            v["max"] = json!(s.info.max);
            v["default"] = json!(s.info.default);
        }
        let flags: Vec<&str> = [
            (setting_flag::RESTART, "restarts_audio"),
            (setting_flag::REBOOT, "needs_reboot"),
            (setting_flag::READ_ONLY, "read_only"),
        ]
        .iter()
        .filter(|(f, _)| s.info.flags & f != 0)
        .map(|&(_, n)| n)
        .collect();
        if !flags.is_empty() {
            v["flags"] = json!(flags);
        }
        v
    });
    json!({ "revision": model.revision, "page": info, "settings": page })
}

/// `list_sd`: paged directory entries.
pub(crate) fn sd_list(path: &str, entries: Vec<crate::sd::Entry>, paging: Paging) -> Value {
    let (page, info) = paging.page(entries, |e| {
        let mut v = if e.directory {
            json!({ "name": format!("{}/", e.name) })
        } else {
            json!({ "name": e.name, "size": e.size })
        };
        if let Some(m) = e.modified {
            v["modified"] = json!(m);
        }
        v
    });
    json!({ "path": path, "entries": page, "page": info })
}

/// `changes_since`: `{revision, events: [{revision, kind, source, …}], truncated}`.
pub fn changes(c: &Changes) -> Value {
    let events: Vec<Value> = c
        .events
        .iter()
        .map(|e| {
            let mut v = serde_json::to_value(&e.change).unwrap_or(Value::Null);
            v["revision"] = json!(e.revision);
            match &e.source {
                Source::Client { request } => {
                    v["source"] = json!("client");
                    v["request"] = json!(request);
                }
                Source::Tunnel => v["source"] = json!("tunnel"),
                Source::Outside => v["source"] = json!("outside"),
            }
            v
        })
        .collect();
    json!({ "revision": c.revision, "events": events, "truncated": c.truncated })
}

#[cfg(test)]
pub(crate) mod tests;
