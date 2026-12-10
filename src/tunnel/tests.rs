//! Tunnel tests: a real server on a loopback port, WebSocket clients, and a
//! fake NT behind the session.

use super::*;
use crate::registry::{NtEntry, Registry};
use crate::server::{ServeConfig, router};
use crate::session::tests::{FakeNt, fake, now};
use crate::session::{MidiOut, SessionConfig};
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message as Ws;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use tokio_util::sync::CancellationToken;

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// A fake NT at SysEx ID 0 that answers its version and slot count.
fn nt() -> (Session, FakeNt) {
    fake(0, SessionConfig::default(), |id, cmd, _, _| match cmd {
        0x22 => now(id, 0x32, b"v1.21.0\0x\0"),
        0x60 => now(id, 0x60, &[1, 12, 8, 44]),
        _ => vec![],
    })
}

fn entry(session: Session, supported: bool) -> NtEntry {
    let model = supported.then(ModelHandle::pending);
    NtEntry {
        name: "nt-0077".into(),
        identity: "11112-0077".into(),
        port: "disting NT".into(),
        firmware: if supported { "1.21.0" } else { "1.13.0" }.into(),
        session,
        model,
    }
}

/// Serve `entries`; the tunnel URL of the NT named nt-0077.
async fn serve(entries: Vec<NtEntry>) -> String {
    serve_with(entries, None).await
}

async fn serve_with(entries: Vec<NtEntry>, token: Option<&str>) -> String {
    serve_full(entries, token, CancellationToken::new()).await
}

async fn serve_full(
    entries: Vec<NtEntry>,
    token: Option<&str>,
    cancel: CancellationToken,
) -> String {
    let cfg = ServeConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        token.map(Into::into),
        1 << 20,
    )
    .unwrap();
    let app = router(Arc::new(Registry::new(entries)), &cfg, cancel);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await });
    format!("ws://{addr}/nts/nt-0077/midi")
}

async fn connect(url: &str) -> Client {
    connect_async(url).await.unwrap().0
}

async fn send(c: &mut Client, bytes: &[u8]) {
    c.send(Ws::Binary(bytes.to_vec().into())).await.unwrap();
}

/// The next message within `ms`, if any.
async fn next(c: &mut Client, ms: u64) -> Option<Ws> {
    timeout(Duration::from_millis(ms), c.next())
        .await
        .ok()
        .flatten()
        .and_then(Result::ok)
}

async fn next_binary(c: &mut Client) -> Vec<u8> {
    match next(c, 2000).await {
        Some(Ws::Binary(b)) => b.to_vec(),
        other => panic!("expected a binary frame, got {other:?}"),
    }
}

fn version_request(id: u8) -> Vec<u8> {
    codec::build(id, 0x22, &[])
}

#[tokio::test]
async fn a_reply_goes_to_the_client_that_asked_with_its_id() {
    let (session, _nt) = nt();
    let url = serve(vec![entry(session, true)]).await;
    let (mut a, mut b) = (connect(&url).await, connect(&url).await);
    // The fake NT answers only at ID 0: the request went out with the NT's
    // ID, and the reply comes back with the client's.
    send(&mut a, &version_request(5)).await;
    let r = next_binary(&mut a).await;
    let p = codec::parse(&r).unwrap();
    assert_eq!((p.id, p.cmd), (5, 0x32));
    assert!(next(&mut b, 200).await.is_none(), "b asked nothing");
}

#[tokio::test]
async fn an_sd_error_reaches_the_client_with_its_id() {
    let (session, _nt) = fake(0, SessionConfig::default(), |id, cmd, _, _| match cmd {
        0x7A => now(id, 0x7A, b"\x01Unable to open file\0"),
        _ => vec![],
    });
    let url = serve(vec![entry(session, true)]).await;
    let mut a = connect(&url).await;
    for op in 1u8..=8 {
        let t = std::time::Instant::now();
        send(&mut a, &codec::build(3, 0x7A, &[op, b'/', b'x', 0])).await;
        let r = next_binary(&mut a).await;
        let p = codec::parse(&r).unwrap();
        assert_eq!(
            (p.id, p.cmd, p.payload),
            (3, 0x7A, &b"\x01Unable to open file\0"[..]),
            "op {op}"
        );
        // A remount the NT refuses (op 6 here) holds nothing up.
        assert!(
            t.elapsed() < Duration::from_millis(500),
            "op {op}: at once, not at a timeout"
        );
    }
}

#[tokio::test]
async fn a_silent_optional_read_does_not_hold_up_the_next_request() {
    let (session, _nt) = nt();
    let url = serve(vec![entry(session, true)]).await;
    let mut a = connect(&url).await;
    // The fake NT never answers a mapping read: nt_helper waits 100 ms.
    let t = std::time::Instant::now();
    send(&mut a, &codec::build(1, 0x4B, &[0, 0, 0, 1])).await;
    send(&mut a, &version_request(1)).await;
    let r = next_binary(&mut a).await;
    assert_eq!(r[6], 0x32, "only the version is answered");
    let ms = t.elapsed().as_millis();
    assert!((100..600).contains(&ms), "{ms} ms");
}

#[tokio::test]
async fn pipelined_requests_get_replies_in_order() {
    let (session, _nt) = nt();
    let url = serve(vec![entry(session, true)]).await;
    let mut a = connect(&url).await;
    send(&mut a, &codec::build(1, 0x60, &[])).await;
    send(&mut a, &version_request(1)).await;
    send(&mut a, &codec::build(1, 0x60, &[])).await;
    let cmds: Vec<u8> = [
        next_binary(&mut a).await,
        next_binary(&mut a).await,
        next_binary(&mut a).await,
    ]
    .iter()
    .map(|m| m[6])
    .collect();
    assert_eq!(cmds, [0x60, 0x32, 0x60]);
}

#[tokio::test]
async fn nt_output_goes_to_every_client() {
    let (session, nt) = nt();
    let url = serve(vec![entry(session, true)]).await;
    let (mut a, mut b) = (connect(&url).await, connect(&url).await);
    // A round trip each: both are being served.
    for c in [&mut a, &mut b] {
        send(c, &version_request(0)).await;
        next_binary(c).await;
    }
    nt.inject.send(vec![0xB0, 7, 100]).unwrap();
    assert_eq!(next_binary(&mut a).await, [0xB0, 7, 100]);
    assert_eq!(next_binary(&mut b).await, [0xB0, 7, 100]);
}

#[tokio::test]
async fn other_messages_pass_through_and_bad_frames_are_dropped() {
    let (session, nt) = nt();
    let url = serve(vec![entry(session, true)]).await;
    let mut a = connect(&url).await;
    let identity = [0xF0, 0x7E, 0x7F, 0x06, 0x01, 0xF7];
    send(&mut a, &[0x90, 60, 100]).await;
    send(&mut a, &[0x90, 60]).await; // short a byte
    send(&mut a, &[0xF0, 0x01, 0x90, 0xF7]).await; // a status byte inside
    send(&mut a, &identity).await;
    send(&mut a, &version_request(0)).await;
    next_binary(&mut a).await;
    let sent = nt.sent();
    assert_eq!(sent[0], [0x90, 60, 100]);
    assert_eq!(sent[1], identity);
    assert_eq!(codec::parse(&sent[2]).unwrap().cmd, 0x22);
    assert_eq!(sent.len(), 3);
}

#[tokio::test]
async fn an_unsupported_nt_is_plain_pass_through() {
    let (session, _nt) = nt();
    let url = serve(vec![entry(session, false)]).await;
    let mut a = connect(&url).await;
    send(&mut a, &version_request(0)).await;
    assert_eq!(next_binary(&mut a).await[6], 0x32);
    send(&mut a, &codec::build(0, 0x60, &[])).await;
    assert_eq!(next_binary(&mut a).await[6], 0x60);
}

struct Sink;

impl MidiOut for Sink {
    fn send(&mut self, _: &[u8]) -> Result<(), String> {
        Ok(())
    }
}

#[tokio::test]
async fn clients_are_closed_when_the_nt_goes() {
    let (input, input_rx) = mpsc::unbounded_channel();
    let session = Session::spawn(Box::new(Sink), input_rx, 0, SessionConfig::default());
    let url = serve(vec![entry(session, true)]).await;
    let mut a = connect(&url).await;
    // Let the connection be served, then unplug.
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(input);
    match next(&mut a, 2000).await {
        Some(Ws::Close(Some(f))) => assert_eq!(u16::from(f.code), close::NT_ABSENT),
        other => panic!("expected a close, got {other:?}"),
    }
}

#[tokio::test]
async fn an_unknown_nt_is_not_found() {
    let (session, _nt) = nt();
    let url = serve(vec![entry(session, true)]).await;
    let e = connect_async(url.replace("nt-0077", "nt-9999"))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("404"), "{e}");
}

#[tokio::test]
async fn a_client_that_falls_behind_is_closed() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (close, close_rx) = watch::channel(None);
    let outbox = Outbox::new(tx, close);
    for _ in 0..QUEUE_MESSAGES {
        outbox.push(vec![0xF8]);
    }
    assert_eq!(*close_rx.borrow(), None);
    // Sending one makes room for one.
    rx.recv().await.unwrap();
    outbox.sent(1);
    outbox.push(vec![0xF8]);
    assert_eq!(*close_rx.borrow(), None);
    outbox.push(vec![0xF8]);
    assert_eq!(*close_rx.borrow(), Some(close::TOO_SLOW));
    // Bytes count too, and one oversized message (e.g. an SD download) may
    // wait alongside normal traffic without a single MIDI clock tripping
    // TOO_SLOW — while a second concurrent oversized message does.
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (close, close_rx) = watch::channel(None);
    let outbox = Outbox::new(tx, close);
    outbox.push(vec![0; QUEUE_BYTES + 1]);
    assert_eq!(*close_rx.borrow(), None);
    outbox.push(vec![0xF8]);
    assert_eq!(
        *close_rx.borrow(),
        None,
        "a MIDI clock during an SD download must not trigger TOO_SLOW"
    );
    outbox.push(vec![0; QUEUE_BYTES + 1]);
    assert_eq!(*close_rx.borrow(), Some(close::TOO_SLOW));
    assert_eq!(rx.recv().await.unwrap().len(), QUEUE_BYTES + 1);
    assert_eq!(rx.recv().await.unwrap(), vec![0xF8]);
    assert_eq!(
        outbox.state.lock().unwrap().messages,
        2,
        "the refused oversized message is not counted"
    );
}

#[test]
fn frames_are_one_midi_message() {
    let v = version_request(3);
    assert_eq!(
        codec::classify_frame(&v),
        Some(MidiFrame::Nt(codec::NtSysex {
            id: 3,
            cmd: 0x22,
            payload: &[]
        }))
    );
    assert_eq!(
        codec::classify_frame(&[0xF0, 0x7E, 0x7F, 0x06, 0x01, 0xF7]),
        Some(MidiFrame::Other)
    );
    assert_eq!(codec::classify_frame(&[0xC0, 5]), Some(MidiFrame::Other));
    assert_eq!(codec::classify_frame(&[0xF8]), Some(MidiFrame::Other));
    for bad in [
        &[][..],
        &[0x40, 1, 2],
        &[0xF0, 1, 2],
        &[0xF0, 1, 0x80, 0xF7],
        &[0xB0, 1],
        &[0xB0, 1, 2, 3],
        &[0xB0, 0x80, 2],
        &[0xF7],
        &[0xF0, 0x00, 0x21, 0x27, 0x6D, 0x00, 0xF7],
    ] {
        assert_eq!(codec::classify_frame(bad), None, "{bad:?}");
    }
}

#[tokio::test]
async fn the_tunnel_needs_the_token_when_there_is_one() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let (session, _nt) = nt();
    let url = serve_with(vec![entry(session, true)], Some("s3cret")).await;
    let e = connect_async(url.as_str()).await.unwrap_err();
    assert!(e.to_string().contains("401"), "{e}");
    let mut req = url.as_str().into_client_request().unwrap();
    req.headers_mut()
        .insert("authorization", "Bearer s3cret".parse().unwrap());
    let (mut c, _) = connect_async(req).await.unwrap();
    send(&mut c, &version_request(0)).await;
    assert_eq!(next_binary(&mut c).await[6], 0x32);
}

#[tokio::test]
async fn a_client_that_stops_reading_is_cut_off() {
    let (session, nt) = nt();
    let url = serve(vec![entry(session, true)]).await;
    let mut a = connect(&url).await;
    send(&mut a, &version_request(0)).await;
    next_binary(&mut a).await;
    // 26 MB of NT output, more than the queue and the socket buffers hold,
    // while the client reads nothing.
    let mut big = vec![0xF0, 0x7D];
    big.extend(std::iter::repeat_n(0x11, 64 << 10));
    big.push(0xF7);
    for _ in 0..400 {
        nt.inject.send(big.clone()).unwrap();
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    // Now read: the connection ends instead of delivering everything.
    let mut got = 0;
    let ended = timeout(Duration::from_secs(10), async {
        while let Some(Ok(m)) = a.next().await {
            match m {
                Ws::Binary(_) => got += 1,
                Ws::Close(_) => break,
                _ => {}
            }
        }
    })
    .await;
    assert!(ended.is_ok(), "the connection stayed open");
    assert!(got < 400, "{got}");
}

#[tokio::test]
async fn each_reply_carries_the_id_of_its_own_request() {
    let (session, _nt) = nt();
    let url = serve(vec![entry(session, true)]).await;
    let mut a = connect(&url).await;
    send(&mut a, &codec::build(3, 0x60, &[])).await;
    send(&mut a, &version_request(5)).await;
    assert_eq!(next_binary(&mut a).await[5], 3);
    assert_eq!(next_binary(&mut a).await[5], 5);
}

#[tokio::test]
async fn late_nt_output_carries_the_clients_id() {
    let (session, nt) = nt();
    let url = serve(vec![entry(session, true)]).await;
    let mut a = connect(&url).await;
    send(&mut a, &version_request(9)).await;
    next_binary(&mut a).await;
    // Lua output that arrived after its request was done.
    nt.inject.send(codec::build(0, 0x09, b"hello\0")).unwrap();
    let m = next_binary(&mut a).await;
    assert_eq!((m[5], m[6]), (9, 0x09));
}

#[tokio::test]
async fn stopping_the_bridge_closes_tunnels_cleanly() {
    let (session, _nt) = nt();
    let cancel = CancellationToken::new();
    let url = serve_full(vec![entry(session, true)], None, cancel.clone()).await;
    let mut a = connect(&url).await;
    send(&mut a, &version_request(0)).await;
    next_binary(&mut a).await;
    cancel.cancel();
    match next(&mut a, 2000).await {
        Some(Ws::Close(Some(f))) => assert_eq!(u16::from(f.code), close::GOING_AWAY),
        other => panic!("expected a close, got {other:?}"),
    }
}

async fn closed_absent(c: &mut Client) {
    match next(c, 2000).await {
        Some(Ws::Close(Some(f))) => assert_eq!(u16::from(f.code), close::NT_ABSENT),
        other => panic!("expected a close, got {other:?}"),
    }
}

#[tokio::test]
async fn a_reboot_closes_clients_even_if_absence_is_never_seen() {
    let (session, nt) = nt();
    let url = serve(vec![entry(session, true)]).await;
    let mut a = connect(&url).await;
    send(&mut a, &version_request(0)).await;
    next_binary(&mut a).await;
    // New ports without the old ones seen to close: the NT went and came back
    // within a quarter second.
    nt.replug();
    closed_absent(&mut a).await;
    // A client that connects now finds the NT there.
    let mut b = connect(&url).await;
    send(&mut b, &version_request(0)).await;
    assert_eq!(codec::parse(&next_binary(&mut b).await).unwrap().cmd, 0x32);
}

#[tokio::test]
async fn a_client_connecting_while_the_nt_is_absent_is_closed() {
    let (session, nt) = nt();
    let url = serve(vec![entry(session, true)]).await;
    nt.unplug();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mut a = connect(&url).await;
    closed_absent(&mut a).await;
}

#[tokio::test]
async fn text_frames_close_the_tunnel_as_unsupported_data() {
    let (session, _nt) = nt();
    let url = serve(vec![entry(session, true)]).await;
    let mut a = connect(&url).await;
    a.send(Ws::Text("hello".into())).await.unwrap();
    match next(&mut a, 2000).await {
        Some(Ws::Close(Some(f))) => assert_eq!(u16::from(f.code), close::UNSUPPORTED_DATA),
        other => panic!("expected close 1003, got {other:?}"),
    }
}
