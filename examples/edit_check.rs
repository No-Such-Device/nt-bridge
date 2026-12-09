//! WRITES TO THE NT. Runs every confirmed edit once on a scratch preset
//! (it starts with a new preset; unsaved changes on the NT are lost), one
//! edit at a time, and stops if the NT stops answering. Never saves. Prints
//! the performance page items after each slot add, move and remove.
//!
//! cargo run --release --example edit_check -- [preset path to load at the end]

use nt_bridge::discovery;
use nt_bridge::edit::setting::{SettingInput, SettingRef};
use nt_bridge::edit::{
    DisplayMode, Edit, EditRequest, MappingFields, MappingKind, MidiType, StylePatch, ValueSpec,
};
use nt_bridge::model::NtInfo;
use nt_bridge::platform;
use nt_bridge::session::{Health, SessionConfig};
use nt_bridge::tracker::{self, ModelHandle, TrackerConfig};
use nt_bridge::view::ParamRef;
use std::time::Instant;

fn param(name: &str) -> ParamRef {
    ParamRef {
        name: Some(name.into()),
        ..ParamRef::default()
    }
}

struct Run {
    h: ModelHandle,
    session: nt_bridge::session::Session,
    n: u32,
    failures: u32,
}

impl Run {
    async fn step(&mut self, what: &str, edit: Edit) -> Option<serde_json::Value> {
        self.n += 1;
        let t = Instant::now();
        let r = self
            .h
            .edit(EditRequest {
                request: format!("check-{}", self.n),
                expect: None,
                edit,
            })
            .await;
        let ms = t.elapsed().as_secs_f64() * 1e3;
        let out = match r {
            Ok(v) => {
                let mut v = v;
                if let Some(o) = v.as_object_mut() {
                    o.remove("slots");
                    o.remove("changes");
                }
                println!("ok   {what:<34} {ms:>7.1} ms  {v}");
                Some(v)
            }
            Err(e) => {
                self.failures += 1;
                println!("FAIL {what:<34} {ms:>7.1} ms  {}", e.to_json());
                None
            }
        };
        if self.session.health() != Health::Responsive {
            println!("NT is {:?}; stopping", self.session.health());
            std::process::exit(2);
        }
        out
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .init();
    let load_at_end = std::env::args().nth(1);
    let nt = platform::list()
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("no NT found"))?;
    let (session, _guard) = platform::open(&nt, 0, SessionConfig::default())?;
    let found = discovery::discover(&session, None, false).await;
    let f = found
        .first()
        .ok_or_else(|| anyhow::anyhow!("NT did not answer"))?;
    session.set_sysex_id(f.sysex_id).await?;
    let info = NtInfo {
        name: nt.default_name(),
        identity: nt.identity(),
        sysex_id: f.sysex_id,
        firmware: f.version.clone(),
        io: None,
    };
    let h = tracker::spawn(session.clone(), info, TrackerConfig::default());
    let m = h
        .ready()
        .await
        .ok_or_else(|| anyhow::anyhow!("tracker stopped"))?;
    println!(
        "connected: preset \"{}\", {} slots",
        m.preset.name,
        m.preset.slots.len()
    );
    let mut run = Run {
        h: h.clone(),
        session: session.clone(),
        n: 0,
        failures: 0,
    };

    run.step("new_preset", Edit::NewPreset).await;
    run.step(
        "add LFO",
        Edit::AddAlgorithm {
            guid: "lfo ".into(),
            specifications: None,
            position: None,
        },
    )
    .await;
    run.step(
        "add Attenuverter (2 ch)",
        Edit::AddAlgorithm {
            guid: "attn".into(),
            specifications: Some(vec![2]),
            position: None,
        },
    )
    .await;
    let m = h.current().unwrap();
    for (i, s) in m.preset.slots.iter().enumerate() {
        let names: Vec<_> = s
            .shape
            .parameters
            .iter()
            .take(8)
            .map(|p| p.info.name.as_str())
            .collect();
        println!(
            "     slot {i} {} {:?}: {names:?}…",
            s.guid, s.specifications
        );
    }

    // Values on the LFO.
    let lfo = &m.preset.slots[0];
    let numeric = lfo
        .shape
        .parameters
        .iter()
        .find(|p| p.info.unit != 1 && p.info.power_of_ten > 0)
        .or_else(|| {
            lfo.shape
                .parameters
                .iter()
                .find(|p| p.info.unit != 1 && p.info.max > 10)
        })
        .cloned();
    let enumerated = lfo
        .shape
        .parameters
        .iter()
        .find(|p| p.info.unit == 1 && p.enums.len() >= 2 && p.info.name != "Bypass")
        .cloned();
    if let Some(p) = &numeric {
        let mid = (p.info.min + p.info.max) / 2;
        run.step(
            &format!("set {} raw {mid}", p.info.name),
            Edit::SetParameter {
                slot: 0,
                parameter: param(&p.info.name),
                value: ValueSpec::Raw(mid),
                expect_value: None,
            },
        )
        .await;
        let scaled = mid as f64 / 10f64.powi(p.info.power_of_ten as i32) + 1.0;
        run.step(
            &format!("set {} scaled {scaled}", p.info.name),
            Edit::SetParameter {
                slot: 0,
                parameter: param(&p.info.name),
                value: ValueSpec::Scaled(scaled),
                expect_value: None,
            },
        )
        .await;
        run.step(
            &format!("set {} past max (clamp)", p.info.name),
            Edit::SetParameter {
                slot: 0,
                parameter: param(&p.info.name),
                value: ValueSpec::Raw(p.info.max + 5),
                expect_value: None,
            },
        )
        .await;
    }
    if let Some(p) = &enumerated {
        let last = p.enums.last().unwrap().trim().to_string();
        run.step(
            &format!("set {} to \"{last}\"", p.info.name),
            Edit::SetParameter {
                slot: 0,
                parameter: param(&p.info.name),
                value: ValueSpec::Text(last),
                expect_value: None,
            },
        )
        .await;
    }

    // Mappings, paced: each is a write and its read-back.
    if let Some(p) = &numeric {
        run.step(
            "MIDI mapping",
            Edit::SetMapping {
                slot: 0,
                parameter: param(&p.info.name),
                kind: MappingKind::Midi,
                fields: MappingFields {
                    cc: Some(74),
                    channel: Some(15),
                    enabled: Some(true),
                    midi_type: Some(MidiType::Cc),
                    min: Some(p.info.min),
                    max: Some(p.info.max),
                    ..MappingFields::default()
                },
            },
        )
        .await;
        run.step(
            "CV mapping",
            Edit::SetMapping {
                slot: 0,
                parameter: param(&p.info.name),
                kind: MappingKind::Cv,
                fields: MappingFields {
                    input: Some(5),
                    unipolar: Some(true),
                    volts: Some(5),
                    delta: Some(10),
                    ..MappingFields::default()
                },
            },
        )
        .await;
        run.step(
            "I2C mapping",
            Edit::SetMapping {
                slot: 0,
                parameter: param(&p.info.name),
                kind: MappingKind::I2c,
                fields: MappingFields {
                    cc: Some(130),
                    enabled: Some(true),
                    min: Some(p.info.min),
                    max: Some(p.info.max),
                    ..MappingFields::default()
                },
            },
        )
        .await;
        run.step(
            "perf page item 0",
            Edit::SetMapping {
                slot: 0,
                parameter: param(&p.info.name),
                kind: MappingKind::PerfPage,
                fields: MappingFields {
                    item: Some(0),
                    upper_label: Some("Bridge".into()),
                    lower_label: Some("test".into()),
                    ..MappingFields::default()
                },
            },
        )
        .await;
        run.step(
            "perf label of 14 characters",
            Edit::SetMapping {
                slot: 0,
                parameter: param(&p.info.name),
                kind: MappingKind::PerfPage,
                fields: MappingFields {
                    item: Some(1),
                    upper_label: Some("ABCDEFGHIJKLMN".into()),
                    ..MappingFields::default()
                },
            },
        )
        .await;
        run.step(
            "MIDI mapping off",
            Edit::SetMapping {
                slot: 0,
                parameter: param(&p.info.name),
                kind: MappingKind::Midi,
                fields: MappingFields {
                    enabled: Some(false),
                    ..MappingFields::default()
                },
            },
        )
        .await;
    }

    run.step(
        "rename slot 0",
        Edit::RenameSlot {
            slot: 0,
            name: "Bridge LFO".into(),
        },
    )
    .await;
    run.step(
        "reset slot 0's name",
        Edit::RenameSlot {
            slot: 0,
            name: String::new(),
        },
    )
    .await;
    run.step(
        "rename slot 0 again",
        Edit::RenameSlot {
            slot: 0,
            name: "Bridge LFO".into(),
        },
    )
    .await;
    run.step(
        "visual style slot 0",
        Edit::SetVisualStyle {
            slot: 0,
            style: StylePatch {
                left_indent: Some(1),
                line_above: Some(true),
                ..StylePatch::default()
            },
        },
    )
    .await;
    run.step(
        "rename preset",
        Edit::RenamePreset {
            name: "nt-bridge check".into(),
        },
    )
    .await;
    run.step(
        "rename bus 13",
        Edit::RenameBus {
            bus: 13,
            name: "Bridge out".into(),
        },
    )
    .await;
    run.step(
        "reset bus 13",
        Edit::RenameBus {
            bus: 13,
            name: String::new(),
        },
    )
    .await;

    // A setting, and back; never saved.
    for (what, text) in [
        ("set Show Stopwatch on", "Yes"),
        ("set Show Stopwatch off", "No"),
    ] {
        run.step(
            what,
            Edit::SetSetting {
                setting: SettingRef {
                    id: None,
                    name: Some("Performance page > Show Stopwatch".into()),
                },
                value: SettingInput::Text(text.into()),
                save: false,
            },
        )
        .await;
    }

    run.step(
        "add Clock at 0",
        Edit::AddAlgorithm {
            guid: "clck".into(),
            specifications: None,
            position: Some(0),
        },
    )
    .await;
    perf(&h, "after add at 0 (the LFO moved to 1)");
    run.step("move slot 0 to 2", Edit::MoveAlgorithm { slot: 0, to: 2 })
        .await;
    perf(&h, "after move 0 to 2 (the LFO moved to 0)");
    let attn = h
        .current()
        .unwrap()
        .preset
        .slots
        .iter()
        .position(|s| s.guid == "attn");
    if let Some(a) = attn {
        run.step(
            "respecify Attenuverter to 3 ch",
            Edit::RespecifyAlgorithm {
                slot: a,
                specifications: vec![3],
            },
        )
        .await;
    }
    run.step("remove slot 2", Edit::RemoveAlgorithm { slot: 2 })
        .await;
    perf(&h, "after remove 2");
    // The slot the items point at goes: what becomes of them?
    let lfo = h
        .current()
        .unwrap()
        .preset
        .slots
        .iter()
        .position(|s| s.guid == "lfo ");
    if let Some(l) = lfo {
        run.step("remove the LFO", Edit::RemoveAlgorithm { slot: l })
            .await;
        perf(&h, "after removing the LFO");
    }
    run.step(
        "display overview",
        Edit::SetDisplayMode {
            mode: DisplayMode::Overview,
        },
    )
    .await;
    run.step(
        "display parameters",
        Edit::SetDisplayMode {
            mode: DisplayMode::Parameters,
        },
    )
    .await;

    // Leave the NT alone for a few sweeps: nothing should change.
    let rev = h.changes_since(0).revision;
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    let quiet = h.changes_since(rev);
    println!(
        "quiet 3 s: {} events, NT {:?}",
        quiet.events.len(),
        session.health()
    );
    for e in &quiet.events {
        println!("     {}", serde_json::to_string(e)?);
    }

    if let Some(path) = load_at_end {
        run.step(
            &format!("load {path}"),
            Edit::LoadPreset {
                path,
                append: false,
            },
        )
        .await;
    }
    let m = h.current().unwrap();
    println!(
        "done: {} steps, {} failed; preset \"{}\" with {} slots, revision {}",
        run.n,
        run.failures,
        m.preset.name,
        m.preset.slots.len(),
        m.revision
    );
    Ok(())
}

/// The performance page items and the slots, as the model has them.
fn perf(h: &ModelHandle, when: &str) {
    let m = h.current().unwrap();
    let slots: Vec<&str> = m.preset.slots.iter().map(|s| s.guid.as_str()).collect();
    let items: Vec<String> = m
        .preset
        .perf_items
        .iter()
        .map(|p| format!("item {} -> slot {} param {}", p.index, p.slot, p.parameter))
        .collect();
    println!("     perf {when}: slots {slots:?}, {items:?}");
}
