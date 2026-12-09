//! Read-only: build the NT model from the first NT on USB, print a summary,
//! then print change events for a while. Turn a knob on the NT to see one.
//!
//! cargo run --release --example model_watch -- [seconds] [--json model.json]

use nt_bridge::discovery;
use nt_bridge::model::NtInfo;
use nt_bridge::platform;
use nt_bridge::session::SessionConfig;
use nt_bridge::tracker::{self, TrackerConfig};
use std::time::{Duration, Instant};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let args: Vec<String> = std::env::args().collect();
    let secs: u64 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(10);
    let json = args
        .iter()
        .position(|a| a == "--json")
        .and_then(|i| args.get(i + 1))
        .cloned();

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

    let t = Instant::now();
    let h = tracker::spawn(session.clone(), info, TrackerConfig::default());
    let m = h
        .ready()
        .await
        .ok_or_else(|| anyhow::anyhow!("tracker stopped"))?;
    let params: usize = m
        .preset
        .slots
        .iter()
        .map(|s| s.shape.parameters.len())
        .sum();
    let mappings: usize = m.preset.slots.iter().map(|s| s.mappings.len()).sum();
    println!(
        "model of {} in {:.2} s: preset \"{}\", {} slots, {} parameters, {} active mappings, {} perf items, {} buses, {} algorithms, io {:?}",
        m.info.name,
        t.elapsed().as_secs_f64(),
        m.preset.name,
        m.preset.slots.len(),
        params,
        mappings,
        m.preset.perf_items.len(),
        m.preset.bus_names.len(),
        m.library.len(),
        m.info.io
    );
    for (i, s) in m.preset.slots.iter().enumerate() {
        println!(
            "  {i:>2} {} {:<22} specs={:?} params={} strings={} mappings={}",
            s.guid,
            format!("\"{}\"", s.name),
            s.specifications,
            s.shape.parameters.len(),
            s.value_strings.len(),
            s.mappings.len()
        );
    }
    if let Some(path) = json {
        std::fs::write(&path, serde_json::to_vec_pretty(&*m)?)?;
        println!("model written to {path}");
    }

    let t = Instant::now();
    let rev = h.refresh().await?;
    println!(
        "full re-read (structure check) in {:.0} ms, revision {rev}",
        t.elapsed().as_secs_f64() * 1e3
    );

    println!("watching for {secs} s…");
    let mut seen = h.changes_since(0).revision;
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let c = h.changes_since(seen);
        for e in &c.events {
            println!("  r{} {}", e.revision, serde_json::to_string(e)?);
        }
        seen = c.revision;
    }
    Ok(())
}
