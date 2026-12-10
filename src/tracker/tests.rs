//! Tracker tests against a simulated NT served through the real session.

use super::*;
use crate::codec::{self, encode16};
use crate::model::Change;
use crate::session::SessionConfig;
use crate::session::tests::{ANY_ID, FakeNt, fake};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone)]
struct SimParam {
    name: &'static str,
    max: i32,
    unit: u8,
    enums: Vec<&'static str>,
}

#[derive(Clone)]
struct SimSlot {
    guid: &'static str,
    name: &'static str,
    params: Vec<SimParam>,
    values: Vec<i32>,
    /// CV input mapped to each parameter; 0 or missing = none.
    mapped: Vec<u8>,
    /// Display text of string-valued parameters (`0x50`).
    strings: Vec<(usize, &'static str)>,
    extra: SlotExtra,
}

/// What edits change on a simulated slot.
#[derive(Clone, Default)]
struct SlotExtra {
    custom_name: Option<String>,
    specs: Vec<i32>,
    style: [u8; 5],
    /// Whole 25-byte mappings written by edits, by parameter.
    maps: BTreeMap<usize, Vec<u8>>,
}

/// Enum strings that are the bus names.
const BUSES: &str = "$buses";

struct Sim {
    name: String,
    slots: Vec<SimSlot>,
    buses: Vec<String>,
    silent: AtomicBool,
    plugin_loaded: bool,
    /// Specification revealed by `plug` only once loaded (as on real NT plug-ins).
    plugin_spec: Option<(i32, i32, i32)>,
    /// Optional `0x39` memory query answer: `Some(true)` = DRAM out of memory,
    /// `Some(false)` = fits in all pools.
    mem_oom_dram: Option<bool>,
    /// A Lua program being loaded: slot, and when it is in (~1 s after the
    /// write, as on the NT).
    lua_load: Option<(usize, tokio::time::Instant)>,
    /// The NT's settings: name, and value (unit 1: an index into No/Yes).
    settings: Vec<(&'static str, u8, i32)>,
    /// SD files by full path.
    sd: BTreeMap<String, Vec<u8>>,
    /// Plug-ins the last rescan found: (GUID, filename). A plug-in file's
    /// first four bytes are its GUID.
    installed: Vec<(String, String)>,
    /// Answer a rescan with an error.
    rescan_fails: bool,
    /// Take writes without doing anything (to test unconfirmed edits).
    ignore_writes: bool,
    /// Perf page items as `0x58` wrote them.
    perf: BTreeMap<u8, Vec<u8>>,
    /// How long each reply takes.
    reply_delay: Duration,
    /// Like the NT: a structural write takes effect only after the next
    /// read has been answered (from the old state).
    lag: bool,
    deferred: Vec<(u8, Vec<u8>)>,
    /// A preset load under way, as the NT does it: the preset is emptied,
    /// then after this many more replies the name and slots appear at once.
    loading: Option<(usize, String, Vec<SimSlot>)>,
    /// Answer the next slot count with this instead (a count read just
    /// before a slot went).
    stale_count: Option<u8>,
    /// The SysEx ID it answers to ("SysEx Device ID" sets it).
    sysex_id: u8,
    /// How many times the settings were saved (`0x67` action 0).
    settings_saved: usize,
    /// The settings' values as last saved; None while none has changed.
    saved_settings: Option<Vec<i32>>,
    /// Each SD file's date stamp, as a count of 2 s steps.
    stamps: BTreeMap<String, u32>,
}

/// The preset files on the simulated SD card.
fn preset_file(path: &str) -> Option<(String, Vec<SimSlot>)> {
    (path == "/presets/Other.json").then(|| ("Other".to_string(), vec![attn_slot(), clock_slot()]))
}

const DEFAULT_BUSES: [&str; 2] = ["Input 1", "Output 1"];

/// The algorithms the simulated NT can add: GUID, name, specification
/// (min, max, default) if any, plug-in.
type LibraryRow = (&'static str, &'static str, Option<(i32, i32, i32)>, bool);

const LIBRARY: [LibraryRow; 3] = [
    ("clck", "Clock", None, false),
    ("attn", "Trim", Some((1, 4, 1)), false),
    ("plug", "Plug", None, true),
];

fn template(guid: &str, specs: &[i32]) -> Option<SimSlot> {
    let mut s = match guid {
        "clck" => clock_slot(),
        "attn" => {
            let mut s = attn_slot();
            let channels = specs.first().copied().unwrap_or(1).max(1) as usize;
            s.params = vec![s.params[0].clone(); channels];
            s.values = vec![50; channels];
            s
        }
        "plug" => SimSlot {
            guid: "plug",
            name: "Plug",
            params: vec![SimParam {
                name: "Depth",
                max: 10,
                unit: 0,
                enums: vec![],
            }],
            values: vec![0],
            mapped: vec![],
            strings: vec![],
            extra: SlotExtra::default(),
        },
        _ => return None,
    };
    s.extra.specs = specs.to_vec();
    Some(s)
}

/// Apply a write the way the NT would.
fn write(sim: &mut Sim, cmd: u8, p: &[u8]) {
    if sim.ignore_writes {
        return;
    }
    let param = |p: &[u8]| codec::decode_u21(&p[1..4]).unwrap_or(0) as usize;
    let text = |b: &[u8]| codec::cstr(b).0;
    match cmd {
        0x46 => {
            let Some(s) = sim.slots.get_mut(p[0] as usize) else {
                return;
            };
            let n = param(p);
            let v = codec::decode_i16(&p[4..7]).unwrap_or(0) as i32;
            if let (Some(sp), Some(val)) = (s.params.get(n), s.values.get_mut(n)) {
                *val = v.clamp(0, sp.max);
                // An action parameter that sets itself back.
                if sp.name == "Fire" {
                    *val = 0;
                }
            }
            // A Lua Script program brings its own parameters, a second
            // later; a bypassed slot loads none until its bypass goes off.
            if s.guid == "lua " {
                let by_name = |name: &str| s.params.iter().position(|q| q.name == name);
                let (program, bypass) = (by_name("Program"), by_name("Bypass"));
                let bypassed = bypass.is_some_and(|b| s.values[b] != 0);
                if Some(n) == program {
                    let i = s.values[n] as usize % 3;
                    s.strings = vec![(n, ["a.lua", "b.lua", "c.lua"][i])];
                }
                if (Some(n) == program || Some(n) == bypass) && !bypassed {
                    let slot = p[0] as usize;
                    sim.lua_load = Some((slot, tokio::time::Instant::now() + LUA_LOAD));
                }
            }
        }
        0x66 => {
            let id = codec::decode_i16(p).unwrap_or(0) as usize;
            let v = codec::decode_i16(&p[3..]).unwrap_or(0);
            if sim.saved_settings.is_none() {
                sim.saved_settings = Some(sim.settings.iter().map(|s| s.2).collect());
            }
            if let Some(st) = sim.settings.get_mut(id) {
                st.2 = v;
                if st.0 == "SysEx Device ID" {
                    sim.sysex_id = v as u8;
                }
            }
        }
        0x67 if p == [0] => {
            sim.settings_saved += 1;
            sim.saved_settings = Some(sim.settings.iter().map(|s| s.2).collect());
        }
        // Revert: back as last saved, the SysEx ID included.
        0x67 if p == [2] => {
            if let Some(saved) = sim.saved_settings.clone() {
                for (st, v) in sim.settings.iter_mut().zip(saved) {
                    st.2 = v;
                }
                if let Some(st) = sim.settings.iter().find(|s| s.0 == "SysEx Device ID") {
                    sim.sysex_id = st.2 as u8;
                }
            }
        }
        // Save: option 1 keeps an existing file, 2 replaces it.
        0x36 => {
            let path = format!("/presets/{}.json", sim.name.trim_end());
            if p == [1] && sim.sd.contains_key(&path) {
                return;
            }
            let body = format!("{{\"name\":\"{}\"}}", sim.name);
            sim.sd.insert(path.clone(), body.into_bytes());
            *sim.stamps.entry(path).or_default() += 1;
        }
        0x53 => {
            let Some(s) = sim.slots.get_mut(p[0] as usize) else {
                return;
            };
            let n = param(p);
            let t: &'static str = Box::leak(text(&p[4..]).into_boxed_str());
            s.strings.retain(|(i, _)| *i != n);
            s.strings.push((n, t));
        }
        0x4D..=0x4F => {
            let Some(s) = sim.slots.get_mut(p[0] as usize) else {
                return;
            };
            let n = param(p);
            let range = match cmd {
                0x4D => 0..7,
                0x4E => 7..16,
                _ => 16..25,
            };
            let mut d = s.extra.maps.get(&n).cloned().unwrap_or_else(|| {
                let mut d = vec![0u8; 25];
                d[1] = s.mapped.get(n).copied().unwrap_or(0);
                d
            });
            d[range].copy_from_slice(&p[5..]);
            s.extra.maps.insert(n, d);
        }
        0x51 => {
            if let Some(s) = sim.slots.get_mut(p[0] as usize) {
                // Like the NT: an empty name is kept, and shows as none.
                s.extra.custom_name = Some(text(&p[1..]));
            }
        }
        0x54 => {
            if let Some(s) = sim.slots.get_mut(p[0] as usize) {
                s.extra.style.copy_from_slice(&p[2..7]);
            }
        }
        0x47 => sim.name = text(p),
        0x38 => {
            if &p[..4] == b"plug" {
                sim.plugin_loaded = true;
            }
        }
        0x32 => {
            let guid = String::from_utf8_lossy(&p[..4]).into_owned();
            let specs: Vec<i32> = p[4..].chunks(3).filter_map(codec::decode_i16).collect();
            if guid == "plug" && !sim.plugin_loaded {
                return;
            }
            if guid == "plug" && sim.plugin_spec.is_some() && specs.len() != 1 {
                return;
            }
            if let Some(slot) = template(&guid, &specs) {
                sim.slots.push(slot);
            }
        }
        0x33 => {
            if (p[0] as usize) < sim.slots.len() {
                sim.slots.remove(p[0] as usize);
            }
        }
        0x37 => {
            let (from, to) = (p[0] as usize, p[1] as usize);
            if from < sim.slots.len() && to < sim.slots.len() {
                let s = sim.slots.remove(from);
                sim.slots.insert(to, s);
            }
        }
        0x3A => {
            let Some(s) = sim.slots.get_mut(p[0] as usize) else {
                return;
            };
            let specs: Vec<i32> = p[2..].chunks(3).filter_map(codec::decode_i16).collect();
            if s.guid == "attn" {
                let channels = specs.first().copied().unwrap_or(1).max(1) as usize;
                while s.params.len() < channels {
                    s.params.push(s.params[0].clone());
                    s.values.push(50);
                }
            }
            s.extra.specs = specs;
        }
        0x5A => {
            let bus = p[2] as usize;
            if let Some(b) = sim.buses.get_mut(bus.wrapping_sub(1)) {
                let name = text(&p[3..]);
                *b = if name.is_empty() {
                    DEFAULT_BUSES[bus - 1].to_string()
                } else {
                    name.chars().take(11).collect()
                };
            }
        }
        0x58 => {
            sim.perf.insert(p[1], p.to_vec());
        }
        0x35 => {
            sim.slots.clear();
            sim.name = "Init".into();
        }
        0x34 => {
            let append = p[0] != 0;
            let Some((name, slots)) = preset_file(&text(&p[1..])) else {
                return;
            };
            if append {
                sim.loading = Some((5, sim.name.clone(), [sim.slots.clone(), slots].concat()));
            } else {
                sim.slots.clear();
                sim.loading = Some((5, name, slots));
            }
        }
        _ => {}
    }
}

fn clock_slot() -> SimSlot {
    SimSlot {
        guid: "clck",
        name: "Clock",
        params: vec![
            SimParam {
                name: "Tempo",
                max: 3000,
                unit: 0,
                enums: vec![],
            },
            SimParam {
                name: "Source",
                max: 1,
                unit: 1,
                enums: vec!["Internal", "External"],
            },
        ],
        values: vec![1200, 0],
        mapped: vec![],
        strings: vec![],
        extra: SlotExtra::default(),
    }
}

fn attn_slot() -> SimSlot {
    SimSlot {
        guid: "attn",
        name: "Trim",
        params: vec![SimParam {
            name: "Scale",
            max: 100,
            unit: 0,
            enums: vec![],
        }],
        values: vec![50],
        mapped: vec![],
        strings: vec![],
        extra: SlotExtra::default(),
    }
}

type SharedSim = Arc<Mutex<Sim>>;

/// How long the NT takes to load a Lua program (measured: ~1 s).
const LUA_LOAD: Duration = Duration::from_millis(1000);

/// Finish a Lua program load that is due.
fn lua_loaded(sim: &mut Sim) {
    let Some((slot, at)) = sim.lua_load else {
        return;
    };
    if tokio::time::Instant::now() < at {
        return;
    }
    sim.lua_load = None;
    if let Some(s) = sim.slots.get_mut(slot)
        && let Some(n) = s.params.iter().position(|q| q.name == "Program")
    {
        let i = s.values[n] as usize % 3;
        s.name = ["a.lua", "b.lua", "c.lua"][i];
        // The program's own parameter comes after Program.
        s.params[n + 1].name = ["Rate", "Depth", "Cutoff"][i];
    }
}

fn sim_with(slots: Vec<SimSlot>) -> SharedSim {
    Arc::new(Mutex::new(Sim {
        name: "Huron".into(),
        slots,
        buses: DEFAULT_BUSES.iter().map(|b| b.to_string()).collect(),
        silent: AtomicBool::new(false),
        plugin_loaded: false,
        plugin_spec: None,
        mem_oom_dram: None,
        lua_load: None,
        settings: vec![("Add algorithms bypassed", 1, 1), ("Pot threshold", 0, 5)],
        sd: BTreeMap::new(),
        installed: vec![],
        rescan_fails: false,
        ignore_writes: false,
        perf: BTreeMap::new(),
        reply_delay: Duration::ZERO,
        lag: false,
        deferred: vec![],
        loading: None,
        stale_count: None,
        sysex_id: 0,
        settings_saved: 0,
        saved_settings: None,
        stamps: BTreeMap::new(),
    }))
}

fn reply(sim: &Sim, cmd: u8, p: &[u8]) -> Option<Vec<u8>> {
    let slot = |i: usize| sim.slots.get(i);
    let param = |p: &[u8]| codec::decode_u21(&p[1..]).unwrap_or(0) as usize;
    let mut out = Vec::new();
    match cmd {
        0x22 => out.extend(b"v1.21.0\0x\0"),
        0x60 => out.extend([sim.stale_count.unwrap_or(sim.slots.len() as u8), 12, 8, 44]),
        0x41 => {
            out.extend(sim.name.as_bytes());
            out.push(0);
        }
        0x48 => out.extend(b"\x02\0Hz\0"),
        // One menu group, "UI", under the root, holding every setting.
        0x63 => {
            out.push(1);
            out.extend(encode16(sim.settings.len() as i32));
            out.push(2);
            out.extend(b"\0Menu\0\x01\x01\x01");
            out.extend(b"\x01UI\0");
            out.push(sim.settings.len() as u8);
            for id in 0..sim.settings.len() {
                out.extend([0, id as u8]);
            }
        }
        0x64 => {
            let id = codec::decode_i16(p)? as usize;
            let (name, unit, _) = sim.settings.get(id)?;
            out.extend(&p[..3]);
            out.extend(encode16(0));
            out.extend(encode16(if *unit == 1 { 1 } else { 10 }));
            out.extend(encode16(0));
            out.extend([0, *unit, 0]);
            out.extend(encode16(0));
            out.extend(name.as_bytes());
            out.push(0);
            if *unit == 1 {
                out.extend(b"\x02No\0Yes\0");
            }
        }
        0x65 => {
            let id = codec::decode_i16(p)? as usize;
            let (_, unit, v) = sim.settings.get(id)?;
            out.extend(&p[..3]);
            out.extend(encode16(*v));
            let shown = if *unit == 1 {
                ["No", "Yes"][*v as usize % 2].to_string()
            } else {
                v.to_string()
            };
            out.extend(shown.as_bytes());
            out.push(0);
        }
        0x30 => out.extend([0, 0, (LIBRARY.len() + sim.installed.len()) as u8]),
        0x31 if codec::decode_u21(p)? as usize >= LIBRARY.len() => {
            let (guid, file) = sim
                .installed
                .get(codec::decode_u21(p)? as usize - LIBRARY.len())?;
            out.extend(&p[..3]);
            out.extend(guid.as_bytes());
            out.push(0);
            out.extend(b"Installed\0");
            out.extend([1, 0]);
            out.extend(file.as_bytes());
            out.push(0);
        }
        0x31 => {
            let (guid, name, base_spec, plugin) = LIBRARY.get(codec::decode_u21(p)? as usize)?;
            let spec = if *plugin && sim.plugin_loaded && sim.plugin_spec.is_some() {
                &sim.plugin_spec
            } else {
                base_spec
            };
            out.extend(&p[..3]);
            out.extend(guid.as_bytes());
            out.push(u8::from(spec.is_some()));
            if let Some((min, max, default)) = spec {
                out.extend(encode16(*min));
                out.extend(encode16(*max));
                out.extend(encode16(*default));
                out.push(0);
            }
            out.extend(name.as_bytes());
            out.push(0);
            if spec.is_some() {
                out.extend(b"Channels\0");
            }
            out.push(u8::from(*plugin));
            out.push(u8::from(!plugin || sim.plugin_loaded));
            if *plugin {
                out.extend(b"plug.o");
            }
            out.push(0);
        }
        0x39 => {
            let oom = sim.mem_oom_dram?;
            out.push(3);
            let enc5 = |v: u64| -> [u8; 5] {
                [
                    ((v >> 28) & 0x7F) as u8,
                    ((v >> 21) & 0x7F) as u8,
                    ((v >> 14) & 0x7F) as u8,
                    ((v >> 7) & 0x7F) as u8,
                    (v & 0x7F) as u8,
                ]
            };
            // totals, used, required for [sram, dram, dtc, itc]
            let totals = [1000u64, 1000, 1000, 1000];
            let used = [100u64, 900, 100, 100];
            let req = [10u64, if oom { 200 } else { 50 }, 10, 10];
            for v in totals.into_iter().chain(used).chain(req) {
                out.extend(enc5(v));
            }
        }
        0x59 => {
            out.extend([1, 1, sim.buses.len() as u8]);
            for b in &sim.buses {
                out.extend(b.as_bytes());
                out.push(0);
            }
        }
        0x57 => match sim.perf.get(&p[0]) {
            Some(item) => out.extend(item),
            None => out.extend([1, p[0], 0]),
        },
        0x40 => {
            let s = slot(p[0] as usize)?;
            out.push(p[0]);
            out.extend(s.guid.as_bytes());
            out.extend(s.extra.custom_name.as_deref().unwrap_or(s.name).as_bytes());
            out.push(0);
            out.push(1);
            out.extend(s.extra.style);
            out.push(s.extra.specs.len() as u8);
            for v in &s.extra.specs {
                out.extend(encode16(*v));
            }
        }
        0x42 => {
            out.push(p[0]);
            out.extend(encode16(slot(p[0] as usize)?.params.len() as i32));
        }
        0x43 => {
            let s = slot(p[0] as usize)?;
            let sp = s.params.get(param(p))?;
            out.extend(&p[..4]);
            out.extend(encode16(0));
            out.extend(encode16(sp.max));
            out.extend(encode16(0));
            out.push(sp.unit);
            // As Mixer Stereo: a channel's name replaces its "1:" prefix.
            let label = s
                .params
                .iter()
                .position(|q| q.unit == crate::protocol::unit::TEXT_INPUT)
                .and_then(|n| s.strings.iter().find(|(i, _)| *i == n))
                .map(|(_, t)| t.trim())
                .filter(|t| !t.is_empty());
            let name = match (label, sp.name.strip_prefix("1:")) {
                (Some(l), Some(rest)) => format!("{l}:{rest}"),
                _ => sp.name.to_string(),
            };
            out.extend(name.as_bytes());
            // Bus parameters say whether they read or write.
            let io = match (sp.enums == [BUSES], sp.name.contains("Output")) {
                (false, _) => 0,
                (true, false) => crate::protocol::io::INPUT,
                (true, true) => crate::protocol::io::OUTPUT,
            };
            out.extend([0, io << 2]);
        }
        0x44 => {
            out.push(p[0]);
            for v in &slot(p[0] as usize)?.values {
                out.extend(encode16(*v));
            }
        }
        0x49 => {
            let sp = slot(p[0] as usize)?.params.get(param(p))?;
            out.extend(&p[..4]);
            let enums: Vec<&str> = if sp.enums == [BUSES] {
                sim.buses.iter().map(String::as_str).collect()
            } else {
                sp.enums.clone()
            };
            out.push(enums.len() as u8);
            for e in enums {
                out.extend(e.as_bytes());
                out.push(0);
            }
        }
        // Bus use, long form (fw 1.15+): bus parameters read, or write if
        // their name says Output; 0 reads, 1 writes, then four empty masks.
        0x61 => {
            let s = slot(p[0] as usize)?;
            let mut masks = [0u64; 6];
            for (sp, v) in s.params.iter().zip(&s.values) {
                if sp.enums == [BUSES] && (1..=64).contains(v) {
                    masks[usize::from(sp.name.contains("Output"))] |= 1 << (v - 1);
                }
            }
            out.push(p[0]);
            for m in masks {
                for half in [m & ((1 << 35) - 1), m >> 35] {
                    out.extend((0..5).map(|i| ((half >> (7 * i)) & 0x7F) as u8));
                }
            }
        }
        0x52 => {
            let s = slot(p[0] as usize)?;
            out.extend([p[0], 1]);
            out.extend(b"Common\0");
            out.push(s.params.len() as u8);
            for i in 0..s.params.len() {
                out.extend([0, i as u8]);
            }
        }
        0x4B => {
            let s = slot(p[0] as usize)?;
            let n = param(p);
            out.extend(&p[..4]);
            out.push(8);
            match s.extra.maps.get(&n) {
                Some(d) => out.extend(d),
                None => {
                    let mut d = [0u8; 25];
                    d[1] = s.mapped.get(n).copied().unwrap_or(0);
                    out.extend(d);
                }
            }
        }
        0x50 => {
            let n = param(p);
            let (_, text) = slot(p[0] as usize)?.strings.iter().find(|(i, _)| *i == n)?;
            out.extend(&p[..4]);
            out.extend(text.as_bytes());
            out.push(0);
        }
        _ => return None,
    }
    Some(out)
}

/// The SD card: listings of / and /programs/plug-ins, uploads, rescans.
fn sd_card(sim: &mut Sim, p: &[u8]) -> Vec<u8> {
    let error = |m: &str| [&[1u8][..], m.as_bytes(), &[0]].concat();
    let (op, data) = (p[0], &p[1..p.len() - 1]);
    let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
    match op {
        crate::sd::op::LIST => {
            let dir = text(data);
            if !["/", "/programs/plug-ins", "/presets"].contains(&dir.as_str()) {
                return error("Unable to open directory");
            }
            let mut out = vec![0, op];
            for (path, bytes) in &sim.sd {
                if let Some(name) = path.strip_prefix(&format!("{dir}/")) {
                    out.push(0x20);
                    // 2026-12-09, at 00:00:00 plus two seconds a stamp.
                    let t = sim.stamps.get(path).copied().unwrap_or(0);
                    out.extend([0x01, 0x3B, 0x09]);
                    out.extend(encode16(t as i32));
                    out.extend(crate::sd::encode_u64(bytes.len() as u64));
                    out.extend(name.as_bytes());
                    out.push(0);
                }
            }
            out
        }
        crate::sd::op::UPLOAD => {
            let end = data.iter().position(|&b| b == 0).unwrap();
            let path = text(&data[..end]);
            let file = sim.sd.entry(path).or_default();
            if data[end + 1] == 1 {
                file.clear();
            }
            file.extend(data[end + 22..].chunks(2).map(|c| (c[0] << 4) | c[1]));
            vec![0, op]
        }
        crate::sd::op::RESCAN if sim.rescan_fails => error("Error attempting rescan"),
        crate::sd::op::RESCAN => {
            sim.installed = sim
                .sd
                .iter()
                .filter_map(|(path, b)| {
                    let name = path.strip_prefix("/programs/plug-ins/")?;
                    Some((
                        String::from_utf8_lossy(b.get(..4)?).into_owned(),
                        name.to_string(),
                    ))
                })
                .collect();
            vec![0, op]
        }
        _ => error("Unknown operation"),
    }
}

fn start(sim: SharedSim, cfg: TrackerConfig) -> (ModelHandle, FakeNt) {
    let s2 = sim.clone();
    let (session, nt) = fake(ANY_ID, SessionConfig::default(), move |id, cmd, p, _| {
        let mut sim = s2.lock().unwrap();
        if sim.silent.load(Ordering::SeqCst) || id != sim.sysex_id {
            return vec![];
        }
        if sim.lag && codec::is_structural_write(cmd) {
            sim.deferred.push((cmd, p.to_vec()));
            return vec![];
        }
        lua_loaded(&mut sim);
        if cmd == 0x7A {
            let body = sd_card(&mut sim, p);
            return vec![(sim.reply_delay, codec::build(id, 0x7A, &body))];
        }
        write(&mut sim, cmd, p);
        let reply_cmd = if cmd == 0x22 { 0x32 } else { cmd };
        let out = reply(&sim, cmd, p)
            .map(|r| vec![(sim.reply_delay, codec::build(id, reply_cmd, &r))])
            .unwrap_or_default();
        if cmd == 0x60 {
            sim.stale_count = None;
        }
        if let Some((left, name, slots)) = sim.loading.take() {
            if left == 0 {
                sim.name = name;
                sim.slots = slots;
            } else {
                sim.loading = Some((left - 1, name, slots));
            }
        }
        for (cmd, p) in std::mem::take(&mut sim.deferred) {
            write(&mut sim, cmd, &p);
        }
        out
    });
    let info = NtInfo {
        name: "nt-0077".into(),
        identity: "11112-0077".into(),
        sysex_id: 0,
        firmware: "v1.21.0".into(),
        io: None,
    };
    (spawn(session, info, cfg), nt)
}

async fn wait_for_change(h: &ModelHandle, since: u64, within: Duration) -> Changes {
    let deadline = Instant::now() + within;
    loop {
        let c = h.changes_since(since);
        if !c.events.is_empty() || Instant::now() >= deadline {
            return c;
        }
        sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test(start_paused = true)]
async fn initial_read_builds_the_model() {
    let (h, _) = start(
        sim_with(vec![clock_slot(), attn_slot()]),
        TrackerConfig::default(),
    );
    let m = h.ready().await.unwrap();
    assert_eq!(m.preset.name, "Huron");
    assert_eq!(m.preset.slots.len(), 2);
    let clock = &m.preset.slots[0];
    assert_eq!(
        (clock.guid.as_str(), clock.name.as_str()),
        ("clck", "Clock")
    );
    assert_eq!(
        clock.shape.parameters[1].enums,
        vec!["Internal", "External"]
    );
    assert_eq!(clock.values[0].raw, 1200);
    assert_eq!(clock.shape.pages[0].parameters, vec![0, 1]);
    assert_eq!(m.library[0].guid, "clck");
    assert_eq!(m.unit_strings, vec!["", "Hz"]);
    assert_eq!(m.info.io.unwrap().aux, 44);
    assert_eq!(m.preset.bus_names, vec!["Input 1", "Output 1"]);
    assert_eq!(m.revision, 0);
}

#[tokio::test(start_paused = true)]
async fn outside_value_change_is_found_on_demand() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, _) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();
    sleep(Duration::from_secs(1)).await;
    sim.lock().unwrap().slots[0].values[0] = 1300;
    h.ensure_fresh(Fresh::Values).await;
    let c = h.changes_since(0);
    assert_eq!(c.revision, 1);
    assert_eq!(c.events[0].source, Source::Outside);
    assert!(
        matches!(&c.events[0].change, Change::ValueChanged { slot: 0, parameter: 0, old, new } if old.raw == 1200 && new.raw == 1300)
    );
    assert_eq!(h.current().unwrap().preset.slots[0].values[0].raw, 1300);
    assert_eq!(h.current().unwrap().revision, 1);
}

#[tokio::test(start_paused = true)]
async fn a_cc_from_the_nt_triggers_an_immediate_read() {
    let mut slot = clock_slot();
    slot.extra.maps.insert(0, midi_map_bytes(15, 0x76, 0)); // ch 16, CC 118
    let sim = sim_with(vec![slot]);
    let (h, nt) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();
    sim.lock().unwrap().slots[0].values[0] = 900;
    nt.inject.send(vec![0xBF, 0x76, 33]).unwrap();
    let c = wait_for_change(&h, 0, Duration::from_millis(500)).await;
    assert_eq!(c.events.len(), 1, "found right after the CC");
}

#[tokio::test(start_paused = true)]
async fn added_slot_is_one_structural_change_and_its_shape_is_read() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, _) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();
    sleep(Duration::from_secs(1)).await;
    sim.lock().unwrap().slots.push(attn_slot());
    h.ensure_fresh(Fresh::Preset).await;
    let c = h.changes_since(0);
    assert_eq!(c.events.len(), 1);
    assert!(
        matches!(&c.events[0].change, Change::SlotsChanged { before, after } if before.len() == 1 && after.len() == 2)
    );
    let m = h.current().unwrap();
    assert_eq!(m.preset.slots[1].shape.parameters[0].info.name, "Scale");
}

#[tokio::test(start_paused = true)]
async fn program_change_rereads_the_shape() {
    let sim = sim_with(vec![attn_slot()]);
    let (h, _) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();
    sleep(Duration::from_secs(1)).await;
    {
        let mut s = sim.lock().unwrap();
        s.slots[0].params.push(SimParam {
            name: "Offset",
            max: 10,
            unit: 0,
            enums: vec![],
        });
        s.slots[0].values.push(3);
    }
    h.ensure_fresh(Fresh::Slot {
        slot: 0,
        detail: false,
    })
    .await;
    let c = h.changes_since(0);
    assert!(matches!(
        &c.events[0].change,
        Change::SlotChanged { slot: 0, .. }
    ));
    let m = h.current().unwrap();
    assert_eq!(m.preset.slots[0].shape.parameters.len(), 2);
    assert_eq!(m.preset.slots[0].values[1].raw, 3);
}

#[tokio::test(start_paused = true)]
async fn bus_rename_is_found_by_routing_read() {
    let sim = sim_with(vec![attn_slot()]);
    let (h, _) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();
    sleep(Duration::from_secs(1)).await;
    sim.lock().unwrap().buses[0] = "Kick".into();
    h.ensure_fresh(Fresh::Routing).await;
    let c = h.changes_since(0);
    assert!(c.events.iter().any(|e| e.change
        == Change::BusNameChanged {
            bus: 1,
            old: "Input 1".into(),
            new: "Kick".into()
        }));
}

#[tokio::test(start_paused = true)]
async fn unresponsive_and_back_are_events_and_trigger_a_full_read() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, _) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();
    sleep(Duration::from_secs(1)).await;
    sim.lock().unwrap().silent.store(true, Ordering::SeqCst);
    // Detected on the next request (no idle polling).
    h.ensure_fresh(Fresh::Values).await;
    let c = wait_for_change(&h, 0, Duration::from_secs(5)).await;
    assert_eq!(
        c.events[0].change,
        Change::Health {
            state: "unresponsive".into()
        }
    );
    {
        let mut s = sim.lock().unwrap();
        s.slots[0].values[0] = 444;
        s.silent.store(false, Ordering::SeqCst);
    }
    let down = c.revision;
    let c = wait_for_change(&h, down, Duration::from_secs(10)).await;
    assert_eq!(
        c.events[0].change,
        Change::Health {
            state: "responsive".into()
        }
    );
    sleep(Duration::from_secs(2)).await;
    let c = h.changes_since(down);
    assert!(
        c.events
            .iter()
            .any(|e| matches!(&e.change, Change::ValueChanged { new, .. } if new.raw == 444)),
        "the full read after recovery reports what changed meanwhile"
    );
}

#[tokio::test(start_paused = true)]
async fn refresh_reads_now_and_returns_the_revision() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, _) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();
    sim.lock().unwrap().name = "Other".into();
    let rev = h.refresh().await.unwrap();
    assert_eq!(rev, 1);
    assert_eq!(h.current().unwrap().preset.name, "Other");
    assert!(
        h.changes_since(0)
            .events
            .iter()
            .any(|e| matches!(e.change, Change::PresetChanged { .. }))
    );
}

fn lua_slot(program: &'static str, second: &'static str) -> SimSlot {
    SimSlot {
        guid: "lua ",
        name: "Lua Script",
        params: vec![
            SimParam {
                name: "Program",
                max: 100,
                unit: 16,
                enums: vec![],
            },
            SimParam {
                name: second,
                max: 100,
                unit: 0,
                enums: vec![],
            },
        ],
        values: vec![0, 10],
        mapped: vec![],
        strings: vec![(0, program)],
        extra: SlotExtra::default(),
    }
}

#[tokio::test(start_paused = true)]
async fn removing_a_slot_does_not_leave_its_mappings_on_the_next() {
    let mut mapped = clock_slot();
    mapped.mapped = vec![5];
    let sim = sim_with(vec![mapped, clock_slot()]);
    let (h, _) = start(sim.clone(), TrackerConfig::default());
    let m = h.ready().await.unwrap();
    assert_eq!(m.preset.slots[0].mappings.len(), 1);
    assert!(m.preset.slots[1].mappings.is_empty());
    sim.lock().unwrap().slots.remove(0);
    sleep(Duration::from_secs(1)).await;
    h.ensure_fresh(Fresh::Values).await;
    let c = h.changes_since(0);
    assert!(matches!(&c.events[0].change, Change::SlotsChanged { .. }));
    let m = h.current().unwrap();
    assert_eq!(m.preset.slots.len(), 1);
    assert!(
        m.preset.slots[0].mappings.is_empty(),
        "read again on escalation, not left stale"
    );
}

#[tokio::test(start_paused = true)]
async fn lua_program_change_with_the_same_parameter_count_rereads_the_shape() {
    let sim = sim_with(vec![lua_slot("a.lua", "Rate"), lua_slot("b.lua", "Depth")]);
    let (h, _) = start(sim.clone(), TrackerConfig::default());
    let m = h.ready().await.unwrap();
    let name = |m: &NtModel, s: usize| m.preset.slots[s].shape.parameters[1].info.name.clone();
    assert_eq!(
        (name(&m, 0), name(&m, 1)),
        ("Rate".into(), "Depth".into()),
        "two Lua slots never share a shape"
    );
    sleep(Duration::from_secs(1)).await;
    {
        let mut s = sim.lock().unwrap();
        s.slots[0].values[0] = 1;
        s.slots[0].strings = vec![(0, "c.lua")];
        s.slots[0].params[1].name = "Cutoff";
    }
    h.ensure_fresh(Fresh::Slot {
        slot: 0,
        detail: false,
    })
    .await;
    let c = h.changes_since(0);
    assert!(
        c.events
            .iter()
            .any(|e| matches!(e.change, Change::SlotChanged { slot: 0, .. }))
    );
    assert_eq!(name(&h.current().unwrap(), 0), "Cutoff");
}

#[tokio::test(start_paused = true)]
async fn bus_rename_updates_bus_enum_strings() {
    let mut slot = attn_slot();
    slot.params.push(SimParam {
        name: "Input",
        max: 2,
        unit: 1,
        enums: vec![BUSES],
    });
    slot.values.push(1);
    let sim = sim_with(vec![slot]);
    let (h, _) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();
    sleep(Duration::from_secs(1)).await;
    sim.lock().unwrap().buses[0] = "Kick".into();
    h.ensure_fresh(Fresh::Routing).await;
    let m = h.current().unwrap();
    assert_eq!(
        m.preset.slots[0].shape.parameters[1].enums,
        vec!["Kick", "Output 1"]
    );
}

#[tokio::test(start_paused = true)]
async fn initial_read_is_retried_until_the_nt_answers() {
    let sim = sim_with(vec![clock_slot()]);
    sim.lock().unwrap().silent.store(true, Ordering::SeqCst);
    let (h, _) = start(sim.clone(), TrackerConfig::default());
    sleep(Duration::from_secs(5)).await;
    assert!(h.current().is_none());
    let refresh = tokio::spawn({
        let h = h.clone();
        async move { h.refresh().await }
    });
    sim.lock().unwrap().silent.store(false, Ordering::SeqCst);
    let m = tokio::time::timeout(Duration::from_secs(30), h.ready())
        .await
        .expect("initial read finishes once the NT answers")
        .unwrap();
    assert_eq!(m.preset.slots.len(), 1);
    assert!(
        refresh.await.unwrap().is_ok(),
        "a refresh during the initial read waits for it"
    );
}

// ---------------------------------------------------------------------------
// Confirmed changes (spec §6)

use crate::edit::setting::{SettingInput, SettingRef};
use crate::edit::{Edit, EditRequest, MappingFields, MappingKind, MidiType, StylePatch, ValueSpec};
use crate::view::{Expect, ParamRef};

fn quiet() -> TrackerConfig {
    TrackerConfig::default()
}

async fn edit(
    h: &ModelHandle,
    expect: Option<Expect>,
    e: Edit,
) -> Result<serde_json::Value, ToolError> {
    h.edit(EditRequest {
        request: "r1".into(),
        expect,
        edit: e,
    })
    .await
}

fn by_number(n: u16) -> ParamRef {
    ParamRef {
        parameter: Some(n),
        ..ParamRef::default()
    }
}

fn set(slot: usize, n: u16, v: ValueSpec) -> Edit {
    Edit::SetParameter {
        slot,
        parameter: by_number(n),
        value: v,
        expect_value: None,
    }
}

#[tokio::test(start_paused = true)]
async fn set_parameter_is_confirmed_and_recorded_as_the_clients() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, nt) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let r = edit(&h, None, set(0, 0, ValueSpec::Raw(1400)))
        .await
        .unwrap();
    assert_eq!(
        (r["value"].clone(), r["requested"].clone()),
        (1400.into(), 1400.into())
    );
    assert_eq!(r["revision"], 1);
    assert_eq!(sim.lock().unwrap().slots[0].values[0], 1400);
    let c = h.changes_since(0);
    assert_eq!(
        c.events[0].source,
        Source::Client {
            request: "r1".into()
        }
    );
    assert_eq!(h.current().unwrap().preset.slots[0].values[0].raw, 1400);
    // A write, its read-back, and the slot's bus use (its values changed):
    // nothing else.
    let cmds = nt.cmds();
    let at = cmds.iter().rposition(|c| *c == 0x46).unwrap();
    assert_eq!(&cmds[at..], &[0x46, 0x44, 0x61]);
}

#[tokio::test(start_paused = true)]
async fn clamped_values_and_enum_text() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let r = edit(&h, None, set(0, 0, ValueSpec::Raw(5000)))
        .await
        .unwrap();
    assert_eq!(
        (r["value"].clone(), r["clamped"].clone()),
        (3000.into(), true.into())
    );
    let r = edit(&h, None, set(0, 1, ValueSpec::Text("external".into())))
        .await
        .unwrap();
    assert_eq!(r["value"], 1);
    let e = edit(&h, None, set(0, 1, ValueSpec::Text("MIDI".into())))
        .await
        .unwrap_err();
    assert_eq!(e.code, "not_found");
    assert_eq!(
        e.current.unwrap()["options"],
        serde_json::json!(["Internal", "External"])
    );
    let e = edit(&h, None, set(0, 0, ValueSpec::Text("fast".into())))
        .await
        .unwrap_err();
    assert_eq!(e.code, "invalid_argument");
}

#[tokio::test(start_paused = true)]
async fn expectations_refuse_before_anything_is_sent() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, nt) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let e = edit(
        &h,
        Some(Expect {
            guid: "attn".into(),
            specifications: None,
        }),
        set(0, 0, ValueSpec::Raw(1)),
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, "stale_expectation");
    let e = edit(
        &h,
        None,
        Edit::SetParameter {
            slot: 0,
            parameter: by_number(0),
            value: ValueSpec::Raw(1),
            expect_value: Some(999),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, "stale_expectation");
    assert_eq!(e.current.unwrap()["value"], 1200);
    assert!(!nt.cmds().contains(&0x46));
}

#[tokio::test(start_paused = true)]
async fn an_ignored_write_is_not_confirmed() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    sim.lock().unwrap().ignore_writes = true;
    let e = edit(&h, None, set(0, 0, ValueSpec::Raw(1300)))
        .await
        .unwrap_err();
    assert_eq!(e.code, "not_confirmed");
    assert_eq!(e.current.unwrap()["value"], 1200);
}

#[tokio::test(start_paused = true)]
async fn midi_mapping_and_perf_page_item() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let r = edit(
        &h,
        None,
        Edit::SetMapping {
            slot: 0,
            parameter: by_number(0),
            kind: MappingKind::Midi,
            fields: MappingFields {
                cc: Some(74),
                channel: Some(2),
                enabled: Some(true),
                midi_type: Some(MidiType::Cc),
                min: Some(0),
                max: Some(3000),
                ..MappingFields::default()
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(r["mapping"]["midi"]["cc"], 74);
    assert_eq!(r["mapping"]["midi"]["channel"], 2);
    let m = h.current().unwrap();
    assert!(m.preset.slots[0].mappings[&0].is_active());
    assert!(h.changes_since(0).events.iter().any(|e| e.change
        == Change::MappingChanged {
            slot: 0,
            parameter: 0
        }));

    let r = edit(
        &h,
        None,
        Edit::SetMapping {
            slot: 0,
            parameter: by_number(0),
            kind: MappingKind::PerfPage,
            fields: MappingFields {
                item: Some(3),
                upper_label: Some("Tempo".into()),
                ..MappingFields::default()
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(
        r["perf_page_item"]["max"], 3000,
        "defaults to the parameter's range"
    );
    assert_eq!(
        h.current().unwrap().preset.perf_items[0].upper_label,
        "Tempo"
    );

    let e = edit(
        &h,
        None,
        Edit::SetMapping {
            slot: 0,
            parameter: by_number(0),
            kind: MappingKind::Cv,
            fields: MappingFields {
                cc: Some(1),
                ..MappingFields::default()
            },
        },
    )
    .await
    .unwrap_err();
    assert!(e.message.contains("cc"));
}

#[tokio::test(start_paused = true)]
async fn add_move_respecify_remove() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let r = edit(
        &h,
        None,
        Edit::AddAlgorithm {
            guid: "attn".into(),
            specifications: Some(vec![2]),
            position: Some(0),
        },
    )
    .await
    .unwrap();
    assert_eq!(r["slot"], 0);
    assert_eq!(r["steps"], serde_json::json!(["add", "move"]));
    let m = h.current().unwrap();
    assert_eq!(m.preset.slots[0].guid, "attn");
    assert_eq!(m.preset.slots[0].shape.parameters.len(), 2);

    let r = edit(
        &h,
        Some(Expect {
            guid: "attn".into(),
            specifications: Some(vec![2]),
        }),
        Edit::RespecifyAlgorithm {
            slot: 0,
            specifications: vec![3],
        },
    )
    .await
    .unwrap();
    assert_eq!(r["parameters"], 3);
    let e = edit(
        &h,
        None,
        Edit::RespecifyAlgorithm {
            slot: 0,
            specifications: vec![9],
        },
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, "invalid_argument");

    edit(&h, None, Edit::MoveAlgorithm { slot: 0, to: 1 })
        .await
        .unwrap();
    assert_eq!(h.current().unwrap().preset.slots[1].guid, "attn");

    let r = edit(&h, None, Edit::RemoveAlgorithm { slot: 1 })
        .await
        .unwrap();
    assert_eq!(r["removed"], "attn");
    assert_eq!(h.current().unwrap().preset.slots.len(), 1);
    let sources: Vec<_> = h
        .changes_since(0)
        .events
        .into_iter()
        .map(|e| e.source)
        .collect();
    assert!(sources.iter().all(|s| matches!(s, Source::Client { .. })));
}

#[tokio::test(start_paused = true)]
async fn adding_a_plugin_loads_it_first() {
    let sim = sim_with(vec![]);
    let (h, nt) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let r = edit(
        &h,
        None,
        Edit::AddAlgorithm {
            guid: "plug".into(),
            specifications: None,
            position: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(r["steps"], serde_json::json!(["load plug-in", "add"]));
    let cmds = nt.cmds();
    let load = cmds.iter().position(|c| *c == 0x38).unwrap();
    assert_eq!(cmds[load + 1], 0x31, "library entry re-read before adding");
    assert!(h.current().unwrap().library[2].is_loaded);
    let e = edit(
        &h,
        None,
        Edit::AddAlgorithm {
            guid: "nope".into(),
            specifications: None,
            position: None,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, "not_found");
}

#[tokio::test(start_paused = true)]
async fn names_buses_and_a_new_preset() {
    let mut slot = attn_slot();
    slot.params.push(SimParam {
        name: "Input",
        max: 2,
        unit: 1,
        enums: vec![BUSES],
    });
    slot.values.push(1);
    let sim = sim_with(vec![slot]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let r = edit(
        &h,
        None,
        Edit::RenameSlot {
            slot: 0,
            name: "Kick trim".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(r["name"], "Kick trim");
    assert!(
        edit(
            &h,
            None,
            Edit::RenameSlot {
                slot: 0,
                name: "x".repeat(24)
            }
        )
        .await
        .is_err()
    );
    let r = edit(
        &h,
        None,
        Edit::RenamePreset {
            name: "Scratch".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(r["saved"], false);
    // The NT keeps the first 20 characters; a longer name is refused.
    let e = edit(
        &h,
        None,
        Edit::RenamePreset {
            name: "x".repeat(21),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, "invalid_argument");
    edit(
        &h,
        None,
        Edit::RenameBus {
            bus: 1,
            name: "Kick".into(),
        },
    )
    .await
    .unwrap();
    let m = h.current().unwrap();
    assert_eq!(m.preset.bus_names[0], "Kick");
    assert_eq!(
        m.preset.slots[0].shape.parameters[1].enums,
        vec!["Kick", "Output 1"]
    );
    let r = edit(
        &h,
        None,
        Edit::RenameBus {
            bus: 1,
            name: String::new(),
        },
    )
    .await
    .unwrap();
    assert_eq!(r["name"], "Input 1");
    assert!(
        edit(
            &h,
            None,
            Edit::RenameBus {
                bus: 3,
                name: "x".into()
            }
        )
        .await
        .is_err()
    );
    let r = edit(&h, None, Edit::NewPreset).await.unwrap();
    assert_eq!(r["preset"], "Init");
    assert!(h.current().unwrap().preset.slots.is_empty());
}

#[tokio::test(start_paused = true)]
async fn edits_are_refused_while_the_nt_is_unresponsive() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, _) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();
    sleep(Duration::from_secs(1)).await;
    sim.lock().unwrap().silent.store(true, Ordering::SeqCst);
    h.ensure_fresh(Fresh::Values).await;
    wait_for_change(&h, 0, Duration::from_secs(5)).await;
    let e = edit(&h, None, set(0, 0, ValueSpec::Raw(1)))
        .await
        .unwrap_err();
    assert_eq!(e.code, "nt_unresponsive");
    assert_eq!(e.message, "NT not responding");
}

#[tokio::test(start_paused = true)]
async fn a_background_sweep_gives_way_to_an_edit() {
    // A big slot makes the reconnect full read long.
    let mut big = attn_slot();
    big.params = vec![big.params[0].clone(); 120];
    big.values = vec![50; 120];
    let sim = sim_with(vec![big, clock_slot()]);
    // With pipelined chunks of 12, headers+values take ~20 ms and 120 mappings
    // take 10 chunks (~50 ms at 5 ms/chunk), so an edit at 30 ms interrupts mid-sweep.
    sim.lock().unwrap().reply_delay = Duration::from_millis(5);
    let (h, nt) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();
    let read_so_far = nt.cmds().len();
    // A quick replug starts a background full read of all 120 mappings.
    nt.replug();
    sleep(Duration::from_millis(30)).await;
    edit(&h, None, set(1, 0, ValueSpec::Raw(1000)))
        .await
        .unwrap();
    let cmds = nt.cmds();
    let write = cmds.iter().rposition(|c| *c == 0x46).unwrap();
    let mappings = cmds[read_so_far..write]
        .iter()
        .filter(|c| **c == 0x4B)
        .count();
    assert!(mappings > 0, "the full read had started");
    assert!(
        mappings < 60,
        "the edit did not wait for the whole full read"
    );
}

#[tokio::test(start_paused = true)]
async fn structural_edits_wait_for_the_nt_to_apply_them() {
    // The NT answers the read after a structural write from the old state,
    // and never answers a header read for a slot that has gone.
    let sim = sim_with(vec![clock_slot(), attn_slot(), clock_slot()]);
    sim.lock().unwrap().lag = true;
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    edit(&h, None, Edit::RemoveAlgorithm { slot: 2 })
        .await
        .unwrap();
    edit(&h, None, Edit::MoveAlgorithm { slot: 1, to: 0 })
        .await
        .unwrap();
    edit(
        &h,
        None,
        Edit::RespecifyAlgorithm {
            slot: 0,
            specifications: vec![2],
        },
    )
    .await
    .unwrap();
    edit(
        &h,
        None,
        Edit::AddAlgorithm {
            guid: "clck".into(),
            specifications: None,
            position: Some(0),
        },
    )
    .await
    .unwrap();
    let guids: Vec<_> = h
        .current()
        .unwrap()
        .preset
        .slots
        .iter()
        .map(|s| s.guid.clone())
        .collect();
    assert_eq!(guids, ["clck", "attn", "clck"]);
    let r = edit(&h, None, Edit::NewPreset).await.unwrap();
    assert_eq!(r["preset"], "Init");
    assert!(
        !h.changes_since(0)
            .events
            .iter()
            .any(|e| matches!(e.change, Change::Health { .. })),
        "a read went unanswered"
    );
}

#[tokio::test(start_paused = true)]
async fn loading_a_preset_waits_for_it_to_fill() {
    let sim = sim_with(vec![clock_slot()]);
    sim.lock().unwrap().lag = true;
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let load = |path: &str, append: bool| Edit::LoadPreset {
        path: path.into(),
        append,
    };
    let r = edit(&h, None, load("/presets/Other.json", false))
        .await
        .unwrap();
    assert_eq!(r["preset"], "Other");
    assert_eq!(r["slots"].as_array().unwrap().len(), 2);
    let r = edit(&h, None, load("/presets/Other.json", true))
        .await
        .unwrap();
    assert_eq!(
        (r["preset"].clone(), r["slots"].as_array().unwrap().len()),
        ("Other".into(), 4)
    );

    // The same preset again: it loads, and nothing changes.
    let r = edit(&h, None, load("/presets/Other.json", false))
        .await
        .unwrap();
    assert_eq!(r["slots"].as_array().unwrap().len(), 2);
    let r = edit(&h, None, load("/presets/Other.json", false))
        .await
        .unwrap();
    assert_eq!(r["changes"], serde_json::json!([]));

    let t0 = Instant::now();
    let e = edit(&h, None, load("/presets/Missing.json", false))
        .await
        .unwrap_err();
    assert_eq!(e.code, "not_confirmed");
    assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());

    // Every change was the client's, and none came in afterwards.
    sleep(Duration::from_secs(120)).await;
    let events = h.changes_since(0).events;
    assert!(
        events
            .iter()
            .all(|e| matches!(e.source, Source::Client { .. })),
        "{events:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_slot_going_during_a_sweep_is_not_an_unresponsive_nt() {
    let sim = sim_with(vec![clock_slot(), attn_slot(), clock_slot()]);
    let (h, _) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();
    {
        // Slot 2 goes from the front panel just after the count was read.
        let mut s = sim.lock().unwrap();
        s.slots.pop();
        s.stale_count = Some(3);
    }
    sleep(Duration::from_secs(1)).await;
    h.ensure_fresh(Fresh::Values).await;
    let events = h.changes_since(0).events;
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.change, Change::Health { .. })),
        "{events:?}"
    );
    assert_eq!(h.current().unwrap().preset.slots.len(), 2);
    assert!(events.iter().all(|e| e.source == Source::Outside));
}

#[tokio::test(start_paused = true)]
async fn scaled_values_and_text_parameters() {
    let mut slot = clock_slot();
    slot.params.push(SimParam {
        name: "Label",
        max: 0,
        unit: crate::protocol::unit::TEXT_INPUT,
        enums: vec![],
    });
    slot.values.push(0);
    slot.strings = vec![(2, "old")];
    let sim = sim_with(vec![slot]);
    let (h, nt) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    // No power of ten here: the displayed value is the raw one, rounded.
    let r = edit(&h, None, set(0, 0, ValueSpec::Scaled(1400.6)))
        .await
        .unwrap();
    assert_eq!(r["value"], 1401);
    let e = edit(&h, None, set(0, 0, ValueSpec::Scaled(f64::NAN)))
        .await
        .unwrap_err();
    assert_eq!(e.code, "invalid_argument");
    let r = edit(&h, None, set(0, 2, ValueSpec::Text("Kick bus".into())))
        .await
        .unwrap();
    assert_eq!(r["requested"], "Kick bus");
    assert!(nt.cmds().contains(&0x53));
    assert_eq!(
        h.current().unwrap().preset.slots[0].value_strings[&2],
        "Kick bus"
    );
}

/// A mixer-like slot: a channel whose name renames its parameters.
fn channel_slot(label: Option<&'static str>) -> SimSlot {
    let p = |name, unit| SimParam {
        name,
        max: 1000,
        unit,
        enums: vec![],
    };
    SimSlot {
        guid: "mix2",
        name: "Mixer Stereo",
        params: vec![
            p("1:Gain", 0),
            p("1:Name", crate::protocol::unit::TEXT_INPUT),
        ],
        values: vec![0, 0],
        mapped: vec![],
        strings: label.map(|l| vec![(1, l)]).unwrap_or_default(),
        extra: SlotExtra::default(),
    }
}

#[tokio::test(start_paused = true)]
async fn a_channel_name_renames_its_parameters_in_that_slot_only() {
    let sim = sim_with(vec![channel_slot(Some("Kick")), channel_slot(None)]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let names = |slot: usize| -> Vec<String> {
        h.current().unwrap().preset.slots[slot]
            .shape
            .parameters
            .iter()
            .map(|p| p.info.name.clone())
            .collect()
    };
    // Same algorithm and specifications, each slot its own names.
    assert_eq!(names(0), ["Kick:Gain", "Kick:Name"]);
    assert_eq!(names(1), ["1:Gain", "1:Name"]);
    // Naming a channel through the Bridge.
    let r = edit(&h, None, set(1, 1, ValueSpec::Text("Snare".into())))
        .await
        .unwrap();
    assert_eq!(r["name"], "Snare:Name");
    assert_eq!(names(1), ["Snare:Gain", "Snare:Name"]);
    let by_name = ParamRef {
        name: Some("snare:gain".into()),
        ..ParamRef::default()
    };
    let r = edit(
        &h,
        None,
        Edit::SetParameter {
            slot: 1,
            parameter: by_name,
            value: ValueSpec::Raw(5),
            expect_value: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(r["parameter"], 0);
    // And from the front panel, seen on demand.
    let rev = h.current().unwrap().revision;
    sim.lock().unwrap().slots[0].strings = vec![(1, "Hat")];
    sleep(Duration::from_secs(1)).await;
    h.ensure_fresh(Fresh::Slot {
        slot: 0,
        detail: false,
    })
    .await;
    assert_eq!(names(0), ["Hat:Gain", "Hat:Name"]);
    let events = h.changes_since(rev).events;
    assert!(
        events.iter().any(|e| matches!(
            &e.change,
            Change::ValueStringChanged { slot: 0, parameter: 1, new: Some(t), .. } if t == "Hat"
        )),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e.change, Change::SlotChanged { slot: 0, .. })),
        "{events:?}"
    );
    // And through the tunnel (nt_helper), read back at once.
    sim.lock().unwrap().slots[1].strings = vec![(1, "Tom")];
    h.tunnel_wrote(0x53, b"\x01\x00\x00\x01Tom\0");
    sleep(Duration::from_millis(100)).await;
    assert_eq!(names(1), ["Tom:Gain", "Tom:Name"]);
}

#[tokio::test(start_paused = true)]
async fn setting_a_lua_program_waits_for_it_to_load() {
    let sim = sim_with(vec![lua_slot("a.lua", "Rate")]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let t0 = tokio::time::Instant::now();
    let r = edit(&h, None, set(0, 0, ValueSpec::Raw(2))).await.unwrap();
    assert_eq!(r["value"], 2);
    assert!(t0.elapsed() >= LUA_LOAD, "waited for the load");
    assert!(t0.elapsed() < LUA_LOAD * 2, "but no longer");
    let m = h.current().unwrap();
    assert_eq!(m.preset.slots[0].shape.parameters[1].info.name, "Cutoff");
    assert_eq!(
        m.preset.slots[0].name, "c.lua",
        "a slot takes its program's name"
    );
    // The new shape is the edit's doing, not something found later.
    let events = h.changes_since(0).events;
    assert!(
        events
            .iter()
            .any(|e| matches!(e.change, Change::SlotChanged { slot: 0, .. })),
        "{events:?}"
    );
    assert!(
        events.iter().all(|e| e.source != Source::Outside),
        "{events:?}"
    );
}

/// A Lua Script slot as the NT adds one: bypassed, with no program loaded.
fn bypassed_lua_slot() -> SimSlot {
    let mut s = lua_slot("a.lua", "Rate");
    s.params.insert(
        0,
        SimParam {
            name: "Bypass",
            max: 1,
            unit: 0,
            enums: vec![],
        },
    );
    s.values.insert(0, 1);
    s.strings = vec![(1, "a.lua")];
    s
}

#[tokio::test(start_paused = true)]
async fn a_bypassed_lua_slot_loads_its_program_when_bypass_goes_off() {
    let sim = sim_with(vec![bypassed_lua_slot()]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let r = edit(&h, None, set(0, 1, ValueSpec::Raw(1))).await.unwrap();
    assert!(r["note"].as_str().unwrap().contains("bypassed"), "{r}");
    let m = h.current().unwrap();
    assert_eq!(
        m.preset.slots[0].shape.parameters[2].info.name, "Rate",
        "nothing loaded"
    );
    let r = edit(&h, None, set(0, 0, ValueSpec::Raw(0))).await.unwrap();
    assert!(r.get("note").is_none());
    let m = h.current().unwrap();
    assert_eq!(m.preset.slots[0].shape.parameters[2].info.name, "Depth");
    assert_eq!(m.preset.slots[0].name, "b.lua");
}

#[tokio::test(start_paused = true)]
async fn visual_style_patches_merge_with_what_the_slot_has() {
    let sim = sim_with(vec![clock_slot()]);
    sim.lock().unwrap().slots[0].extra.style = [3, 0, 1, 0, 2];
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let r = edit(
        &h,
        None,
        Edit::SetVisualStyle {
            slot: 0,
            style: StylePatch {
                line_below: Some(true),
                ..StylePatch::default()
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(
        r["visual_style"],
        serde_json::json!({"left_indent": 3, "right_indent": 0, "line_above": true, "line_below": true, "bracket": 2})
    );
    let e = edit(
        &h,
        None,
        Edit::SetVisualStyle {
            slot: 0,
            style: StylePatch {
                left_indent: Some(16),
                ..StylePatch::default()
            },
        },
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, "invalid_argument");
}

#[tokio::test(start_paused = true)]
async fn cv_and_i2c_mappings_and_turning_a_perf_item_off() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let map = |kind, fields| Edit::SetMapping {
        slot: 0,
        parameter: by_number(0),
        kind,
        fields,
    };
    let r = edit(
        &h,
        None,
        map(
            MappingKind::Cv,
            MappingFields {
                input: Some(5),
                unipolar: Some(true),
                delta: Some(10),
                ..MappingFields::default()
            },
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        (
            r["mapping"]["cv"]["input"].clone(),
            r["mapping"]["cv"]["delta"].clone()
        ),
        (5.into(), 10.into())
    );
    let r = edit(
        &h,
        None,
        map(
            MappingKind::I2c,
            MappingFields {
                cc: Some(200),
                enabled: Some(true),
                ..MappingFields::default()
            },
        ),
    )
    .await
    .unwrap();
    assert_eq!(r["mapping"]["i2c"]["cc"], 200);
    assert_eq!(r["mapping"]["cv"]["input"], 5, "other sections kept");

    edit(
        &h,
        None,
        map(
            MappingKind::PerfPage,
            MappingFields {
                item: Some(2),
                ..MappingFields::default()
            },
        ),
    )
    .await
    .unwrap();
    assert_eq!(h.current().unwrap().preset.perf_items.len(), 1);
    let r = edit(
        &h,
        None,
        map(
            MappingKind::PerfPage,
            MappingFields {
                item: Some(2),
                enabled: Some(false),
                ..MappingFields::default()
            },
        ),
    )
    .await
    .unwrap();
    assert_eq!(r["perf_page_item"], serde_json::Value::Null);
    assert!(h.current().unwrap().preset.perf_items.is_empty());
}

#[tokio::test(start_paused = true)]
async fn unconfirmable_edits_are_sent_and_say_so() {
    use crate::edit::{DisplayMode, Remote};
    let sim = sim_with(vec![clock_slot()]);
    let (h, nt) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    for e in [
        Edit::SetDisplayMode {
            mode: DisplayMode::Overview,
        },
        Edit::RemoteControl {
            action: Remote::Press(2),
        },
        Edit::FocusParameter {
            slot: 0,
            parameter: ParamRef {
                parameter: Some(1),
                ..Default::default()
            },
        },
        Edit::Wake,
    ] {
        let r = edit(&h, None, e).await.unwrap();
        assert_eq!(
            (r["sent"].clone(), r["confirmed"].clone()),
            (true.into(), false.into())
        );
    }
    let r = edit(
        &h,
        None,
        Edit::SendTuning {
            scl: Some("! a.scl\nA\n 1\n 2/1\n".into()),
            kbm: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(r["sent"], serde_json::json!(["scl"]));
    // A bad file refuses the whole call: the good one is not sent either.
    for (scl, kbm) in [(Some("! b.scl\n"), Some("caf\u{e9}")), (None, None)] {
        let e = edit(
            &h,
            None,
            Edit::SendTuning {
                scl: scl.map(Into::into),
                kbm: kbm.map(Into::into),
            },
        )
        .await
        .unwrap_err();
        assert_eq!(e.code, "invalid_argument");
    }
    let sent: Vec<Vec<u8>> = nt
        .log
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, m)| [0x20, 0x78, 0x4A, 0x07, 0x11, 0x12].contains(&m[6]))
        .map(|(_, m)| m[6..m.len() - 1].to_vec())
        .collect();
    let mut scl = vec![0x11, 0];
    scl.extend(b"! a.scl\nA\n 1\n 2/1\n");
    assert_eq!(
        sent,
        vec![
            vec![0x20, 2],
            vec![0x78, 1, 2],
            vec![0x4A, 0, 0, 0, 1],
            vec![0x07],
            scl
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_revert_puts_settings_back_and_follows_the_sysex_id_home() {
    let sim = sim_with(vec![clock_slot()]);
    sim.lock().unwrap().settings.push(("SysEx Device ID", 0, 0));
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    // Unsaved: a setting, then the SysEx ID.
    edit(
        &h,
        None,
        set_setting(Some(1), None, SettingInput::Number(7), false),
    )
    .await
    .unwrap();
    edit(
        &h,
        None,
        set_setting(Some(2), None, SettingInput::Number(9), false),
    )
    .await
    .unwrap();
    assert_eq!(h.current().unwrap().info.sysex_id, 9);
    let r = edit(&h, None, Edit::RevertSettings).await.unwrap();
    assert_eq!(
        (r["reverted"].clone(), r["confirmed"].clone()),
        (true.into(), false.into())
    );
    assert_eq!(r["sysex_id"], 0);
    assert_eq!(h.current().unwrap().info.sysex_id, 0);
    let changed: Vec<_> = r["changes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| (c["name"].clone(), c["new"]["raw"].clone()))
        .collect();
    assert_eq!(
        changed,
        vec![
            ("Pot threshold".into(), 5.into()),
            ("SysEx Device ID".into(), 0.into())
        ]
    );
    assert!(r["note"].as_str().unwrap().contains("SysEx ID"));
    // Nothing unsaved: a revert changes nothing, and the NT stays put.
    let r = edit(&h, None, Edit::RevertSettings).await.unwrap();
    assert_eq!(r["changes"], serde_json::json!([]));
    assert_eq!(h.current().unwrap().info.sysex_id, 0);
}

#[tokio::test(start_paused = true)]
async fn moves_among_identical_slots_cannot_be_confirmed() {
    let sim = sim_with(vec![clock_slot(), clock_slot(), attn_slot()]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let r = edit(&h, None, Edit::MoveAlgorithm { slot: 0, to: 1 })
        .await
        .unwrap();
    assert_eq!(r["confirmed"], false);
    // A name tells them apart.
    edit(
        &h,
        None,
        Edit::RenameSlot {
            slot: 1,
            name: "Second".into(),
        },
    )
    .await
    .unwrap();
    let r = edit(&h, None, Edit::MoveAlgorithm { slot: 1, to: 0 })
        .await
        .unwrap();
    assert!(r.get("confirmed").is_none());
    assert_eq!(h.current().unwrap().preset.slots[0].name, "Second");
    // The NT ignores it: not confirmed, though the GUIDs would match.
    sim.lock().unwrap().ignore_writes = true;
    let e = edit(&h, None, Edit::MoveAlgorithm { slot: 0, to: 1 })
        .await
        .unwrap_err();
    assert_eq!(e.code, "not_confirmed");
}

#[tokio::test(start_paused = true)]
async fn name_resets_and_ignored_renames() {
    let mut slot = attn_slot();
    slot.params.push(SimParam {
        name: "Input",
        max: 2,
        unit: 1,
        enums: vec![BUSES],
    });
    slot.values.push(1);
    let sim = sim_with(vec![clock_slot(), slot]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    edit(
        &h,
        None,
        Edit::RenameSlot {
            slot: 0,
            name: "Mine".into(),
        },
    )
    .await
    .unwrap();
    let r = edit(
        &h,
        None,
        Edit::RenameSlot {
            slot: 0,
            name: String::new(),
        },
    )
    .await
    .unwrap();
    assert_eq!(r["name"], "Clock", "the algorithm's own name");
    edit(
        &h,
        None,
        Edit::RenameBus {
            bus: 1,
            name: "Kick ".into(),
        },
    )
    .await
    .unwrap();
    sim.lock().unwrap().ignore_writes = true;
    let e = edit(
        &h,
        None,
        Edit::RenameSlot {
            slot: 0,
            name: "Clock 2".into(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, "not_confirmed");
    let e = edit(
        &h,
        None,
        Edit::RenameSlot {
            slot: 0,
            name: "Mine".into(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, "not_confirmed");
    let e = edit(
        &h,
        None,
        Edit::RenameBus {
            bus: 1,
            name: String::new(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, "not_confirmed", "still Kick, not Input 1");
}

#[tokio::test(start_paused = true)]
async fn an_edit_whose_client_went_away_is_not_made() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, nt) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let (tx, rx) = oneshot::channel();
    drop(rx);
    h.edits_waiting.fetch_add(1, Ordering::SeqCst);
    h.commands
        .try_send(Command::Edit(
            Box::new(EditRequest {
                request: "gone".into(),
                expect: None,
                edit: set(0, 0, ValueSpec::Raw(10)),
            }),
            tx,
        ))
        .unwrap();
    sleep(Duration::from_millis(100)).await;
    assert!(!nt.cmds().contains(&0x46));
    assert_eq!(h.edits_waiting.load(Ordering::SeqCst), 0);
}

// ---------------------------------------------------------------------------
// Read-back after tunnel writes (spec §10)

fn p16(slot: u8, p: i32) -> Vec<u8> {
    let mut v = vec![slot];
    v.extend(encode16(p));
    v
}

#[tokio::test(start_paused = true)]
async fn a_tunnel_burst_is_read_back_once_and_put_down_to_the_tunnel() {
    let sim = sim_with(vec![clock_slot(), attn_slot()]);
    let (h, nt) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let reads_before = nt.cmds().iter().filter(|c| **c == 0x44).count();
    // The tunnel client's writes went straight to the NT.
    for v in [1300, 1400, 1500] {
        sim.lock().unwrap().slots[0].values[0] = v;
        let mut w = p16(0, 0);
        w.extend(encode16(v));
        h.tunnel_wrote(0x46, &w);
        sleep(Duration::from_millis(10)).await;
    }
    // Reads change nothing and are not read back.
    h.tunnel_wrote(0x44, &[0]);
    sleep(Duration::from_millis(100)).await;
    let reads = nt.cmds().iter().filter(|c| **c == 0x44).count() - reads_before;
    assert_eq!(reads, 1, "one read-back for the burst, of that slot only");
    let events = h.changes_since(0).events;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].source, Source::Tunnel);
    assert_eq!(h.current().unwrap().preset.slots[0].values[0].raw, 1500);
}

#[tokio::test(start_paused = true)]
async fn tunnel_mapping_name_and_bus_writes_are_read_back() {
    let mut slot = attn_slot();
    slot.params.push(SimParam {
        name: "Input",
        max: 2,
        unit: 1,
        enums: vec![BUSES],
    });
    slot.values.push(1);
    let sim = sim_with(vec![clock_slot(), slot]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    {
        let mut s = sim.lock().unwrap();
        let mut d = vec![0u8; 25];
        d[1] = 4;
        s.slots[0].extra.maps.insert(1, d);
        s.slots[1].extra.custom_name = Some("Kick trim".into());
        s.buses[0] = "Kick".into();
        s.name = "Tunnelled".into();
    }
    h.tunnel_wrote(0x4D, &p16(0, 1));
    h.tunnel_wrote(0x51, b"\x01Kick trim\0");
    h.tunnel_wrote(0x5A, b"\x01\x01\x01Kick\0");
    h.tunnel_wrote(0x47, b"Tunnelled\0");
    sleep(Duration::from_millis(100)).await;
    let m = h.current().unwrap();
    assert!(m.preset.slots[0].mappings.contains_key(&1));
    assert_eq!(m.preset.slots[1].name, "Kick trim");
    assert_eq!(m.preset.slots[1].shape.parameters[1].enums[0], "Kick");
    assert_eq!(m.preset.name, "Tunnelled");
    assert!(
        h.changes_since(0)
            .events
            .iter()
            .all(|e| e.source == Source::Tunnel)
    );
}

#[tokio::test(start_paused = true)]
async fn a_tunnel_structural_write_waits_longer_then_reads_the_structure() {
    let sim = sim_with(vec![clock_slot(), attn_slot()]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    sim.lock().unwrap().slots.remove(0);
    h.tunnel_wrote(0x33, &[0]);
    sleep(Duration::from_millis(100)).await;
    assert_eq!(
        h.current().unwrap().preset.slots.len(),
        2,
        "not yet: the NT applies it late"
    );
    sleep(Duration::from_millis(500)).await;
    assert_eq!(h.current().unwrap().preset.slots.len(), 1);
    let events = h.changes_since(0).events;
    assert!(
        events.iter().all(|e| e.source == Source::Tunnel),
        "{events:?}"
    );
}

#[test]
fn tunnel_write_scopes() {
    use super::Scope;
    let s = super::tunnel_scope;
    assert_eq!(s(0x46, &[2, 0, 0, 5, 0, 0, 1]), Some(Scope::Values(2)));
    assert_eq!(s(0x4E, &[1, 0, 1, 2, 8]), Some(Scope::Mapping(1, 130)));
    assert_eq!(s(0x58, &[1, 7, 0]), Some(Scope::Perf(7)));
    assert_eq!(s(0x54, &[3, 1, 0, 0, 0, 0, 0]), Some(Scope::Header(3)));
    assert_eq!(s(0x37, &[0, 1]), Some(Scope::Structure));
    assert_eq!(s(0x38, b"plgn"), Some(Scope::Library));
    assert_eq!(s(0x7A, &[crate::sd::op::RESCAN]), Some(Scope::Library));
    assert_eq!(s(0x66, &[0, 0, 1, 0, 0, 1]), Some(Scope::Settings));
    assert_eq!(s(0x67, &[2]), Some(Scope::SettingsRevert));
    assert_eq!(s(0x78, &[1, 2]), Some(Scope::Unknown));
    assert_eq!(
        s(0x6E, &[]),
        Some(Scope::Unknown),
        "unknown commands may write"
    );
    for (cmd, p) in [
        (0x44, &[0u8][..]),
        (0x22, &[]),
        (0x36, &[1]),
        (0x20, &[2]),
        // Focus, wake, the clock and tuning files change nothing modelled.
        (0x4A, &[1, 0, 0, 3]),
        (0x07, &[]),
        (0x04, &[6, 88, 101, 125, 126]),
        (0x11, &[0, b'!']),
        (0x12, &[0, b'!']),
        (0x50, &[0, 0, 0, 1]),
    ] {
        assert_eq!(s(cmd, p), None, "{cmd:#x}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_structure_check_gives_way_to_a_tunnel_write() {
    let mut big = attn_slot();
    big.params = vec![big.params[0].clone(); 120];
    big.values = vec![50; 120];
    let sim = sim_with(vec![big, clock_slot()]);
    sim.lock().unwrap().reply_delay = Duration::from_millis(10);
    let (h, nt) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();
    // A replug starts a background full read of all 120 mappings.
    nt.replug();
    sleep(Duration::from_millis(30)).await;
    sim.lock().unwrap().name = "Renamed".into();
    h.tunnel_wrote(0x47, b"Renamed\0");
    sleep(Duration::from_millis(80)).await;
    assert_eq!(
        h.current().unwrap().preset.name,
        "Renamed",
        "read back without waiting"
    );
    let events = h.changes_since(0).events;
    assert!(
        events
            .iter()
            .any(|e| e.source == Source::Tunnel && matches!(e.change, Change::PresetChanged { .. })),
        "{events:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn an_edit_reads_back_a_waiting_tunnel_write_first() {
    let sim = sim_with(vec![clock_slot(), attn_slot()]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    // The tunnel changed parameter 0; an MCP edit of parameter 1 follows
    // before the read-back is due.
    sim.lock().unwrap().slots[0].values[0] = 1300;
    let mut w = p16(0, 0);
    w.extend(encode16(1300));
    h.tunnel_wrote(0x46, &w);
    edit(&h, None, set(0, 1, ValueSpec::Raw(3))).await.unwrap();
    let events = h.changes_since(0).events;
    let tunnel: Vec<_> = events
        .iter()
        .filter(|e| e.source == Source::Tunnel)
        .collect();
    assert_eq!(tunnel.len(), 1, "{events:?}");
    assert_eq!(h.current().unwrap().preset.slots[0].values[0].raw, 1300);
}

#[tokio::test(start_paused = true)]
async fn a_tunnel_program_change_rereads_the_shape_as_the_tunnels() {
    let sim = sim_with(vec![lua_slot("a.lua", "Rate")]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    // The NT takes the write, and loads the program a second later.
    let mut w = p16(0, 0);
    w.extend(encode16(2));
    write(&mut sim.lock().unwrap(), 0x46, &w);
    h.tunnel_wrote(0x46, &w);
    sleep(Duration::from_millis(3000)).await;
    let m = h.current().unwrap();
    assert_eq!(m.preset.slots[0].shape.parameters[1].info.name, "Cutoff");
    let events = h.changes_since(0).events;
    assert!(!events.is_empty());
    assert!(
        events.iter().all(|e| e.source == Source::Tunnel),
        "{events:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn an_edit_that_moves_a_bus_reports_the_routing_change() {
    let mut slot = attn_slot();
    slot.params.push(SimParam {
        name: "Input",
        max: 28,
        unit: 1,
        enums: vec![BUSES],
    });
    slot.values.push(1);
    let sim = sim_with(vec![clock_slot(), slot]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let n = h.current().unwrap().preset.slots[1].shape.parameters.len() as u16 - 1;
    let r = edit(&h, None, set(1, n, ValueSpec::Raw(3))).await.unwrap();
    let changed = r["routing_changed"].as_array().expect("routing_changed");
    let buses: Vec<u64> = changed.iter().map(|c| c["bus"].as_u64().unwrap()).collect();
    assert_eq!(buses, vec![1, 3], "{r}");
    // A value that is not a bus changes no routing.
    let r = edit(&h, None, set(1, 0, ValueSpec::Raw(5))).await.unwrap();
    assert!(r.get("routing_changed").is_none(), "{r}");
}

#[tokio::test(start_paused = true)]
async fn a_mapping_edit_with_no_fields_is_refused() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, nt) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let before = nt.cmds().len();
    let e = edit(
        &h,
        None,
        Edit::SetMapping {
            slot: 0,
            parameter: by_number(0),
            kind: MappingKind::Cv,
            fields: MappingFields::default(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, "invalid_argument", "{e:?}");
    assert_eq!(nt.cmds().len(), before, "nothing sent");
}

fn reader_slot(bus: i32) -> SimSlot {
    let mut slot = attn_slot();
    slot.params.push(SimParam {
        name: "Input",
        max: 28,
        unit: 1,
        enums: vec![BUSES],
    });
    slot.values.push(bus);
    slot
}

#[tokio::test(start_paused = true)]
async fn structural_edits_report_routing_changes_and_new_presets_do_not() {
    let sim = sim_with(vec![reader_slot(1), reader_slot(3)]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let buses = |r: &serde_json::Value| -> Vec<u64> {
        r["routing_changed"]
            .as_array()
            .map(|a| a.iter().map(|c| c["bus"].as_u64().unwrap()).collect())
            .unwrap_or_default()
    };
    // Each bus keeps its one reader: nothing changes.
    let r = edit(&h, None, Edit::MoveAlgorithm { slot: 1, to: 0 })
        .await
        .unwrap();
    assert_eq!(buses(&r), Vec::<u64>::new(), "{r}");
    let r = edit(&h, None, Edit::RemoveAlgorithm { slot: 0 })
        .await
        .unwrap();
    assert_eq!(buses(&r), vec![3], "{r}");
    let r = edit(&h, None, Edit::NewPreset).await.unwrap();
    assert!(r.get("routing_changed").is_none(), "{r}");
}

#[tokio::test(start_paused = true)]
async fn plugin_installs_are_refused_before_anything_is_written() {
    let plug = template("plug", &[]).unwrap();
    let sim = sim_with(vec![clock_slot(), plug]);
    sim.lock().unwrap().plugin_loaded = true;
    let (h, nt) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let install = |filename: &str| Edit::InstallPlugin {
        filename: filename.into(),
        bytes: vec![0x7F, b'E', b'L', b'F'],
        overwrite: true,
    };
    for (name, says) in [
        ("x.so", "ends in .o"),
        ("/programs/plug-ins/x.o", "relative"),
        ("../x.o", ".."),
        ("x.o", "will not rescan"),
    ] {
        let e = edit(&h, None, install(name)).await.unwrap_err();
        assert_eq!(e.code, "invalid_argument");
        assert!(e.message.contains(says), "{name}: {}", e.message);
    }
    assert!(
        !nt.cmds().contains(&0x7A),
        "nothing was sent to the SD card"
    );
}

fn install(filename: &str, guid: &str) -> Edit {
    let mut bytes = guid.as_bytes().to_vec();
    bytes.extend(vec![0x11; 1500]);
    Edit::InstallPlugin {
        filename: filename.into(),
        bytes,
        overwrite: false,
    }
}

#[tokio::test(start_paused = true)]
async fn a_plugin_is_installed_rescanned_and_found_in_the_library() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let r = edit(&h, None, install("Grain.o", "GrNt")).await.unwrap();
    assert_eq!(r["path"], "/programs/plug-ins/Grain.o");
    assert_eq!(r["plugins"][0]["guid"], "GrNt", "{r}");
    assert_eq!(r["plugins"][0]["new"], true);
    assert_eq!(
        sim.lock().unwrap().sd["/programs/plug-ins/Grain.o"].len(),
        1504
    );
    let lib = &h.current().unwrap().library;
    assert!(
        lib.iter().any(|a| a.guid == "GrNt"),
        "the model's library has it"
    );
    // The same name in another case is the same file on the card.
    let e = edit(&h, None, install("grain.o", "GrNt"))
        .await
        .unwrap_err();
    assert!(e.message.contains("overwrite"), "{e:?}");
}

#[tokio::test(start_paused = true)]
async fn a_failed_rescan_or_a_missing_plugin_says_the_file_was_written() {
    let sim = sim_with(vec![clock_slot()]);
    sim.lock().unwrap().rescan_fails = true;
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let e = edit(&h, None, install("a.o", "AAAA")).await.unwrap_err();
    assert_eq!(e.code, "nt_error");
    assert_eq!(e.current.unwrap()["written"], true);
    assert!(e.message.contains("Error attempting rescan"));
    // A file the rescan finds nothing in (here: too short to hold a GUID).
    sim.lock().unwrap().rescan_fails = false;
    let e = edit(
        &h,
        None,
        Edit::InstallPlugin {
            filename: "b.o".into(),
            bytes: vec![1, 2],
            overwrite: false,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, "not_confirmed");
    assert_eq!(e.current.unwrap()["written"], true);
}

#[tokio::test(start_paused = true)]
async fn replacing_the_file_of_a_plugin_in_use_is_refused() {
    let sim = sim_with(vec![template("plug", &[]).unwrap()]);
    sim.lock().unwrap().plugin_loaded = true;
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let e = edit(&h, None, install("PLUG.o", "plug")).await.unwrap_err();
    assert!(e.message.contains("in use by slot(s) [0]"), "{e:?}");
}

#[tokio::test(start_paused = true)]
async fn an_unplugged_nt_is_absent_and_read_in_full_when_it_returns() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, nt) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();
    nt.unplug();
    let c = wait_for_change(&h, 0, Duration::from_secs(5)).await;
    assert_eq!(
        c.events[0].change,
        Change::Health {
            state: "absent".into()
        }
    );
    // The model is kept while it is away.
    assert_eq!(h.current().unwrap().preset.slots.len(), 1);
    let gone = c.revision;
    sim.lock().unwrap().slots[0].values[0] = 444;
    sleep(Duration::from_secs(5)).await;
    assert_eq!(
        h.changes_since(gone).events.len(),
        0,
        "nothing read while away"
    );
    nt.replug();
    let c = wait_for_change(&h, gone, Duration::from_secs(5)).await;
    assert_eq!(
        c.events[0].change,
        Change::Health {
            state: "responsive".into()
        }
    );
    sleep(Duration::from_secs(2)).await;
    assert!(
        h.changes_since(gone)
            .events
            .iter()
            .any(|e| matches!(&e.change, Change::ValueChanged { new, .. } if new.raw == 444)),
        "the full read on return reports what changed while it was away"
    );
}

#[tokio::test(start_paused = true)]
async fn an_nt_absent_before_its_first_read_fails_edits_and_is_read_on_return() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, nt) = start(sim.clone(), TrackerConfig::default());
    // Unplugged before the tracker has run at all.
    nt.unplug();
    let e = edit(&h, None, Edit::RenamePreset { name: "x".into() })
        .await
        .unwrap_err();
    assert_eq!(e.code, "nt_absent", "{e:?}");
    h.tunnel_changed(Scope::Values(0));
    sleep(Duration::from_secs(3)).await;
    nt.replug();
    h.ready().await.unwrap();
    // On-demand reads work: nothing failed while absent is still counted as waiting.
    let rev = h.current().unwrap().revision;
    sleep(Duration::from_secs(1)).await;
    sim.lock().unwrap().slots[0].values[0] = 444;
    h.ensure_fresh(Fresh::Values).await;
    let c = h.changes_since(rev);
    assert!(
        c.events
            .iter()
            .any(|e| matches!(&e.change, Change::ValueChanged { new, .. } if new.raw == 444)),
        "{c:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_reboot_too_quick_to_see_is_absent_and_back_with_a_full_read() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, nt) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    sim.lock().unwrap().slots[0].values[0] = 444;
    nt.replug();
    let c = wait_for_change(&h, 0, Duration::from_secs(5)).await;
    let health: Vec<&Change> = c
        .events
        .iter()
        .map(|e| &e.change)
        .filter(|c| matches!(c, Change::Health { .. }))
        .collect();
    assert_eq!(
        health,
        [
            &Change::Health {
                state: "absent".into()
            },
            &Change::Health {
                state: "responsive".into()
            }
        ]
    );
    sleep(Duration::from_secs(2)).await;
    assert!(
        h.changes_since(0)
            .events
            .iter()
            .any(|e| matches!(&e.change, Change::ValueChanged { new, .. } if new.raw == 444)),
        "the full read reports what changed (quiet() has no sweeps of its own)"
    );
}

#[tokio::test(start_paused = true)]
async fn a_program_chosen_on_the_module_is_read_when_it_loads() {
    let sim = sim_with(vec![lua_slot("a.lua", "Rate")]);
    let (h, _) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();
    // Chosen at the front panel: the value changes now, and the program loads
    // a second later. Reading after it loads sees the new parameter name.
    sleep(Duration::from_millis(1100)).await;
    let mut w = p16(0, 0);
    w.extend(encode16(2));
    write(&mut sim.lock().unwrap(), 0x46, &w);
    sleep(Duration::from_millis(2500)).await;
    h.ensure_fresh(Fresh::Slot {
        slot: 0,
        detail: false,
    })
    .await;
    let m = h.current().unwrap();
    assert_eq!(
        m.preset.slots[0].shape.parameters[1].info.name, "Cutoff",
        "escalates on dynamic slot name/program change"
    );
}

#[tokio::test(start_paused = true)]
async fn an_out_of_range_bypass_that_clamps_to_off_waits_for_the_load() {
    let sim = sim_with(vec![bypassed_lua_slot()]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    edit(&h, None, set(0, 0, ValueSpec::Raw(-1))).await.unwrap();
    let m = h.current().unwrap();
    assert_eq!(m.preset.slots[0].name, "a.lua", "the edit saw the load");
    let events = h.changes_since(0).events;
    assert!(
        events.iter().all(|e| e.source != Source::Outside),
        "{events:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn edits_that_load_nothing_do_not_wait() {
    // Bypassed, with its program already in (it carries the program's name).
    let mut slot = bypassed_lua_slot();
    slot.name = "a.lua";
    let sim = sim_with(vec![slot]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let t0 = tokio::time::Instant::now();
    edit(&h, None, set(0, 0, ValueSpec::Raw(0))).await.unwrap();
    assert!(t0.elapsed() < LUA_LOAD, "unbypass with the program in");
    // A Program value out of range that clamps to the one it holds.
    let t0 = tokio::time::Instant::now();
    edit(&h, None, set(0, 1, ValueSpec::Raw(-1))).await.unwrap();
    assert!(t0.elapsed() < LUA_LOAD, "the same program");
}

#[tokio::test(start_paused = true)]
async fn an_action_parameter_that_resets_itself_is_not_refused() {
    let mut slot = clock_slot();
    slot.params.push(SimParam {
        name: "Fire",
        max: 1,
        unit: 0,
        enums: vec![],
    });
    slot.values.push(0);
    let n = slot.params.len() - 1;
    let sim = sim_with(vec![slot]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let r = edit(&h, None, set(0, n as u16, ValueSpec::Raw(1)))
        .await
        .unwrap();
    assert_eq!(r["value"], 0);
    assert_eq!(r["reset"], true, "{r}");
}

#[tokio::test(start_paused = true)]
async fn settings_are_read_and_their_changes_reported() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, _) = start(sim.clone(), TrackerConfig::default());
    let m = h.ready().await.unwrap();
    assert_eq!(m.settings.len(), 2);
    let s = &m.settings[0];
    assert_eq!(
        (
            s.info.name.as_str(),
            s.group.clone(),
            s.value.display.as_str()
        ),
        ("Add algorithms bypassed", vec!["UI".to_string()], "Yes")
    );
    assert_eq!(s.info.enums, vec!["No", "Yes"]);
    // Changed in the NT's menu: found on demand by show_settings.
    sleep(Duration::from_secs(1)).await;
    sim.lock().unwrap().settings[1].2 = 7;
    h.ensure_fresh(Fresh::Settings).await;
    let c = h.changes_since(0);
    assert!(
        c.events.iter().any(|e| e.source == Source::Outside
            && matches!(&e.change, Change::SettingChanged { id: 1, new, .. } if new.raw == Some(7))),
        "{:?}",
        c.events
    );
    assert_eq!(h.current().unwrap().settings[1].value.raw, Some(7));
}

#[tokio::test(start_paused = true)]
async fn a_tunnel_settings_write_is_the_tunnels() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let mut w = encode16(0).to_vec();
    w.extend(encode16(0));
    write(&mut sim.lock().unwrap(), 0x66, &w);
    h.tunnel_wrote(0x66, &w);
    sleep(Duration::from_millis(200)).await;
    let events = h.changes_since(0).events;
    assert!(
        events.iter().any(|e| e.source == Source::Tunnel
            && matches!(&e.change, Change::SettingChanged { id: 0, new, .. } if new.display == "No")),
        "{events:?}"
    );
}

fn set_setting(id: Option<u16>, name: Option<&str>, value: SettingInput, save: bool) -> Edit {
    Edit::SetSetting {
        setting: SettingRef {
            id,
            name: name.map(String::from),
        },
        value,
        save,
    }
}

#[tokio::test(start_paused = true)]
async fn a_setting_is_set_by_name_and_option_and_recorded_as_the_clients() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let r = edit(
        &h,
        None,
        set_setting(
            None,
            Some("UI > add algorithms bypassed"),
            SettingInput::Text("no".into()),
            false,
        ),
    )
    .await
    .unwrap();
    assert_eq!(
        (r["display"].as_str(), r["value"].as_i64()),
        (Some("No"), Some(0)),
        "{r}"
    );
    assert_eq!(r["saved"], false);
    assert_eq!(r["changes"].as_array().unwrap().len(), 1, "{r}");
    let s = sim.lock().unwrap();
    assert_eq!((s.settings[0].2, s.settings_saved), (0, 0));
    drop(s);
    assert!(h.changes_since(0).events.iter().any(|e| matches!(
        (&e.source, &e.change),
        (Source::Client { .. }, Change::SettingChanged { id: 0, .. })
    )));
    assert_eq!(h.current().unwrap().settings[0].value.display, "No");
}

#[tokio::test(start_paused = true)]
async fn saving_settings_follows_a_confirmed_write_only() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let r = edit(
        &h,
        None,
        set_setting(Some(1), None, SettingInput::Number(7), true),
    )
    .await
    .unwrap();
    assert_eq!(
        (r["value"].as_i64(), r["saved"].as_bool()),
        (Some(7), Some(true)),
        "{r}"
    );
    assert_eq!(sim.lock().unwrap().settings_saved, 1);
    // Out of range: refused before anything is sent.
    let e = edit(
        &h,
        None,
        set_setting(Some(1), None, SettingInput::Number(11), true),
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, "invalid_argument");
    // Not taken: not confirmed, and not saved.
    sim.lock().unwrap().ignore_writes = true;
    let e = edit(
        &h,
        None,
        set_setting(Some(1), None, SettingInput::Number(3), true),
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, "not_confirmed");
    assert_eq!(e.current.unwrap()["value"], 7);
    let s = sim.lock().unwrap();
    assert_eq!((s.settings[1].2, s.settings_saved), (7, 1));
}

#[tokio::test(start_paused = true)]
async fn a_new_sysex_id_is_followed_and_one_not_taken_is_not() {
    let sim = sim_with(vec![clock_slot()]);
    sim.lock().unwrap().settings.push(("SysEx Device ID", 0, 0));
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let r = edit(
        &h,
        None,
        set_setting(
            None,
            Some("SysEx Device ID"),
            SettingInput::Number(3),
            false,
        ),
    )
    .await
    .unwrap();
    assert_eq!(r["value"], 3, "{r}");
    assert_eq!(sim.lock().unwrap().sysex_id, 3);
    assert_eq!(h.current().unwrap().info.sysex_id, 3);
    // Still reaching the NT.
    edit(
        &h,
        None,
        set_setting(Some(1), None, SettingInput::Number(6), false),
    )
    .await
    .unwrap();
    // An NT that does not take the new ID keeps answering at the old one.
    sim.lock().unwrap().ignore_writes = true;
    let e = edit(
        &h,
        None,
        set_setting(Some(2), None, SettingInput::Number(4), false),
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, "not_confirmed", "{e:?}");
    assert_eq!(h.current().unwrap().info.sysex_id, 3);
    sim.lock().unwrap().ignore_writes = false;
    edit(
        &h,
        None,
        set_setting(Some(1), None, SettingInput::Number(5), false),
    )
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_save_is_confirmed_by_the_file_and_its_date_stamp() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    let save = |overwrite| Edit::SavePreset { overwrite };
    let r = edit(&h, None, save(false)).await.unwrap();
    assert_eq!(
        (
            r["path"].as_str(),
            r["saved"].as_bool(),
            r["created"].as_bool()
        ),
        (Some("/presets/Huron.json"), Some(true), Some(true)),
        "{r}"
    );
    assert_eq!(r["file"]["modified"], "2026-12-09T00:00:02");
    // There now: refused without overwrite, and nothing is sent.
    let e = edit(&h, None, save(false)).await.unwrap_err();
    assert_eq!(e.code, "invalid_argument");
    assert_eq!(
        e.current.unwrap()["file"]["modified"],
        "2026-12-09T00:00:02"
    );
    assert_eq!(sim.lock().unwrap().stamps["/presets/Huron.json"], 1);
    // Saved again within 2 s of the last: the Bridge waits for the stamp
    // to be able to change.
    let t = Instant::now();
    let r = edit(&h, None, save(true)).await.unwrap();
    assert!(
        t.elapsed() >= Duration::from_millis(1900),
        "{:?}",
        t.elapsed()
    );
    assert_eq!(
        (r["created"].as_bool(), r["file"]["modified"].as_str()),
        (Some(false), Some("2026-12-09T00:00:04")),
        "{r}"
    );
    // A save that leaves no mark is not confirmed.
    sim.lock().unwrap().ignore_writes = true;
    let e = edit(&h, None, save(true)).await.unwrap_err();
    assert_eq!(e.code, "not_confirmed");
}

#[tokio::test(start_paused = true)]
async fn the_nts_clock_is_set_once_it_answers_and_again_after_it_returns() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, nt) = start(sim.clone(), quiet());
    let clock_sets = || {
        nt.log
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, m)| m[6] == 0x04)
            .count()
    };
    h.ready().await.unwrap();
    sleep(Duration::from_millis(100)).await;
    assert_eq!(clock_sets(), 1);
    // Unanswered after it went: the next full read sets it once more.
    nt.replug();
    wait_for_change(&h, 0, Duration::from_secs(5)).await;
    sleep(Duration::from_secs(2)).await;
    assert_eq!(clock_sets(), 2);
    // A sweep that is not a full read leaves it alone.
    h.refresh().await.unwrap();
    assert_eq!(clock_sets(), 2);
}

#[tokio::test(start_paused = true)]
async fn value_strings_skip_unchanged_non_text_parameters() {
    let mut slot = attn_slot();
    slot.params.push(SimParam {
        name: "Scale",
        max: 10,
        unit: 16, // HAS_STRINGS
        enums: vec![],
    });
    slot.params.push(SimParam {
        name: "Empty",
        max: 10,
        unit: 16, // HAS_STRINGS, starts empty
        enums: vec![],
    });
    slot.params.push(SimParam {
        name: "Label",
        max: 0,
        unit: 18, // TEXT_INPUT
        enums: vec![],
    });
    slot.values.extend([0, 0, 0]);
    slot.strings = vec![(1, "Major"), (2, ""), (3, "Ch1")];
    let sim = sim_with(vec![slot]);
    let (h, nt) = start(sim.clone(), quiet());
    h.ready().await.unwrap();

    // A non-string parameter edit reads back only the empty string and the
    // TEXT_INPUT parameter, not the unchanged non-empty HAS_STRINGS one.
    let before = nt.log.lock().unwrap().len();
    edit(&h, None, set(0, 0, ValueSpec::Raw(60))).await.unwrap();
    let asked = |since: usize| -> Vec<u16> {
        nt.log.lock().unwrap()[since..]
            .iter()
            .filter(|(_, m)| m[6] == 0x50)
            .map(|(_, m)| crate::codec::decode_u21(&m[8..11]).unwrap() as u16)
            .collect()
    };
    assert_eq!(asked(before), vec![2, 3]);

    // Once the empty string fills in, only TEXT_INPUT is polled while raw
    // values stay put; changing param 1's raw value queries param 1 again.
    sim.lock().unwrap().slots[0].strings = vec![(1, "Major"), (2, "Loaded"), (3, "Ch1")];
    edit(&h, None, set(0, 0, ValueSpec::Raw(61))).await.unwrap();
    assert_eq!(
        h.current().unwrap().preset.slots[0]
            .value_strings
            .get(&2)
            .map(String::as_str),
        Some("Loaded")
    );

    let before = nt.log.lock().unwrap().len();
    edit(&h, None, set(0, 0, ValueSpec::Raw(62))).await.unwrap();
    assert_eq!(asked(before), vec![3]);

    let before = nt.log.lock().unwrap().len();
    sim.lock().unwrap().slots[0].strings = vec![(1, "Minor"), (2, "Loaded"), (3, "Ch1")];
    edit(&h, None, set(0, 1, ValueSpec::Raw(1))).await.unwrap();
    assert_eq!(asked(before), vec![1, 3]);
    assert_eq!(
        h.current().unwrap().preset.slots[0]
            .value_strings
            .get(&1)
            .map(String::as_str),
        Some("Minor")
    );
}

fn midi_map_bytes(channel: u8, cc: u8, kind: u8) -> Vec<u8> {
    let mut d = vec![0u8; 25];
    d[7] = cc;
    // enabled (bit 0) | channel (bits 3..6)
    d[8] = 1 | ((channel & 0x0F) << 3);
    d[9] = kind << 2;
    d
}

#[tokio::test(start_paused = true)]
async fn an_idle_tracker_sends_nothing_for_ten_minutes() {
    let sim = sim_with(vec![clock_slot(), attn_slot()]);
    let (h, nt) = start(sim, TrackerConfig::default());
    h.ready().await.unwrap();
    // Let the post-initial clock sync settle.
    sleep(Duration::from_millis(50)).await;
    let after_init = nt.log.lock().unwrap().len();
    sleep(Duration::from_secs(600)).await;
    assert_eq!(
        nt.log.lock().unwrap().len(),
        after_init,
        "idle tracker must send zero SysEx messages over 10 minutes"
    );
}

#[tokio::test(start_paused = true)]
async fn read_tools_share_a_freshness_window_and_see_front_panel_changes() {
    let sim = sim_with(vec![clock_slot(), attn_slot()]);
    let (h, nt) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();

    // After the 1 s window, a front-panel change is seen by a slot read,
    // and a second read within 1 s sends nothing.
    sleep(Duration::from_secs(1)).await;
    sim.lock().unwrap().slots[0].values[0] = 1350;
    h.ensure_fresh(Fresh::Slot {
        slot: 0,
        detail: false,
    })
    .await;
    assert_eq!(h.current().unwrap().preset.slots[0].values[0].raw, 1350);
    let sent_before = nt.log.lock().unwrap().len();
    sim.lock().unwrap().slots[0].values[0] = 1400;
    sleep(Duration::from_millis(200)).await;
    h.ensure_fresh(Fresh::Slot {
        slot: 0,
        detail: false,
    })
    .await;
    assert_eq!(
        nt.log.lock().unwrap().len(),
        sent_before,
        "within 1 s freshness window, no extra MIDI traffic"
    );

    // After 1 s, changes_since (Fresh::Values) sees it and is rate-limited too.
    let rev = h.current().unwrap().revision;
    sleep(Duration::from_secs(1)).await;
    h.ensure_fresh(Fresh::Values).await;
    let c = h.changes_since(rev);
    assert!(
        c.events
            .iter()
            .any(|e| matches!(&e.change, Change::ValueChanged { slot: 0, parameter: 0, new, .. } if new.raw == 1400)),
        "{c:?}"
    );
    let sent_before = nt.log.lock().unwrap().len();
    h.ensure_fresh(Fresh::Values).await;
    assert_eq!(
        nt.log.lock().unwrap().len(),
        sent_before,
        "changes_since is rate-limited to at most once a second"
    );

    // A front-panel mapping change is not fetched by detail: false, but IS
    // fetched on demand by show_parameter (one 0x4B) and show_slot(detail).
    sleep(Duration::from_secs(1)).await;
    sim.lock().unwrap().slots[0]
        .extra
        .maps
        .insert(0, midi_map_bytes(0, 7, 0));
    let before = nt.log.lock().unwrap().len();
    h.ensure_fresh(Fresh::Slot {
        slot: 0,
        detail: false,
    })
    .await;
    assert!(
        !nt.cmds()[before..].contains(&0x4B),
        "detail: false sends no 0x4B mapping reads"
    );
    assert!(h.current().unwrap().preset.slots[0].mappings.is_empty());

    let before = nt.log.lock().unwrap().len();
    h.ensure_fresh(Fresh::Parameter {
        slot: 0,
        parameter: by_number(0),
    })
    .await;
    let mapping_reads = nt.cmds()[before..].iter().filter(|&&c| c == 0x4B).count();
    assert_eq!(mapping_reads, 1, "show_parameter reads only its one 0x4B");
    assert!(
        h.current().unwrap().preset.slots[0]
            .mappings
            .contains_key(&0)
    );

    // Detail on slot 1 reads slot 1's mappings.
    sleep(Duration::from_secs(1)).await;
    sim.lock().unwrap().slots[1]
        .extra
        .maps
        .insert(0, midi_map_bytes(1, 10, 0));
    h.ensure_fresh(Fresh::Slot {
        slot: 1,
        detail: true,
    })
    .await;
    assert!(
        h.current().unwrap().preset.slots[1]
            .mappings
            .contains_key(&0)
    );
}

#[tokio::test(start_paused = true)]
async fn a_cc_re_reads_only_its_mapped_slot_and_unmatched_ones_are_ignored() {
    let mut s0 = clock_slot();
    s0.extra.maps.insert(0, midi_map_bytes(0, 1, 0)); // ch 0, CC 1 (7-bit)
    let mut s1 = attn_slot();
    s1.extra.maps.insert(0, midi_map_bytes(0, 2, 3)); // ch 0, CC 2 / 34 (14-bit low)
    let sim = sim_with(vec![s0, s1]);
    let (h, nt) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();

    // Mutate both slots, then send CC 1 (mapped only to slot 0).
    {
        let mut s = sim.lock().unwrap();
        s.slots[0].values[0] = 1111;
        s.slots[1].values[0] = 77;
    }
    let before = nt.log.lock().unwrap().len();
    nt.inject.send(vec![0xB0, 1, 64]).unwrap();
    let c = wait_for_change(&h, 0, Duration::from_millis(500)).await;
    assert_eq!(c.events.len(), 1, "{c:?}");
    assert_eq!(h.current().unwrap().preset.slots[0].values[0].raw, 1111);
    assert_eq!(
        h.current().unwrap().preset.slots[1].values[0].raw,
        50,
        "slot 1 was not queried"
    );
    let queried_slots: Vec<u8> = nt.log.lock().unwrap()[before..]
        .iter()
        .filter(|(_, m)| matches!(m[6], 0x40 | 0x44))
        .map(|(_, m)| m[7])
        .collect();
    assert_eq!(queried_slots, vec![0, 0]);

    // 14-bit LSB CC 34 maps to slot 1 only.
    let rev = h.current().unwrap().revision;
    let before = nt.log.lock().unwrap().len();
    nt.inject.send(vec![0xB0, 34, 12]).unwrap();
    wait_for_change(&h, rev, Duration::from_millis(500)).await;
    assert_eq!(h.current().unwrap().preset.slots[1].values[0].raw, 77);
    let queried_slots: Vec<u8> = nt.log.lock().unwrap()[before..]
        .iter()
        .filter(|(_, m)| matches!(m[6], 0x40 | 0x44))
        .map(|(_, m)| m[7])
        .collect();
    assert_eq!(queried_slots, vec![1, 1]);

    // A CC that matches no mapping (an algorithm's own MIDI output, such as
    // MIDI CC Generator) sends nothing to the NT, however many come.
    let before = nt.log.lock().unwrap().len();
    for v in 0..40u8 {
        nt.inject.send(vec![0xB5, 99, v]).unwrap();
        sleep(Duration::from_millis(10)).await;
    }
    sleep(Duration::from_millis(300)).await;
    assert_eq!(nt.log.lock().unwrap().len(), before, "nothing sent");
}

#[tokio::test(start_paused = true)]
async fn the_cc_echo_of_the_bridges_own_edit_is_not_read_again() {
    let mut s0 = clock_slot();
    s0.extra.maps.insert(0, midi_map_bytes(0, 1, 0)); // ch 0, CC 1
    let sim = sim_with(vec![s0]);
    let (h, nt) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();
    edit(&h, None, set(0, 0, ValueSpec::Raw(1300)))
        .await
        .unwrap();
    // The NT answers a value write with the mapped parameter's CC.
    let before = nt.log.lock().unwrap().len();
    nt.inject.send(vec![0xB0, 1, 61]).unwrap();
    sleep(Duration::from_millis(100)).await;
    assert_eq!(nt.log.lock().unwrap().len(), before, "the echo is not read");
    // A later CC on it is a change from elsewhere: read.
    sleep(Duration::from_millis(400)).await;
    sim.lock().unwrap().slots[0].values[0] = 1400;
    nt.inject.send(vec![0xB0, 1, 66]).unwrap();
    sleep(Duration::from_millis(100)).await;
    assert_eq!(h.current().unwrap().preset.slots[0].values[0].raw, 1400);
}

#[tokio::test(start_paused = true)]
async fn a_burst_of_more_than_eight_ccs_triggers_a_full_read() {
    // A slot of ten parameters, each mapped to CC 10 + its number.
    const NAMES: [&str; 10] = ["P0", "P1", "P2", "P3", "P4", "P5", "P6", "P7", "P8", "P9"];
    let mut s0 = SimSlot {
        guid: "ten ",
        name: "Ten",
        params: NAMES
            .iter()
            .map(|&name| SimParam {
                name,
                max: 127,
                unit: 0,
                enums: vec![],
            })
            .collect(),
        values: vec![0; 10],
        mapped: vec![],
        strings: vec![],
        extra: SlotExtra::default(),
    };
    for p in 0..10u8 {
        s0.extra
            .maps
            .insert(p as usize, midi_map_bytes(0, 10 + p, 0));
    }
    let sim = sim_with(vec![s0]);
    let (h, nt) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();

    // Repeated messages on the same CC never trigger a full read.
    let before = nt.log.lock().unwrap().len();
    for v in 1..=12u8 {
        nt.inject.send(vec![0xB0, 10, v]).unwrap();
    }
    sleep(Duration::from_millis(100)).await;
    assert!(
        !nt.cmds()[before..].contains(&0x4B),
        "single-CC knob turn is not a preset load"
    );

    // More than 8 distinct mapped parameters within 200 ms: a full read.
    sleep(Duration::from_millis(300)).await;
    sim.lock().unwrap().buses[0] = "NewBus".into();
    let before = nt.log.lock().unwrap().len();
    for cc in 10..15u8 {
        nt.inject.send(vec![0xB0, cc, 1]).unwrap();
    }
    sleep(Duration::from_millis(50)).await;
    for cc in 15..19u8 {
        nt.inject.send(vec![0xB0, cc, 1]).unwrap();
    }
    sleep(Duration::from_millis(150)).await;
    assert!(
        nt.cmds()[before..].contains(&0x4B),
        "burst > 8 distinct mapped CCs triggers a full read including mappings"
    );
    assert_eq!(h.current().unwrap().preset.bus_names[0], "NewBus");
}

#[tokio::test(start_paused = true)]
async fn a_front_panel_preset_load_makes_an_edit_with_a_stale_expect_fail() {
    let sim = sim_with(vec![clock_slot(), attn_slot()]);
    let (h, nt) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();

    // Immediately (even within the 1 s read window), load another preset on
    // the front panel: slot 0 is now Trim, not Clock.
    {
        let mut s = sim.lock().unwrap();
        s.name = "Other".into();
        s.slots = vec![attn_slot()];
    }
    let before = nt.log.lock().unwrap().len();
    let e = edit(
        &h,
        Some(Expect {
            guid: "clck".into(),
            specifications: None,
        }),
        set(0, 0, ValueSpec::Raw(1300)),
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, "stale_expectation", "{e:?}");
    assert_eq!(e.current.unwrap()["guid"], "attn");
    assert!(
        !nt.cmds()[before..].contains(&0x46),
        "stale expect must refuse before sending 0x46"
    );
    assert_eq!(h.current().unwrap().preset.name, "Other");

    // Same for expect_value when the front panel changed the parameter value.
    sim.lock().unwrap().slots[0].values[0] = 75;
    let before = nt.log.lock().unwrap().len();
    let e = edit(
        &h,
        None,
        Edit::SetParameter {
            slot: 0,
            parameter: by_number(0),
            value: ValueSpec::Raw(90),
            expect_value: Some(50),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, "stale_expectation", "{e:?}");
    assert_eq!(e.current.unwrap()["value"], 75);
    assert!(
        !nt.cmds()[before..].contains(&0x46),
        "stale expect_value must refuse before sending 0x46"
    );
}

#[tokio::test(start_paused = true)]
async fn remote_control_schedules_a_debounced_readback() {
    use crate::edit::Remote;
    let sim = sim_with(vec![clock_slot()]);
    let (h, _) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();

    sim.lock().unwrap().slots[0].values[0] = 1450;
    edit(
        &h,
        None,
        Edit::RemoteControl {
            action: Remote::Turn {
                encoder: 0,
                delta: 1,
            },
        },
    )
    .await
    .unwrap();
    sleep(Duration::from_millis(80)).await;
    let c = h.changes_since(0);
    assert!(
        c.events.iter().any(|e| matches!(
            &e.change,
            Change::ValueChanged { slot: 0, parameter: 0, new, .. } if new.raw == 1450
        )),
        "{c:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn out_of_bounds_tunnel_scope_escalates_to_structure_sync() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, _) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();
    assert_eq!(h.current().unwrap().preset.slots.len(), 1);

    // Front panel adds slot 1, then a tunnel client writes a value to slot 1.
    sim.lock().unwrap().slots.push(attn_slot());
    let mut w = p16(1, 0);
    w.extend(encode16(88));
    write(&mut sim.lock().unwrap(), 0x46, &w);
    h.tunnel_wrote(0x46, &w);
    sleep(Duration::from_millis(80)).await;
    let m = h.current().unwrap();
    assert_eq!(m.preset.slots.len(), 2, "must escalate and read new slot");
    assert_eq!(m.preset.slots[1].values[0].raw, 88);
}

#[tokio::test(start_paused = true)]
async fn preset_name_and_load_path_validation() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, _) = start(sim, TrackerConfig::default());
    h.ready().await.unwrap();
    for bad in ["", "   ", "a/b", "a\\b"] {
        assert_eq!(
            edit(&h, None, Edit::RenamePreset { name: bad.into() })
                .await
                .unwrap_err()
                .code,
            "invalid_argument",
            "{bad:?}"
        );
    }
    for bad in ["/", "../a.json", "presets/a.json", "/a/../b.json"] {
        assert_eq!(
            edit(
                &h,
                None,
                Edit::LoadPreset {
                    path: bad.into(),
                    append: false,
                }
            )
            .await
            .unwrap_err()
            .code,
            "invalid_argument",
            "{bad:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn structural_edit_prechecks_all_slots_before_settling() {
    let sim = sim_with(vec![clock_slot(), attn_slot()]);
    let (h, _) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();
    // Front panel replaces slot 0 while keeping slot count == 2.
    sim.lock().unwrap().slots[0] = attn_slot();
    // Adding a new slot must pre-check all slots so settle() sees the real slot 0.
    let r = edit(
        &h,
        None,
        Edit::AddAlgorithm {
            guid: "clck".into(),
            specifications: None,
            position: None,
        },
    )
    .await
    .expect("must confirm despite front-panel swap in another slot");
    assert_eq!(r["slot"], 2);
    assert_eq!(h.current().unwrap().preset.slots.len(), 3);
}

#[tokio::test(start_paused = true)]
async fn unloaded_plugin_resolves_specs_after_load_on_first_try() {
    // Hardware bug #3: unloaded plug-ins report 0 specifications in 0x31 until
    // 0x38 loads them; add_algorithm must re-resolve specs from the loaded
    // entry before sending 0x32 so the first call succeeds.
    let sim = sim_with(vec![]);
    sim.lock().unwrap().plugin_spec = Some((1, 4, 2));
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();
    assert!(
        h.current().unwrap().library[2].specifications.is_empty(),
        "unloaded plug-in initially reports no specifications"
    );

    // 1) Default specifications (None) resolve to [2] after load and succeed on first try.
    let r = edit(
        &h,
        None,
        Edit::AddAlgorithm {
            guid: "plug".into(),
            specifications: None,
            position: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(r["steps"], serde_json::json!(["load plug-in", "add"]));
    assert_eq!(r["specifications"], serde_json::json!([2]));
    assert_eq!(h.current().unwrap().preset.slots[0].specifications, vec![2]);

    // 2) Simulate NT auto-unloading plug-ins; passing explicit specifications
    // must still load first and validate against the loaded spec range.
    sim.lock().unwrap().plugin_loaded = false;
    let r = edit(
        &h,
        None,
        Edit::AddAlgorithm {
            guid: "plug".into(),
            specifications: Some(vec![3]),
            position: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(r["steps"], serde_json::json!(["load plug-in", "add"]));
    assert_eq!(r["specifications"], serde_json::json!([3]));
    assert_eq!(h.current().unwrap().preset.slots[1].specifications, vec![3]);
}

#[tokio::test(start_paused = true)]
async fn add_failure_reports_oom_only_when_memory_check_fails() {
    let sim = sim_with(vec![]);
    {
        let mut s = sim.lock().unwrap();
        s.ignore_writes = true;
        s.mem_oom_dram = Some(false);
    }
    let (h, _) = start(sim.clone(), quiet());
    h.ready().await.unwrap();

    // When 0x39 says the algorithm fits, do not falsely suggest out-of-memory.
    let e = edit(
        &h,
        None,
        Edit::AddAlgorithm {
            guid: "clck".into(),
            specifications: None,
            position: None,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, "not_confirmed");
    assert!(
        !e.message.to_lowercase().contains("memory"),
        "unexpected OOM hint: {}",
        e.message
    );

    // When 0x39 reports DRAM exhaustion, name the exhausted pool and attach memory details.
    sim.lock().unwrap().mem_oom_dram = Some(true);
    let e = edit(
        &h,
        None,
        Edit::AddAlgorithm {
            guid: "clck".into(),
            specifications: None,
            position: None,
        },
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, "not_confirmed");
    assert!(e.message.contains("out of memory (DRAM)"), "{}", e.message);
    assert_eq!(e.current.unwrap()["memory"]["fits"], false);
}

#[tokio::test(start_paused = true)]
async fn negative_cv_delta_round_trips_through_set_mapping() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, _) = start(sim, quiet());
    h.ready().await.unwrap();
    let r = edit(
        &h,
        None,
        Edit::SetMapping {
            slot: 0,
            parameter: by_number(0),
            kind: MappingKind::Cv,
            fields: MappingFields {
                input: Some(51),
                volts: Some(5),
                delta: Some(-40),
                ..MappingFields::default()
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(r["mapping"]["cv"]["input"], 51);
    assert_eq!(r["mapping"]["cv"]["delta"], -40);
    assert_eq!(
        h.current().unwrap().preset.slots[0].mappings[&0]
            .cv
            .unwrap()
            .delta,
        -40
    );
}

#[tokio::test(start_paused = true)]
async fn load_plugin_loads_reveals_specs_is_idempotent_and_refuses_builtins() {
    let sim = sim_with(vec![]);
    sim.lock().unwrap().plugin_spec = Some((1, 4, 2));
    let (h, nt) = start(sim.clone(), quiet());
    h.ready().await.unwrap();

    // First call loads the plug-in via 0x38 and returns its newly revealed specifications.
    let r = edit(
        &h,
        None,
        Edit::LoadPlugin {
            guid: "plug".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(r["guid"], "plug");
    assert_eq!(r["loaded"], true);
    assert_eq!(r["already_loaded"], false);
    assert_eq!(r["specifications"][0]["default"], 2);
    assert!(h.current().unwrap().library[2].is_loaded);
    assert_eq!(h.current().unwrap().library[2].specifications.len(), 1);
    let loads_before = nt.cmds().iter().filter(|&&c| c == 0x38).count();
    assert_eq!(loads_before, 1);

    // Second call is idempotent and does not re-send 0x38.
    let r = edit(
        &h,
        None,
        Edit::LoadPlugin {
            guid: "plug".into(),
        },
    )
    .await
    .unwrap();
    assert_eq!(r["loaded"], true);
    assert_eq!(r["already_loaded"], true);
    assert_eq!(nt.cmds().iter().filter(|&&c| c == 0x38).count(), 1);

    // Built-in algorithms are refused with guidance to use add_algorithm.
    let e = edit(
        &h,
        None,
        Edit::LoadPlugin {
            guid: "clck".into(),
        },
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, "invalid_argument");
    assert!(e.message.contains("add_algorithm"), "{}", e.message);
}
