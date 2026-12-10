//! The SysEx tunnel for nt_helper (spec §10): one WebSocket per client and
//! NT, at `/nts/{name}/midi`. Each binary frame is one complete MIDI
//! message. Requests join the NT's queue; each reply goes only to the client
//! that asked; the NT's other output goes to every client.

use crate::codec::{self, MidiMessage};
use crate::registry::Registry;
use crate::session::{Health, Priority, Reply, Request, Session, SessionError};
use crate::tracker::{ModelHandle, tunnel_scope};
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde_json::json;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, Semaphore, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// The largest incoming message a tunnel client may send (1 MiB: covers tuning
/// files and SD upload chunks with wide headroom; outgoing SD downloads are
/// unrestricted by this receive limit).
const MAX_CLIENT_MESSAGE: usize = 1 << 20;
/// Maximum concurrent WebSocket tunnel clients served at once.
pub(crate) const MAX_CLIENTS: usize = 16;
/// What may wait to be sent to one client before it is closed as too slow.
/// One oversized message (an SD download > QUEUE_BYTES) may wait alongside
/// normal traffic up to these limits.
const QUEUE_MESSAGES: usize = 1000;
const QUEUE_BYTES: usize = 16 << 20;
/// Requests from one client sent on but not yet answered; at either limit
/// the Bridge stops reading from the client until replies come.
const IN_FLIGHT: usize = 1000;
const IN_FLIGHT_BYTES: usize = 4 << 20;
/// How long a close frame may take to go to a client that is not reading.
const CLOSE_WAIT: Duration = Duration::from_secs(1);

/// WebSocket close codes.
mod close {
    /// The Bridge is shutting down.
    pub const GOING_AWAY: u16 = 1001;
    /// A client sent a non-binary (text) frame.
    pub const UNSUPPORTED_DATA: u16 = 1003;
    pub const NT_ABSENT: u16 = 4001;
    pub const TOO_SLOW: u16 = 4002;
}

/// Shared state for tunnel upgrades: shutdown token and concurrent-client cap.
#[derive(Clone)]
pub(crate) struct TunnelContext {
    shutdown: CancellationToken,
    limit: Arc<Semaphore>,
}

impl TunnelContext {
    pub(crate) fn new(shutdown: CancellationToken) -> Self {
        TunnelContext {
            shutdown,
            limit: Arc::new(Semaphore::new(MAX_CLIENTS)),
        }
    }
}

/// `GET /nts/{name}/midi`.
pub(crate) async fn handler(
    ws: WebSocketUpgrade,
    Path(name): Path<String>,
    State(registry): State<Arc<Registry>>,
    Extension(ctx): Extension<TunnelContext>,
) -> Response {
    let entry = match registry.find(Some(&name)) {
        Ok(e) => e,
        Err(e) => return (StatusCode::NOT_FOUND, Json(e.to_json())).into_response(),
    };
    let Ok(permit) = ctx.limit.try_acquire_owned() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "code": "busy", "message": "too many tunnel clients connected" })),
        )
            .into_response();
    };
    let (session, model, name) = (
        entry.session.clone(),
        entry.model.clone(),
        entry.name.clone(),
    );
    ws.max_message_size(MAX_CLIENT_MESSAGE)
        .max_frame_size(MAX_CLIENT_MESSAGE)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            info!(nt = %name, "tunnel client connected");
            let code = run(socket, session, model, ctx.shutdown).await;
            info!(nt = %name, ?code, "tunnel client gone");
        })
}

#[derive(Default)]
struct OutboxState {
    messages: usize,
    regular_bytes: usize,
    oversize: usize,
}

/// Messages waiting to go to one client, bounded by count and bytes.
struct Outbox {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    state: Mutex<OutboxState>,
    /// Set to a close code to end the connection.
    close: watch::Sender<Option<u16>>,
}

impl Outbox {
    fn new(tx: mpsc::UnboundedSender<Vec<u8>>, close: watch::Sender<Option<u16>>) -> Outbox {
        Outbox {
            tx,
            state: Mutex::new(OutboxState::default()),
            close,
        }
    }

    fn push(&self, m: Vec<u8>) {
        let len = m.len();
        let oversized = len > QUEUE_BYTES;
        {
            let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let too_many = s.messages + 1 > QUEUE_MESSAGES;
            let too_big = if oversized {
                // Allow at most one oversized frame (e.g. an SD download) at a
                // time without letting concurrent MIDI clocks or CCs trip
                // TOO_SLOW against its size.
                s.oversize >= 1
            } else {
                s.regular_bytes.saturating_add(len) > QUEUE_BYTES
            };
            if too_many || too_big {
                drop(s);
                self.close(close::TOO_SLOW);
                return;
            }
            s.messages += 1;
            if oversized {
                s.oversize += 1;
            } else {
                s.regular_bytes += len;
            }
        }
        let _ = self.tx.send(m);
    }

    fn sent(&self, len: usize) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.messages = s.messages.saturating_sub(1);
        if len > QUEUE_BYTES {
            s.oversize = s.oversize.saturating_sub(1);
        } else {
            s.regular_bytes = s.regular_bytes.saturating_sub(len);
        }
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

/// Requests sent on and not yet answered.
#[derive(Default)]
struct InFlight {
    requests: AtomicUsize,
    bytes: AtomicUsize,
    /// Told when a request is answered.
    done: Notify,
}

impl InFlight {
    fn full(&self) -> bool {
        self.requests.load(Ordering::SeqCst) >= IN_FLIGHT
            || self.bytes.load(Ordering::SeqCst) >= IN_FLIGHT_BYTES
    }

    fn start(&self, len: usize) {
        self.requests.fetch_add(1, Ordering::SeqCst);
        self.bytes.fetch_add(len, Ordering::SeqCst);
    }

    fn end(&self, len: usize) {
        self.requests.fetch_sub(1, Ordering::SeqCst);
        self.bytes.fetch_sub(len, Ordering::SeqCst);
        self.done.notify_one();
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
                None if codec::has_nt_header(b) => Frame::Invalid,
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

/// A request sent on, waiting for its reply.
struct Pending {
    /// The ID the client used, for its reply.
    id: Option<u8>,
    len: usize,
    reply: oneshot::Receiver<Result<Reply, SessionError>>,
}

/// Serve one client until it goes, the NT goes, or the Bridge stops.
/// Returns the close code sent, if any.
async fn run(
    mut socket: WebSocket,
    session: Session,
    model: Option<ModelHandle>,
    shutdown: CancellationToken,
) -> Option<u16> {
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (close_tx, mut close_rx) = watch::channel(None);
    let outbox = Arc::new(Outbox::new(out_tx, close_tx));
    let in_flight = Arc::new(InFlight::default());
    // The ID this client last used: for NT output that answers nothing.
    // Defaults to the NT's current ID until the client sends its first frame.
    let last_id = Arc::new(AtomicU8::new(session.sysex_id()));

    // Replies, in the order their requests were sent.
    let (pending_tx, mut pending_rx) = mpsc::unbounded_channel::<Pending>();
    let replies = {
        let (outbox, in_flight) = (outbox.clone(), in_flight.clone());
        tokio::spawn(async move {
            while let Some(p) = pending_rx.recv().await {
                // An error (no reply, NT unresponsive, refused) sends
                // nothing: the client times out, as it would on USB.
                if let Ok(Ok(reply)) = p.reply.await {
                    for mut m in reply.messages {
                        if let Some(id) = p.id {
                            codec::set_id(&mut m, id);
                        }
                        outbox.push(m);
                    }
                }
                in_flight.end(p.len);
            }
        })
    };
    // Everything else the NT sends: CCs, notes, clock, late Lua output.
    let others = {
        let (outbox, last_id) = (outbox.clone(), last_id.clone());
        let mut rx = session.subscribe();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(MidiMessage::Sysex(mut m)) => {
                        codec::set_id(&mut m, last_id.load(Ordering::SeqCst));
                        outbox.push(m);
                    }
                    Ok(MidiMessage::Short(m)) => outbox.push(m),
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                        warn!(missed = n, "tunnel client missed NT output");
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                }
            }
        })
    };
    let ends = {
        let outbox = outbox.clone();
        let mut state = session.watch_state();
        let start_ports = state.borrow_and_update().ports;
        tokio::spawn(async move {
            tokio::select! {
                _ = state.wait_for(|s| s.health == Health::Closed || s.ports != start_ports) => {
                    outbox.close(close::NT_ABSENT);
                }
                () = shutdown.cancelled() => outbox.close(close::GOING_AWAY),
            }
        })
    };

    let code = loop {
        tokio::select! {
            biased;
            _ = close_rx.changed() => break *close_rx.borrow(),
            m = out_rx.recv() => {
                let Some(m) = m else { break None };
                let len = m.len();
                // A client that stops reading blocks this send; being too
                // slow ends it.
                tokio::select! {
                    r = socket.send(Message::from(m)) => if r.is_err() {
                        break None;
                    },
                    _ = close_rx.changed() => break *close_rx.borrow(),
                }
                outbox.sent(len);
            }
            // Too much in flight: read no more until replies come.
            () = in_flight.done.notified(), if in_flight.full() => {}
            msg = socket.recv(), if !in_flight.full() => match msg {
                Some(Ok(Message::Binary(b))) => {
                    let (req, id, scope) = match frame(&b) {
                        Frame::Nt { id, cmd, payload } => {
                            last_id.store(id, Ordering::SeqCst);
                            let scope = model.as_ref().and(tunnel_scope(cmd, payload));
                            (Request::tunnel(cmd, payload), Some(id), scope)
                        }
                        Frame::Other => (Request::raw(&b), None, None),
                        Frame::Invalid => {
                            debug!(len = b.len(), "tunnel frame is not one MIDI message; dropped");
                            continue;
                        }
                    };
                    in_flight.start(b.len());
                    let on_sent = scope.and_then(|s| {
                        model
                            .clone()
                            .map(|m| Box::new(move || m.tunnel_changed(s)) as Box<dyn FnOnce() + Send>)
                    });
                    let reply = session.submit_notifying(req, Priority::Client, on_sent);
                    let _ = pending_tx.send(Pending { id, len: b.len(), reply });
                }
                Some(Ok(Message::Text(_))) => break Some(close::UNSUPPORTED_DATA),
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break None,
                Some(Ok(_)) => {}
            }
        }
    };
    // Requests not yet sent are dropped with their receivers.
    replies.abort();
    others.abort();
    ends.abort();
    drop(pending_tx);
    if let Some(code) = code {
        let reason = match code {
            close::NT_ABSENT => "NT absent",
            close::TOO_SLOW => "too slow",
            close::UNSUPPORTED_DATA => "binary frames only",
            _ => "Bridge stopping",
        };
        let bye = socket.send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })));
        let _ = tokio::time::timeout(CLOSE_WAIT, bye).await;
    }
    code
}

#[cfg(test)]
mod tests;
