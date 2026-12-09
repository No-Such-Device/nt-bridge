//! Through the tunnel of a running Bridge (`nt-bridge serve`), the way
//! nt_helper would: SD-card requests for paths that do not exist (their
//! error replies must reach the client), and reads the NT may leave
//! unanswered (they must not hold up the next request). Changes nothing on
//! the card: only missing paths are listed, read, deleted or renamed.
//!
//! cargo run --release --example tunnel_replies -- [ws://127.0.0.1:3848/nts/nt-0077/midi]

use futures_util::{SinkExt, StreamExt};
use nt_bridge::codec;
use std::time::{Duration, Instant};
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

type Client =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const MISSING: &str = "/nt_bridge_no_such_file.json";

/// SD-card request payload: op, data, checksum.
fn sd(op: u8, data: &[u8]) -> Vec<u8> {
    nt_bridge::sd::request(op, data)
}

/// Send one request; the first NT reply within `wait`, and how long it took.
async fn ask(c: &mut Client, cmd: u8, payload: &[u8], wait: Duration) -> (Option<Vec<u8>>, u128) {
    let t = Instant::now();
    c.send(Message::Binary(codec::build(0, cmd, payload).into()))
        .await
        .unwrap();
    let got = loop {
        match timeout(wait, c.next()).await {
            Ok(Some(Ok(Message::Binary(b)))) if codec::parse(&b).is_some() => {
                break Some(b.to_vec());
            }
            Ok(Some(Ok(_))) => continue,
            _ => break None,
        }
    };
    (got, t.elapsed().as_millis())
}

fn show(what: &str, r: &(Option<Vec<u8>>, u128)) {
    match &r.0 {
        Some(m) => {
            let p = codec::parse(m).unwrap();
            let text: String = p
                .payload
                .iter()
                .map(|&b| {
                    if (0x20..0x7F).contains(&b) {
                        b as char
                    } else {
                        '.'
                    }
                })
                .collect();
            println!("{what:<44} {:>5} ms  reply {:02X} {text:?}", r.1, p.cmd);
        }
        None => println!("{what:<44} {:>5} ms  no reply", r.1),
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let url = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "ws://127.0.0.1:3848/nts/nt-0077/midi".into());
    let (mut c, _) = connect_async(&url).await?;
    let long = Duration::from_secs(12);

    // SD errors: list, download, delete and rename a missing file.
    let rename = [MISSING.as_bytes(), &[0], b"/nt_bridge_no_such_file2.json"].concat();
    for (what, op, data) in [
        (
            "SD list a missing directory",
            1u8,
            MISSING.as_bytes().to_vec(),
        ),
        ("SD download a missing file", 2, MISSING.as_bytes().to_vec()),
        ("SD delete a missing file", 3, MISSING.as_bytes().to_vec()),
        ("SD rename a missing file", 5, rename.clone()),
    ] {
        let r = ask(&mut c, 0x7A, &sd(op, &data), long).await;
        show(what, &r);
    }

    // Reads about a slot that does not exist, each followed by a version
    // request: how long the read takes, and whether the next is held up.
    let slot = 99u8;
    for (what, cmd, payload) in [
        ("0x49 enum strings, slot 99", 0x49u8, vec![slot, 0, 0, 1]),
        ("0x4B mapping, slot 99", 0x4B, vec![slot, 0, 0, 1]),
        ("0x61 routing, slot 99", 0x61, vec![slot]),
        ("0x50 value string, slot 99", 0x50, vec![slot, 0, 0, 1]),
        ("0x59 preset data, kind 9", 0x59, vec![9]),
    ] {
        let t = Instant::now();
        for (cmd, p) in [(cmd, &payload[..]), (0x22, &[][..])] {
            c.send(Message::Binary(codec::build(0, cmd, p).into()))
                .await?;
        }
        let mut answered = None;
        loop {
            match timeout(long, c.next()).await {
                Ok(Some(Ok(Message::Binary(b)))) => match codec::parse(&b) {
                    Some(p) if p.cmd == 0x32 => break,
                    Some(p) => answered = Some(p.cmd),
                    None => {}
                },
                Ok(Some(Ok(_))) => {}
                _ => anyhow::bail!("no version reply"),
            }
        }
        println!(
            "{what:<44} {}; the version after it came at {} ms",
            match answered {
                Some(c) => format!("answered ({c:02X})"),
                None => "no reply".into(),
            },
            t.elapsed().as_millis()
        );
    }
    Ok(())
}
