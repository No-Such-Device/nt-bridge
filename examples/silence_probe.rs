//! WRITES TO THE NT. Repeats what preceded the probe's silence (spec §15):
//! re-specify a slot (specification 0: 1 → 2 → 1), then, with no pacing,
//! write each of two parameters' CV, MIDI and I2C mappings (`0x4D`,
//! `0x4E`, `0x4F`) with the values they already hold, then read a mapping
//! and ping. Repeats `rounds` times, stopping at the first unanswered read.
//! Run it with `serve` stopped, on a scratch preset whose slot 0 is a Clock.
//!
//! cargo run --release --example silence_probe -- [rounds] [slot] [p1] [p2]

use nt_bridge::discovery;
use nt_bridge::edit::{MappingKind, wire};
use nt_bridge::platform;
use nt_bridge::protocol;
use nt_bridge::reader::Reader;
use nt_bridge::session::{Priority, Request, SessionConfig};
use std::time::{Duration, Instant};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let arg = |i: usize, d: u16| args.get(i).and_then(|s| s.parse().ok()).unwrap_or(d);
    let (rounds, slot, p1, p2) = (arg(1, 1), arg(2, 0) as u8, arg(3, 2), arg(4, 23));

    let nt = platform::list()
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("no NT found"))?;
    // No gap between writes: as the probe sent them.
    let cfg = SessionConfig {
        write_gap: Duration::ZERO,
        ..SessionConfig::default()
    };
    let (session, _guard) = platform::open(&nt, 0, cfg)?;
    let found = discovery::discover(&session, None, false).await;
    let f = found
        .first()
        .ok_or_else(|| anyhow::anyhow!("NT did not answer"))?;
    session.set_sysex_id(f.sysex_id).await?;
    let reader = Reader::new(&session, Priority::Client);
    let send = |(cmd, p): wire::Msg| {
        let session = session.clone();
        async move {
            session
                .request(Request::new(cmd, &p), Priority::Client)
                .await
                .map(|_| ())
        }
    };

    for round in 1..=rounds {
        let t = Instant::now();
        for spec in [2, 1] {
            send(wire::respecify(slot, &[spec]).map_err(|e| anyhow::anyhow!(e.message))?).await?;
            let h = reader.slot_header(slot).await?;
            let r = session
                .request(Request::new(0x42, &[slot]), Priority::Client)
                .await?;
            let count = r.payload().and_then(protocol::parameter_count);
            println!(
                "round {round}: specifications {:?}: {count:?} parameters ({} ms)",
                h.specifications,
                t.elapsed().as_millis()
            );
        }
        let maps = [
            (p1, reader.mapping(slot, p1).await?),
            (p2, reader.mapping(slot, p2).await?),
        ];
        let t = Instant::now();
        for (p, m) in &maps {
            for kind in [MappingKind::Cv, MappingKind::Midi, MappingKind::I2c] {
                send(wire::mapping(slot, *p, kind, m.version, &m.raw)).await?;
            }
        }
        println!(
            "round {round}: six mapping writes sent in {} µs",
            t.elapsed().as_micros()
        );
        match reader.mapping(slot, p2).await {
            Ok(m) if m.raw == maps[1].1.raw => {
                println!("round {round}: mapping read back unchanged")
            }
            Ok(_) => println!("round {round}: mapping read back CHANGED"),
            Err(e) => {
                println!("round {round}: NO ANSWER to the mapping read: {e}");
                let ping =
                    discovery::probe(&session, f.sysex_id, Some(Duration::from_secs(1))).await;
                println!(
                    "ping: {}",
                    if ping.is_some() {
                        "answered"
                    } else {
                        "no answer"
                    }
                );
                return Ok(());
            }
        }
    }
    println!("the NT answered throughout");
    Ok(())
}
