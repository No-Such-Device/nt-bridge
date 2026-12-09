//! Hardware check of the reply table (spec §15, risk 3), read-only.
//!
//! Sends each read command once, paced, to the first NT on USB (or the one
//! named by `--port <text>`), records every SysEx that arrives within a
//! window, and compares it with `codec::reply_class`. Never sends a write.
//!
//! cargo run --example reply_check [-- --port "disting NT"]

use midir::{Ignore, MidiInput, MidiOutput};
use nt_bridge::codec::{self, Framer, MidiMessage, ReplyClass};
use nt_bridge::platform;
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn hex(b: &[u8]) -> String {
    b.iter()
        .map(|x| format!("{x:02X}"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let port = args
        .iter()
        .position(|a| a == "--port")
        .and_then(|i| args.get(i + 1));
    let nt = platform::list()
        .into_iter()
        .find(|n| port.is_none_or(|p| n.port_name.contains(p.as_str())))
        .ok_or_else(|| anyhow::anyhow!("no NT found"))?;
    let mut mi = MidiInput::new("nt-bridge-check")?;
    mi.ignore(Ignore::None);
    let ip = mi
        .find_port_by_id(&nt.input_id)
        .ok_or_else(|| anyhow::anyhow!("input gone"))?;
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let _in = mi
        .connect(
            &ip,
            "check-in",
            move |_, b, _| drop(tx.send(b.to_vec())),
            (),
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let mo = MidiOutput::new("nt-bridge-check")?;
    let op = mo
        .find_port_by_id(&nt.output_id)
        .ok_or_else(|| anyhow::anyhow!("output gone"))?;
    let mut out = mo
        .connect(&op, "check-out")
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    let p16 = |slot: u8, p: i32| {
        let mut v = vec![slot];
        v.extend(codec::encode16(p));
        v
    };
    let mut memq = b"clck".to_vec();
    for _ in 0..3 {
        memq.extend(codec::encode16(0));
    }
    // Read-only requests. Slot 0 and parameter 0 exist in any non-empty preset.
    let reads: Vec<(&str, u8, Vec<u8>)> = vec![
        ("version", 0x22, vec![]),
        ("number of algorithms", 0x30, vec![]),
        ("algorithm info 0", 0x31, codec::encode16(0).to_vec()),
        ("algorithm info 1", 0x31, codec::encode16(1).to_vec()),
        ("query memory clck", 0x39, memq),
        ("algorithm in slot 0", 0x40, vec![0]),
        ("preset name", 0x41, vec![]),
        ("number of parameters", 0x42, vec![0]),
        ("parameter info", 0x43, p16(0, 0)),
        ("all values", 0x44, vec![0]),
        ("parameter value", 0x45, p16(0, 0)),
        ("unit strings", 0x48, vec![]),
        ("enum strings", 0x49, p16(0, 0)),
        ("mapping", 0x4B, p16(0, 0)),
        ("value string", 0x50, p16(0, 0)),
        ("parameter pages", 0x52, vec![0]),
        ("output mode usage", 0x55, p16(0, 0)),
        ("paths", 0x56, vec![]),
        ("perf page item 0", 0x57, vec![0]),
        ("bus directory", 0x59, vec![0]),
        ("bus names", 0x59, vec![1]),
        ("slot count", 0x60, vec![]),
        ("routing", 0x61, vec![0]),
        ("cpu", 0x62, vec![]),
        ("settings groups", 0x63, vec![]),
        ("setting info 0", 0x64, codec::encode16(0).to_vec()),
        ("setting value 0", 0x65, codec::encode16(0).to_vec()),
        ("sd listing /", 0x7A, vec![0x01, b'/', 0x00]),
        ("screenshot", 0x01, vec![]),
        ("algorithm list (bare 52)", 0x52, vec![]),
    ];

    let mut framer = Framer::default();
    let mut bad = 0;
    for (label, cmd, payload) in reads {
        while rx.try_recv().is_ok() {}
        let msg = codec::build(0, cmd, &payload);
        let t0 = Instant::now();
        out.send(&msg)?;
        let window = if cmd == 0x52 && payload.is_empty() {
            3000
        } else {
            400
        };
        let deadline = t0 + Duration::from_millis(window);
        let mut got: Vec<(Duration, Vec<u8>)> = Vec::new();
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            let Ok(bytes) = rx.recv_timeout(left) else {
                break;
            };
            let (mut msgs, mut d) = (vec![], vec![]);
            framer.push(&bytes, &mut msgs, &mut d);
            for m in msgs {
                if let MidiMessage::Sysex(s) = m {
                    got.push((t0.elapsed(), s));
                }
            }
        }
        let class = codec::reply_class(cmd, &payload);
        let first = got.first().and_then(|(_, m)| codec::parse(m));
        let ok = match &class {
            ReplyClass::Single(e) => got.len() == 1 && first.is_some_and(|p| e.matches(&p)),
            ReplyClass::Maybe { expect, .. } => {
                got.is_empty() || (got.len() == 1 && first.is_some_and(|p| expect.matches(&p)))
            }
            ReplyClass::None => got.is_empty(),
            _ => true,
        };
        if !ok {
            bad += 1;
        }
        print!(
            "{:<4} {:<26} {:02X} {:<22} class={:<14} replies={}",
            if ok { "ok" } else { "DIFF" },
            label,
            cmd,
            hex(&payload),
            format!("{class:?}")
                .split(['(', ' '])
                .next()
                .unwrap_or(""),
            got.len()
        );
        if let Some((t, m)) = got.first() {
            let p = codec::parse(m);
            let head = &m[..m.len().min(16)];
            print!(
                " first@{:.1}ms cmd={:02X?} len={} [{}]",
                t.as_secs_f64() * 1e3,
                p.map(|p| p.cmd),
                m.len(),
                hex(head)
            );
        }
        println!();
        std::thread::sleep(Duration::from_millis(20));
    }
    // Which parameters answer the maybe-reply commands (0x50, 0x55)?
    for cmd in [0x50u8, 0x55] {
        let mut answered = Vec::new();
        for slot in 0..3u8 {
            for p in 0..40 {
                while rx.try_recv().is_ok() {}
                out.send(&codec::build(0, cmd, &p16(slot, p)))?;
                let deadline = Instant::now() + Duration::from_millis(60);
                while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                    let Ok(bytes) = rx.recv_timeout(left) else {
                        break;
                    };
                    let (mut msgs, mut d) = (vec![], vec![]);
                    framer.push(&bytes, &mut msgs, &mut d);
                    for m in msgs {
                        if let MidiMessage::Sysex(m) = m
                            && let Some(r) = codec::parse(&m)
                            && r.cmd == cmd
                        {
                            let ok = codec::reply_class(cmd, &p16(slot, p));
                            let ReplyClass::Maybe { expect, .. } = ok else {
                                continue;
                            };
                            answered.push(format!(
                                "s{slot}p{p}{}[{}]",
                                if expect.matches(&r) { "" } else { "!MISMATCH" },
                                hex(&r.payload[4..r.payload.len().min(14)])
                            ));
                        }
                    }
                }
            }
        }
        println!(
            "{cmd:02X} answered for: {}",
            if answered.is_empty() {
                "none".into()
            } else {
                answered.join(" ")
            }
        );
    }
    println!("\n{bad} difference(s) from the reply table");
    Ok(())
}
