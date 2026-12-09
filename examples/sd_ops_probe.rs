//! WRITES TO THE NT'S SD CARD, only inside `/nt_bridge_scratch`, which it
//! creates and removes again. Shows the NT's replies to make directory
//! (`7A 07`), rename (`7A 05`) and remount (`7A 06`), errors included, and
//! how long the card takes after a remount. Remounts run on an empty
//! preset; give `--load <preset>` to load one at the end. Run it with
//! `serve` stopped.
//!
//! cargo run --release --example sd_ops_probe -- <mode> [--load <preset>]
//!
//! Modes:
//! - `ops`: make directory, rename and remount, with their errors.
//! - `remount-write <ms>`: the first write `ms` milliseconds after a remount.
//! - `order`: a write after a remount that times out (1 s), then a version
//!   request: does the version reply wait for the write's?

use nt_bridge::discovery;
use nt_bridge::platform;
use nt_bridge::sd;
use nt_bridge::session::{Priority, Request, Session, SessionConfig};
use std::time::{Duration, Instant};

const DIR: &str = "/nt_bridge_scratch";

fn p(name: &str) -> String {
    format!("{DIR}/{name}")
}

fn two(a: &str, b: &str) -> Vec<u8> {
    [a.as_bytes(), &[0], b.as_bytes(), &[0]].concat()
}

fn printable(p: &[u8]) -> String {
    p.iter()
        .map(|&b| {
            if (0x20..0x7F).contains(&b) {
                b as char
            } else {
                '.'
            }
        })
        .collect()
}

/// One SD request as a tunnel client sends it (errors come back as
/// replies); prints the reply and how long it took.
async fn sd_op(s: &Session, what: &str, payload: Vec<u8>) -> Option<Vec<u8>> {
    let t = Instant::now();
    let r = s
        .request(Request::tunnel(0x7A, &payload), Priority::Client)
        .await;
    let ms = t.elapsed().as_millis();
    match r {
        Ok(r) => match r.payload() {
            Some(p) => {
                println!(
                    "{what:<44} {ms:>6} ms  {:02X?} {:?}",
                    &p[..p.len().min(2)],
                    printable(p)
                );
                Some(p.to_vec())
            }
            None => {
                println!("{what:<44} {ms:>6} ms  no reply");
                None
            }
        },
        Err(e) => {
            println!("{what:<44} {ms:>6} ms  error: {e}");
            None
        }
    }
}

async fn op(s: &Session, what: &str, code: u8, data: &[u8]) -> Option<Vec<u8>> {
    sd_op(s, what, sd::request(code, data)).await
}

async fn mkdir(s: &Session, what: &str, path: &str) -> Option<Vec<u8>> {
    op(s, what, sd::op::MKDIR, path.as_bytes()).await
}

async fn upload(s: &Session, name: &str, body: &[u8]) {
    sd_op(s, &format!("upload {name}"), sd::upload(&p(name), 0, body)).await;
}

async fn delete(s: &Session, what: &str, path: &str) -> Option<Vec<u8>> {
    sd_op(s, what, sd::delete(path)).await
}

async fn rename(s: &Session, what: &str, from: &str, to: &str) -> Option<Vec<u8>> {
    op(s, what, sd::op::RENAME, &two(from, to)).await
}

async fn remount(s: &Session) -> anyhow::Result<()> {
    // An empty preset first: the card goes away under a running one.
    s.request(Request::new(0x35, &[]), Priority::Client).await?;
    op(s, "remount", sd::op::REMOUNT, &[0]).await;
    Ok(())
}

async fn list(s: &Session, dir: &str) {
    let r = s
        .request(Request::new(0x7A, &sd::list(dir)), Priority::Client)
        .await;
    match r.ok().and_then(|r| r.payload().and_then(sd::parse_list)) {
        Some(es) => println!(
            "  {dir}: {:?}",
            es.iter()
                .map(|e| format!(
                    "{}{} {}",
                    e.name,
                    if e.directory { "/" } else { "" },
                    e.size
                ))
                .collect::<Vec<_>>()
        ),
        None => println!("  {dir}: cannot list"),
    }
}

async fn ops(s: &Session) -> anyhow::Result<()> {
    mkdir(s, "mkdir scratch", DIR).await;
    mkdir(s, "mkdir scratch again (exists)", DIR).await;
    mkdir(s, "mkdir with a missing parent", &p("no/such")).await;
    mkdir(s, "mkdir scratch/sub", &p("sub")).await;
    upload(s, "a.txt", b"hello").await;
    upload(s, "c.txt", b"other file").await;
    list(s, DIR).await;

    rename(s, "rename a.txt -> b.txt", &p("a.txt"), &p("b.txt")).await;
    rename(s, "rename missing -> x.txt", &p("missing"), &p("x.txt")).await;
    rename(
        s,
        "rename b.txt -> c.txt (exists)",
        &p("b.txt"),
        &p("c.txt"),
    )
    .await;
    list(s, DIR).await;
    rename(
        s,
        "rename b.txt -> sub/b.txt (move)",
        &p("b.txt"),
        &p("sub/b.txt"),
    )
    .await;
    rename(s, "rename sub -> sub2 (a directory)", &p("sub"), &p("sub2")).await;
    rename(
        s,
        "rename c.txt -> C.TXT (case only)",
        &p("c.txt"),
        &p("C.TXT"),
    )
    .await;
    list(s, DIR).await;
    list(s, &p("sub2")).await;
    delete(s, "delete a non-empty directory", &p("sub2")).await;

    remount(s).await?;
    list(s, DIR).await;
    // Give the card the time it takes after a remount before writing.
    tokio::time::sleep(Duration::from_secs(15)).await;

    delete(s, "delete sub2/b.txt", &p("sub2/b.txt")).await;
    delete(s, "delete C.TXT", &p("C.TXT")).await;
    delete(s, "delete c.txt (gone: same name)", &p("c.txt")).await;
    delete(s, "delete directory sub2 (empty)", &p("sub2")).await;
    Ok(())
}

async fn remount_write(s: &Session, delay: u64) -> anyhow::Result<()> {
    mkdir(s, "mkdir scratch", DIR).await;
    upload(s, "a.txt", b"hello").await;
    upload(s, "b.txt", b"hello").await;
    remount(s).await?;
    tokio::time::sleep(Duration::from_millis(delay)).await;
    let t = Instant::now();
    let v = s.request(Request::new(0x22, &[]), Priority::Client).await;
    println!(
        "version {delay} ms after the remount: {} ms, ok={}",
        t.elapsed().as_millis(),
        v.is_ok()
    );
    op(s, "list scratch", sd::op::LIST, DIR.as_bytes()).await;
    delete(s, "delete a.txt (first write)", &p("a.txt")).await;
    delete(s, "delete b.txt", &p("b.txt")).await;
    Ok(())
}

async fn order(s: &Session) -> anyhow::Result<()> {
    mkdir(s, "mkdir scratch", DIR).await;
    upload(s, "a.txt", b"hello").await;
    remount(s).await?;
    let t = Instant::now();
    let d = s
        .request(
            Request::new(0x7A, &sd::delete(&p("a.txt"))),
            Priority::Client,
        )
        .await;
    println!(
        "delete, 1 s timeout: {:?} at {} ms",
        d.err(),
        t.elapsed().as_millis()
    );
    let v = s.request(Request::new(0x22, &[]), Priority::Client).await;
    println!(
        "version sent after it: ok={} at {} ms",
        v.is_ok(),
        t.elapsed().as_millis()
    );
    tokio::time::sleep(Duration::from_secs(15)).await;
    list(s, DIR).await;
    Ok(())
}

/// The preset's name and slot count.
async fn preset(s: &Session) -> anyhow::Result<(String, u8)> {
    let n = s.request(Request::new(0x41, &[]), Priority::Client).await?;
    let c = s.request(Request::new(0x60, &[]), Priority::Client).await?;
    let name = n.payload().and_then(nt_bridge::protocol::preset_name);
    let slots = c.payload().and_then(nt_bridge::protocol::slot_count);
    Ok((name.unwrap_or_default(), slots.map_or(0, |c| c.slots)))
}

/// Remount with a preset running, as nt_helper does.
async fn remount_live(s: &Session, path: &str) -> anyhow::Result<()> {
    let (cmd, pl) = nt_bridge::edit::wire::load_preset(path, false);
    s.request(Request::new(cmd, &pl), Priority::Client).await?;
    tokio::time::sleep(Duration::from_secs(3)).await;
    println!("before: {:?}", preset(s).await?);
    op(s, "remount (preset running)", sd::op::REMOUNT, &[0]).await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    println!("after: {:?}", preset(s).await?);
    list(s, "/presets").await;
    Ok(())
}

/// With a preset running: an SD read and a write `delay` ms after the
/// remount's reply, nothing sent in between.
async fn remount_busy(s: &Session, path: &str, delay: u64) -> anyhow::Result<()> {
    let (cmd, pl) = nt_bridge::edit::wire::load_preset(path, false);
    s.request(Request::new(cmd, &pl), Priority::Client).await?;
    tokio::time::sleep(Duration::from_secs(3)).await;
    mkdir(s, "mkdir scratch", DIR).await;
    upload(s, "a.txt", b"hello").await;
    op(s, "remount (preset running)", sd::op::REMOUNT, &[0]).await;
    tokio::time::sleep(Duration::from_millis(delay)).await;
    op(s, &format!("list / {delay} ms after"), sd::op::LIST, b"/").await;
    delete(s, "delete a.txt", &p("a.txt")).await;
    Ok(())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mode = args.first().map(String::as_str).unwrap_or("ops");
    let load = args
        .iter()
        .position(|a| a == "--load")
        .and_then(|i| args.get(i + 1));
    let cfg = SessionConfig {
        sd_timeout: Duration::from_secs(if mode == "order" { 1 } else { 60 }),
        reply_timeout: Duration::from_secs(20),
        ping_interval: Duration::from_secs(3600),
        ..SessionConfig::default()
    };
    let nt = platform::list()
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("no NT found"))?;
    let (s, _guard) = platform::open(&nt, 0, cfg)?;
    let found = discovery::discover(&s, None, false).await;
    let f = found
        .first()
        .ok_or_else(|| anyhow::anyhow!("NT did not answer"))?;
    s.set_sysex_id(f.sysex_id).await?;

    let r = match mode {
        "ops" => ops(&s).await,
        "remount-write" => {
            let delay = args.get(1).and_then(|d| d.parse().ok()).unwrap_or(0);
            remount_write(&s, delay).await
        }
        "order" => order(&s).await,
        "remount-busy" => match load {
            Some(path) => {
                let delay = args.get(1).and_then(|d| d.parse().ok()).unwrap_or(0);
                remount_busy(&s, path, delay).await
            }
            None => Err(anyhow::anyhow!("give --load <preset>")),
        },
        "remount-live" => match load {
            Some(path) => remount_live(&s, path).await,
            None => Err(anyhow::anyhow!("give --load <preset>")),
        },
        m => Err(anyhow::anyhow!("unknown mode {m}")),
    };

    // Clean up whatever is left, deepest first.
    for f in ["sub2/b.txt", "sub/b.txt", "a.txt", "b.txt", "c.txt"] {
        let _ = s
            .request(Request::new(0x7A, &sd::delete(&p(f))), Priority::Client)
            .await;
    }
    for path in [p("sub2"), p("sub"), DIR.to_string()] {
        let _ = s
            .request(Request::new(0x7A, &sd::delete(&path)), Priority::Client)
            .await;
    }
    list(&s, "/").await;
    if let Some(path) = load {
        let (cmd, pl) = nt_bridge::edit::wire::load_preset(path, false);
        s.request(Request::new(cmd, &pl), Priority::Client).await?;
        println!("loaded {path}");
    }
    r
}
