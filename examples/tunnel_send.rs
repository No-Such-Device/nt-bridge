//! Send NT requests through a running Bridge's tunnel and print every
//! reply that comes back within a second, with its timing. For trying out
//! requests the Bridge has no tool for.
//!
//! cargo run --release --example tunnel_send -- [--url ws://…] <request>…
//!
//! Each request is the command and payload in hex, e.g. "4A 01 00 00 03",
//! or `@<cmd> <file>`: the command, a 0 byte, then the file's bytes (the
//! form of `0x11` and `0x12`, Scala tuning files).

use futures_util::{SinkExt, StreamExt};
use nt_bridge::codec;
use std::time::{Duration, Instant};
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

fn hex(s: &str) -> anyhow::Result<Vec<u8>> {
    s.split_whitespace()
        .map(|b| u8::from_str_radix(b, 16).map_err(Into::into))
        .collect()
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

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let mut args: Vec<String> = std::env::args().skip(1).collect();
    let url = match args.iter().position(|a| a == "--url") {
        Some(i) => {
            let u = args.remove(i + 1);
            args.remove(i);
            u
        }
        None => "ws://127.0.0.1:3848/nts/nt-0077/midi".into(),
    };
    let (mut c, _) = connect_async(&url).await?;
    // `--poll <request> <ms> <times>`: send it every `ms`, printing each
    // reply's payload as it changes.
    if let Some(i) = args.iter().position(|a| a == "--poll") {
        let b = hex(&args[i + 1])?;
        let every: u64 = args[i + 2].parse()?;
        let times: usize = args[i + 3].parse()?;
        args.drain(i..i + 4);
        let first = args.first().cloned();
        let t = Instant::now();
        if let Some(a) = first {
            let w = hex(&a)?;
            c.send(Message::Binary(codec::build(0, w[0], &w[1..]).into()))
                .await?;
            println!("sent {:02X}", w[0]);
        }
        let mut last = None;
        for _ in 0..times {
            c.send(Message::Binary(codec::build(0, b[0], &b[1..]).into()))
                .await?;
            let got = loop {
                match timeout(Duration::from_millis(every.max(300)), c.next()).await {
                    Ok(Some(Ok(Message::Binary(m)))) => match codec::parse(&m) {
                        Some(p) if p.cmd == b[0] || p.cmd == b[0] + 0x10 => {
                            break Some(p.payload.to_vec());
                        }
                        _ => {}
                    },
                    Ok(Some(Ok(_))) => {}
                    _ => break None,
                }
            };
            if got != last {
                println!("  {:>5} ms  {:02X?}", t.elapsed().as_millis(), got);
                last = got;
            }
            tokio::time::sleep(Duration::from_millis(every)).await;
        }
        return Ok(());
    }
    for a in args {
        let (cmd, payload) = if let Some(rest) = a.strip_prefix('@') {
            let (cmd, path) = rest
                .split_once(' ')
                .ok_or_else(|| anyhow::anyhow!("@<cmd> <file>"))?;
            let mut p = vec![0u8];
            p.extend(std::fs::read(path)?);
            (u8::from_str_radix(cmd, 16)?, p)
        } else {
            let b = hex(&a)?;
            (b[0], b[1..].to_vec())
        };
        let t = Instant::now();
        c.send(Message::Binary(codec::build(0, cmd, &payload).into()))
            .await?;
        println!("sent {cmd:02X} ({} payload bytes)", payload.len());
        while let Ok(Some(m)) = timeout(Duration::from_secs(1), c.next()).await {
            if let Message::Binary(b) = m? {
                match codec::parse(&b) {
                    Some(p) => println!(
                        "  {:>5} ms  reply {:02X} {:02X?} {:?}",
                        t.elapsed().as_millis(),
                        p.cmd,
                        &p.payload[..p.payload.len().min(8)],
                        printable(p.payload)
                    ),
                    None => println!(
                        "  {:>5} ms  other {:02X?}",
                        t.elapsed().as_millis(),
                        &b[..b.len().min(8)]
                    ),
                }
            }
        }
    }
    Ok(())
}
