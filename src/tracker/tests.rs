//! Tracker tests against a simulated NT served through the real session.

use super::*;
use crate::codec::{self, encode16};
use crate::model::Change;
use crate::session::SessionConfig;
use crate::session::tests::{FakeNt, fake};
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
}

/// Enum strings that are the bus names.
const BUSES: &str = "$buses";

struct Sim {
    name: String,
    slots: Vec<SimSlot>,
    buses: Vec<String>,
    silent: AtomicBool,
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
    }
}

type SharedSim = Arc<Mutex<Sim>>;

fn sim_with(slots: Vec<SimSlot>) -> SharedSim {
    Arc::new(Mutex::new(Sim {
        name: "Huron".into(),
        slots,
        buses: vec!["Input 1".into(), "Output 1".into()],
        silent: AtomicBool::new(false),
    }))
}

fn reply(sim: &Sim, cmd: u8, p: &[u8]) -> Option<Vec<u8>> {
    let slot = |i: usize| sim.slots.get(i);
    let param = |p: &[u8]| codec::decode_u21(&p[1..]).unwrap_or(0) as usize;
    let mut out = Vec::new();
    match cmd {
        0x22 => out.extend(b"v1.21.0\0x\0"),
        0x60 => out.extend([sim.slots.len() as u8, 12, 8, 44]),
        0x41 => {
            out.extend(sim.name.as_bytes());
            out.push(0);
        }
        0x48 => out.extend(b"\x02\0Hz\0"),
        0x30 => out.extend([0, 0, 1]),
        0x31 => {
            out.extend(&p[..3]);
            out.extend(b"clck\x00Clock\0");
            out.extend([0, 1]);
        }
        0x59 => {
            out.extend([1, 1, sim.buses.len() as u8]);
            for b in &sim.buses {
                out.extend(b.as_bytes());
                out.push(0);
            }
        }
        0x57 => out.extend([1, p[0], 0]),
        0x40 => {
            let s = slot(p[0] as usize)?;
            out.push(p[0]);
            out.extend(s.guid.as_bytes());
            out.extend(s.name.as_bytes());
            out.push(0);
            out.extend([1, 0, 0, 0, 0, 0, 0]);
        }
        0x42 => {
            out.push(p[0]);
            out.extend(encode16(slot(p[0] as usize)?.params.len() as i32));
        }
        0x43 => {
            let sp = slot(p[0] as usize)?.params.get(param(p))?;
            out.extend(&p[..4]);
            out.extend(encode16(0));
            out.extend(encode16(sp.max));
            out.extend(encode16(0));
            out.push(sp.unit);
            out.extend(sp.name.as_bytes());
            out.extend([0, 0]);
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
            let input = slot(p[0] as usize)?
                .mapped
                .get(param(p))
                .copied()
                .unwrap_or(0);
            out.extend(&p[..4]);
            out.push(8);
            let mut d = [0u8; 25];
            d[1] = input;
            out.extend(d);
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

fn start(sim: SharedSim, cfg: TrackerConfig) -> (ModelHandle, FakeNt) {
    let s2 = sim.clone();
    let (session, nt) = fake(0, SessionConfig::default(), move |id, cmd, p, _| {
        let sim = s2.lock().unwrap();
        if sim.silent.load(Ordering::SeqCst) {
            return vec![];
        }
        let reply_cmd = if cmd == 0x22 { 0x32 } else { cmd };
        reply(&sim, cmd, p)
            .map(|r| vec![(Duration::ZERO, codec::build(id, reply_cmd, &r))])
            .unwrap_or_default()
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
async fn outside_value_change_is_found_by_the_sweep() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, _) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();
    sim.lock().unwrap().slots[0].values[0] = 1300;
    let c = wait_for_change(&h, 0, Duration::from_secs(3)).await;
    assert_eq!(c.revision, 1);
    assert_eq!(c.events[0].source, Source::Outside);
    assert!(
        matches!(&c.events[0].change, Change::ValueChanged { slot: 0, parameter: 0, old, new } if old.raw == 1200 && new.raw == 1300)
    );
    assert_eq!(h.current().unwrap().preset.slots[0].values[0].raw, 1300);
    assert_eq!(h.current().unwrap().revision, 1);
}

#[tokio::test(start_paused = true)]
async fn a_cc_from_the_nt_triggers_an_immediate_sweep() {
    let sim = sim_with(vec![clock_slot()]);
    let cfg = TrackerConfig {
        sweep_interval: Duration::from_secs(60),
        structure_interval: Duration::from_secs(600),
        ..TrackerConfig::default()
    };
    let (h, nt) = start(sim.clone(), cfg);
    h.ready().await.unwrap();
    sim.lock().unwrap().slots[0].values[0] = 900;
    nt.inject.send(vec![0xBF, 0x76, 33]).unwrap();
    let c = wait_for_change(&h, 0, Duration::from_millis(500)).await;
    assert_eq!(c.events.len(), 1, "found well before the 60 s sweep");
}

#[tokio::test(start_paused = true)]
async fn added_slot_is_one_structural_change_and_its_shape_is_read() {
    let sim = sim_with(vec![clock_slot()]);
    let (h, _) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();
    sim.lock().unwrap().slots.push(attn_slot());
    let c = wait_for_change(&h, 0, Duration::from_secs(3)).await;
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
    let c = wait_for_change(&h, 0, Duration::from_secs(3)).await;
    assert!(matches!(
        &c.events[0].change,
        Change::SlotChanged { slot: 0, .. }
    ));
    let m = h.current().unwrap();
    assert_eq!(m.preset.slots[0].shape.parameters.len(), 2);
    assert_eq!(m.preset.slots[0].values[1].raw, 3);
}

#[tokio::test(start_paused = true)]
async fn bus_rename_is_found_by_the_structure_check() {
    let sim = sim_with(vec![attn_slot()]);
    let (h, _) = start(sim.clone(), TrackerConfig::default());
    h.ready().await.unwrap();
    sim.lock().unwrap().buses[0] = "Kick".into();
    let c = wait_for_change(&h, 0, Duration::from_secs(12)).await;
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
    sim.lock().unwrap().silent.store(true, Ordering::SeqCst);
    let c = wait_for_change(&h, 0, Duration::from_secs(10)).await;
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
    let cfg = TrackerConfig {
        sweep_interval: Duration::from_secs(60),
        structure_interval: Duration::from_secs(600),
        ..TrackerConfig::default()
    };
    let (h, _) = start(sim.clone(), cfg);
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
    let c = wait_for_change(&h, 0, Duration::from_secs(3)).await;
    assert!(matches!(&c.events[0].change, Change::SlotsChanged { .. }));
    let m = h.current().unwrap();
    assert_eq!(m.preset.slots.len(), 1);
    assert!(
        m.preset.slots[0].mappings.is_empty(),
        "read again within one sweep, not 10 s later"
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
    {
        let mut s = sim.lock().unwrap();
        s.slots[0].strings = vec![(0, "c.lua")];
        s.slots[0].params[1].name = "Cutoff";
    }
    let c = wait_for_change(&h, 0, Duration::from_secs(3)).await;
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
    sim.lock().unwrap().buses[0] = "Kick".into();
    wait_for_change(&h, 0, Duration::from_secs(12)).await;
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
