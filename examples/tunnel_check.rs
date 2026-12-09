//! Exercises the SysEx tunnel of a running Bridge (`nt-bridge serve`), the
//! way nt_helper would. WRITES TO THE NT: renames the preset and renames it
//! back (not saved).
//!
//! cargo run --release --example tunnel_check -- [ws://127.0.0.1:3848/nts/nt-0077/midi]

use futures_util::{SinkExt, StreamExt};
use nt_bridge::codec;
use std::time::{Duration, Instant};
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

type Client =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn send(c: &mut Client, id: u8, cmd: u8, payload: &[u8]) -> anyhow::Result<()> {
    c.send(Message::Binary(codec::build(id, cmd, payload).into()))
        .await?;
    Ok(())
}

/// The next NT SysEx reply with command `cmd`, skipping anything else.
async fn reply(c: &mut Client, cmd: u8) -> anyhow::Result<Vec<u8>> {
    loop {
        let m = timeout(Duration::from_secs(5), c.next())
            .await?
            .ok_or_else(|| anyhow::anyhow!("closed"))??;
        if let Message::Binary(b) = m
            && codec::parse(&b).is_some_and(|p| p.cmd == cmd)
        {
            return Ok(b.to_vec());
        }
    }
}

fn name_of(m: &[u8]) -> String {
    let p = codec::parse(m).unwrap().payload;
    String::from_utf8_lossy(p.split(|b| *b == 0).next().unwrap_or(&[]))
        .trim_end()
        .to_string()
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let url = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "ws://127.0.0.1:3848/nts/nt-0077/midi".into());
    let (mut c, _) = connect_async(&url).await?;
    println!("connected to {url}");

    let t = Instant::now();
    send(&mut c, 7, 0x22, &[]).await?;
    let v = reply(&mut c, 0x32).await?;
    println!(
        "version at ID 7: reply ID {} in {:.1} ms: {:?}",
        v[5],
        t.elapsed().as_secs_f64() * 1e3,
        name_of(&v)
    );

    send(&mut c, 0, 0x60, &[]).await?;
    let slots = codec::parse(&reply(&mut c, 0x60).await?).unwrap().payload[0];
    let t = Instant::now();
    for s in 0..slots {
        send(&mut c, 0, 0x44, &[s]).await?;
    }
    for s in 0..slots {
        let r = reply(&mut c, 0x44).await?;
        assert_eq!(codec::parse(&r).unwrap().payload[0], s, "replies in order");
    }
    println!(
        "{slots} pipelined value reads: {:.1} ms",
        t.elapsed().as_secs_f64() * 1e3
    );

    let t = Instant::now();
    send(&mut c, 0, 0x01, &[]).await?;
    let shot = reply(&mut c, 0x33).await?;
    println!(
        "screenshot: {} bytes in {:.1} ms",
        shot.len(),
        t.elapsed().as_secs_f64() * 1e3
    );

    send(&mut c, 0, 0x41, &[]).await?;
    let old = name_of(&reply(&mut c, 0x41).await?);
    let mut p = b"Tunnel check".to_vec();
    p.push(0);
    send(&mut c, 0, 0x47, &p).await?;
    send(&mut c, 0, 0x41, &[]).await?;
    println!("renamed to {:?}", name_of(&reply(&mut c, 0x41).await?));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut p = old.as_bytes().to_vec();
    p.push(0);
    send(&mut c, 0, 0x47, &p).await?;
    send(&mut c, 0, 0x41, &[]).await?;
    println!("renamed back to {:?}", name_of(&reply(&mut c, 0x41).await?));
    tokio::time::sleep(Duration::from_millis(300)).await;
    c.close(None).await?;
    Ok(())
}
