//! The SysEx tunnel for nt_helper (spec §10): one WebSocket per client and
//! NT, at `/nts/{name}/midi`. Each binary frame is one complete MIDI
//! message. Requests join the NT's queue; each reply goes only to the client
//! that asked; the NT's other output goes to every client.

use crate::codec::{self, MidiMessage};
use crate::registry::Registry;
use crate::session::{Health, Priority, Reply, Request, Session, SessionError};
use crate::tracker::ModelHandle;
use axum::Json;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, info, warn};

/// The largest message a client may send or be sent.
pub const MAX_MESSAGE: usize = 100 << 20;
/// What may wait to be sent to one client before it is closed as too slow.
pub const QUEUE_MESSAGES: usize = 1000;
pub const QUEUE_BYTES: usize = 16 << 20;

/// Close codes (spec §10).
pub mod close {
    pub const NT_ABSENT: u16 = 4001;
    pub const TOO_SLOW: u16 = 4002;
    pub const UNSUPPORTED: u16 = 4003;
}

/// `GET /nts/{name}/midi`.
pub async fn handler(
    ws: WebSocketUpgrade,
    Path(name): Path<String>,
    State(registry): State<Arc<Registry>>,
) -> Response {
    let entry = match registry.find(Some(&name)) {
        Ok(e) => e,
        Err(e) => return (StatusCode::NOT_FOUND, Json(e.to_json())).into_response(),
    };
    let (session, model, name) = (
        entry.session.clone(),
        entry.model.clone(),
        entry.name.clone(),
    );
    ws.max_message_size(MAX_MESSAGE)
        .max_frame_size(MAX_MESSAGE)
        .on_upgrade(move |socket| async move {
            info!(nt = %name, "tunnel client connected");
            let code = run(socket, session, model).await;
            info!(nt = %name, ?code, "tunnel client gone");
        })
}

/// Messages waiting to go to one client, bounded by count and bytes.
struct Outbox {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    messages: AtomicUsize,
    bytes: AtomicUsize,
    /// Set to a close code to end the connection.
    close: watch::Sender<Option<u16>>,
}

impl Outbox {
    fn push(&self, m: Vec<u8>) {
        let n = self.messages.fetch_add(1, Ordering::SeqCst) + 1;
        let b = self.bytes.fetch_add(m.len(), Ordering::SeqCst) + m.len();
        if n > QUEUE_MESSAGES || b > QUEUE_BYTES {
            self.close(close::TOO_SLOW);
            return;
        }
        let _ = self.tx.send(m);
    }

    fn sent(&self, len: usize) {
        self.messages.fetch_sub(1, Ordering::SeqCst);
        self.bytes.fetch_sub(len, Ordering::SeqCst);
    }

    fn close(&self, code: u16) {
        self.close.send_if_modified(|c| {
            if c.is_none() {
                *c = Some(code);
                true
            } else {
                false
            }
        });
    }
}

/// What a client sent.
#[derive(Debug, PartialEq)]
enum Frame<'a> {
    /// A disting NT SysEx: its ID byte, command and payload.
    Nt {
        id: u8,
        cmd: u8,
        payload: &'a [u8],
    },
    /// A short message, or SysEx for something else: passed on as it is.
    Other,
    Invalid,
}

fn frame(b: &[u8]) -> Frame<'_> {
    match b.first() {
        Some(0xF0) => {
            let inner = &b[1..b.len().saturating_sub(1)];
            if b.len() < 2 || b[b.len() - 1] != 0xF7 || inner.iter().any(|&x| x >= 0x80) {
                return Frame::Invalid;
            }
            match codec::parse(b) {
                Some(p) => Frame::Nt {
                    id: p.id,
                    cmd: p.cmd,
                    payload: p.payload,
                },
                None => Frame::Other,
            }
        }
        Some(&s) if s >= 0x80 && s != 0xF7 => {
            let data = &b[1..];
            if b.len() == codec::short_len(s) && data.iter().all(|&x| x < 0x80) {
                Frame::Other
            } else {
                Frame::Invalid
            }
        }
        _ => Frame::Invalid,
    }
}

type Pending = oneshot::Receiver<Result<Reply, SessionError>>;

/// Serve one client until it goes, or the NT does. Returns the close code
/// sent, if any.
async fn run(mut socket: WebSocket, session: Session, model: Option<ModelHandle>) -> Option<u16> {
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (close_tx, mut close_rx) = watch::channel(None);
    let outbox = Arc::new(Outbox {
        tx: out_tx,
        messages: AtomicUsize::new(0),
        bytes: AtomicUsize::new(0),
        close: close_tx,
    });
    // The ID this client last addressed: replies go back with it.
    let last_id = Arc::new(AtomicU8::new(0));
    let supported = model.is_some();

    // Replies, in the order their requests were sent.
    let (pending_tx, mut pending_rx) = mpsc::unbounded_channel::<Pending>();
    let replies = {
        let (outbox, last_id) = (outbox.clone(), last_id.clone());
        tokio::spawn(async move {
            while let Some(rx) = pending_rx.recv().await {
                // An error (no reply, NT unresponsive) sends nothing: the
                // client times out, as it would on USB.
                if let Ok(Ok(reply)) = rx.await {
                    for mut m in reply.messages {
                        if codec::parse(&m).is_some() {
                            m[5] = last_id.load(Ordering::SeqCst);
                        }
                        outbox.push(m);
                    }
                }
            }
        })
    };
    // Everything else the NT sends: CCs, notes, clock, late Lua output.
    let others = {
        let outbox = outbox.clone();
        let mut rx = session.subscribe();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(MidiMessage::Sysex(m) | MidiMessage::Short(m)) => outbox.push(m),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        warn!(missed = n, "tunnel client missed NT output");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
        })
    };
    let absent = {
        let outbox = outbox.clone();
        let mut health = session.watch_health();
        tokio::spawn(async move {
            let _ = health.wait_for(|h| *h == Health::Closed).await;
            outbox.close(close::NT_ABSENT);
        })
    };

    let code = loop {
        tokio::select! {
            biased;
            _ = close_rx.changed() => break *close_rx.borrow(),
            m = out_rx.recv() => {
                let Some(m) = m else { break None };
                let len = m.len();
                if socket.send(Message::from(m)).await.is_err() {
                    break None;
                }
                outbox.sent(len);
            }
            msg = socket.recv() => match msg {
                Some(Ok(Message::Binary(b))) => {
                    match frame(&b) {
                        Frame::Nt { id, cmd, payload } => {
                            if !supported && cmd != 0x22 {
                                // Only the version can be asked of firmware
                                // the Bridge does not support.
                                outbox.close(close::UNSUPPORTED);
                                continue;
                            }
                            last_id.store(id, Ordering::SeqCst);
                            let rx = session.submit(Request::new(cmd, payload), Priority::Client);
                            let _ = pending_tx.send(rx);
                            if let Some(m) = &model {
                                m.tunnel_wrote(cmd, payload);
                            }
                        }
                        Frame::Other => {
                            let rx = session.submit(Request::raw(&b), Priority::Client);
                            let _ = pending_tx.send(rx);
                        }
                        Frame::Invalid => {
                            debug!(len = b.len(), "tunnel frame is not one MIDI message; dropped");
                        }
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break None,
                Some(Ok(_)) => {}
            }
        }
    };
    if let Some(code) = code {
        let _ = socket
            .send(Message::Close(Some(CloseFrame {
                code,
                reason: match code {
                    close::NT_ABSENT => "NT absent",
                    close::TOO_SLOW => "too slow",
                    _ => "NT firmware not supported",
                }
                .into(),
            })))
            .await;
    }
    // Requests not yet sent are dropped with their receivers.
    replies.abort();
    others.abort();
    absent.abort();
    code
}

#[cfg(test)]
mod tests;
