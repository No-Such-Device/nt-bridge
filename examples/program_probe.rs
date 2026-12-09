//! WRITES TO THE NT. Measures how long a Lua Script or Three Pot slot takes
//! to load a new program: sets the slot's Program parameter, then polls the
//! slot's header (its name becomes the program's) and pages until both
//! change, printing when each did. Run it with `serve` stopped, on a
//! scratch preset whose slot is not bypassed (a bypassed Lua Script slot
//! loads nothing).
//!
//! cargo run --release --example program_probe -- <slot> <program value> [parameter]
//! (by default the parameter named Program)

use nt_bridge::discovery;
use nt_bridge::edit::wire;
use nt_bridge::platform;
use nt_bridge::protocol;
use nt_bridge::reader::Reader;
use nt_bridge::session::{Priority, Request, SessionConfig};
use std::time::{Duration, Instant};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let slot: u8 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let value: i32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(0);
    let parameter: Option<u16> = args.get(3).and_then(|s| s.parse().ok());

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
    let reader = Reader::new(&session, Priority::Client);

    let pages = || async {
        let r = session
            .request(Request::new(0x52, &[slot]), Priority::Client)
            .await?;
        let p = r.payload().map(|p| p.to_vec()).unwrap_or_default();
        anyhow::Ok(
            protocol::pages(&p)
                .unwrap_or_default()
                .iter()
                .map(|p| p.name.clone())
                .collect::<Vec<_>>(),
        )
    };
    let before = reader.slot_header(slot).await?;
    let pages_before = pages().await?;
    let parameter = match parameter {
        Some(p) => p,
        // Found by name: a program adds its own parameters after it.
        None => {
            let shape = reader.shape(slot, &before, &mut Default::default()).await?;
            shape
                .parameters
                .iter()
                .find(|p| p.info.name == nt_bridge::reader::PROGRAM_PARAMETER)
                .map(|p| p.info.number)
                .ok_or_else(|| anyhow::anyhow!("no Program parameter"))?
        }
    };
    println!(
        "slot {slot} {:?} named {:?}, pages {pages_before:?}; setting parameter {parameter} to {value}",
        before.guid, before.name
    );

    let (cmd, payload) =
        wire::set_value(slot, parameter, value).map_err(|e| anyhow::anyhow!(e.message))?;
    let t0 = Instant::now();
    session
        .request(Request::new(cmd, &payload), Priority::Client)
        .await?;
    let (mut named, mut paged) = (None, None);
    while t0.elapsed() < Duration::from_secs(5) && (named.is_none() || paged.is_none()) {
        let h = reader.slot_header(slot).await?;
        if named.is_none() && h.name != before.name {
            named = Some(t0.elapsed());
            println!("{:>6} ms  named {:?}", t0.elapsed().as_millis(), h.name);
        }
        let p = pages().await?;
        if paged.is_none() && p != pages_before {
            paged = Some(t0.elapsed());
            println!("{:>6} ms  pages {p:?}", t0.elapsed().as_millis());
        }
    }
    if named.is_none() && paged.is_none() {
        println!("no change within 5 s");
    }
    Ok(())
}
