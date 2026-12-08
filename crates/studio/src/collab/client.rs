//! Background Flok (`y-websocket` + `yrs`) CRDT synchronization client.
//!
//! Runs on a dedicated `std::thread` communicating with Studio over bounded
//! channels so network I/O never blocks the UI or audio threads.

use std::io::ErrorKind;
use std::net::TcpStream;
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::json;
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message as WsMessage, WebSocket};
use yrs::sync::{Awareness, DefaultProtocol, Message as YMessage, Protocol, SyncMessage};
use yrs::updates::decoder::Decode;
use yrs::updates::encoder::Encode;
use yrs::{Doc, GetString, Map, OffsetKind, Options, ReadTxn, Text, Transact};

use super::diff::minimal_diff;
use super::target::FlokTarget;

/// Bounded channel capacities — plenty for interactive typing without unbounded growth.
const COMMAND_CAPACITY: usize = 64;
const EVENT_CAPACITY: usize = 128;

/// Socket read timeout so local edits and disconnects are processed promptly without spinning.
const IO_POLL_TIMEOUT: Duration = Duration::from_millis(25);
const PING_INTERVAL: Duration = Duration::from_secs(20);
const INITIAL_BACKOFF: Duration = Duration::from_millis(500);
const MAX_BACKOFF: Duration = Duration::from_secs(15);

/// Palette matching Flok's built-in awareness user colors.
const USER_COLORS: &[(&str, &str)] = &[
    ("#30bced", "#30bced33"),
    ("#6eeb83", "#6eeb8333"),
    ("#ffbc42", "#ffbc4233"),
    ("#ecd444", "#ecd44433"),
    ("#ee6352", "#ee635233"),
    ("#9ac2c9", "#9ac2c933"),
    ("#8acb88", "#8acb8833"),
    ("#1be7ff", "#1be7ff33"),
];

/// A remote peer advertised via Yjs awareness.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CollabPeer {
    pub client_id: u64,
    pub name: String,
    pub color: Option<String>,
}

/// High-level connection state for a Flok collaborative tab.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CollabStatus {
    Connecting,
    Connected {
        peers: Vec<CollabPeer>,
        doc_id: String,
    },
    Reconnecting {
        attempt: u32,
        reason: String,
    },
    Disconnected {
        reason: Option<String>,
    },
}

impl CollabStatus {
    pub fn peer_count(&self) -> usize {
        match self {
            Self::Connected { peers, .. } => peers.len(),
            _ => 0,
        }
    }

    pub fn is_connected(&self) -> bool {
        matches!(self, Self::Connected { .. })
    }
}

/// Events emitted by the background Flok worker toward Studio.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CollabEvent {
    Status(CollabStatus),
    RemoteText { text: String, doc_id: String },
}

enum CollabCommand {
    LocalEdit(String),
    Disconnect,
}

/// Live handle to one Flok collaborative session.
pub struct CollabSession {
    pub target: FlokTarget,
    pub status: CollabStatus,
    pub last_synced_text: String,
    commands: SyncSender<CollabCommand>,
    events: Receiver<CollabEvent>,
    worker: Option<JoinHandle<()>>,
}

impl CollabSession {
    /// Connect to `target` on a background thread using `username` in Flok awareness.
    pub fn connect(target: FlokTarget, username: String) -> std::io::Result<Self> {
        let (cmd_tx, cmd_rx) = sync_channel(COMMAND_CAPACITY);
        let (evt_tx, evt_rx) = sync_channel(EVENT_CAPACITY);
        let worker_target = target.clone();
        let worker = thread::Builder::new()
            .name(format!("studio-flok-{}", target.room))
            .spawn(move || run_worker(worker_target, username, cmd_rx, evt_tx))?;

        Ok(Self {
            target,
            status: CollabStatus::Connecting,
            last_synced_text: String::new(),
            commands: cmd_tx,
            events: evt_rx,
            worker: Some(worker),
        })
    }

    /// Push a local Studio buffer edit into the shared Yjs `Y.Text`.
    pub fn send_local_edit(&mut self, text: String) {
        if text == self.last_synced_text {
            return;
        }
        self.last_synced_text = text.clone();
        let _ = self.commands.try_send(CollabCommand::LocalEdit(text));
    }

    /// Drain all pending worker events without blocking.
    pub fn poll_events(&mut self) -> Vec<CollabEvent> {
        let mut out = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            match &event {
                CollabEvent::Status(status) => self.status = status.clone(),
                CollabEvent::RemoteText { text, .. } => self.last_synced_text = text.clone(),
            }
            out.push(event);
        }
        out
    }

    /// Gracefully disconnect and wait for the background worker thread to exit.
    pub fn disconnect(mut self) {
        self.shutdown();
    }

    fn shutdown(&mut self) {
        let _ = self.commands.try_send(CollabCommand::Disconnect);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for CollabSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run_worker(
    target: FlokTarget,
    username: String,
    commands: Receiver<CollabCommand>,
    events: SyncSender<CollabEvent>,
) {
    // Use UTF-16 offsets so `Text::insert` / `Text::remove_range` match browser Yjs 1:1.
    let options = Options {
        offset_kind: OffsetKind::Utf16,
        ..Options::default()
    };
    let doc = Doc::with_options(options);
    let client_id = doc.client_id();
    let mut awareness = Awareness::new(doc);

    let (color, color_light) = USER_COLORS[(client_id.get() as usize) % USER_COLORS.len()];
    let _ = awareness.set_local_state(json!({
        "user": {
            "name": username,
            "color": color,
            "colorLight": color_light,
        }
    }));

    let mut active_doc_id: Option<String> = target.doc_id.clone();
    let mut last_emitted_text: Option<String> = None;
    let mut pending_local_text: Option<String> = None;
    let mut attempt: u32 = 0;

    let _ = events.try_send(CollabEvent::Status(CollabStatus::Connecting));

    loop {
        // Check for disconnect before attempting connection.
        if drain_offline_commands(&commands, &mut pending_local_text) {
            let _ = events.try_send(CollabEvent::Status(CollabStatus::Disconnected {
                reason: None,
            }));
            return;
        }

        match tungstenite::connect(&target.ws_url) {
            Ok((mut ws, _response)) => {
                attempt = 0;
                configure_socket_timeout(ws.get_mut(), IO_POLL_TIMEOUT);

                if let Err(err) = send_initial_handshake(&mut ws, &awareness) {
                    attempt = attempt.saturating_add(1);
                    let reason = err.to_string();
                    let _ = events.try_send(CollabEvent::Status(CollabStatus::Reconnecting {
                        attempt,
                        reason,
                    }));
                    if sleep_with_cancel(backoff_for(attempt), &commands, &mut pending_local_text) {
                        return;
                    }
                    continue;
                }

                let disconnect_requested = run_connected_loop(
                    &mut ws,
                    &mut awareness,
                    &target,
                    &mut active_doc_id,
                    &mut last_emitted_text,
                    &mut pending_local_text,
                    &commands,
                    &events,
                );

                if disconnect_requested {
                    // Advertise removal of our awareness client before closing.
                    awareness.remove_state(client_id);
                    if let Ok(update) = awareness.update_with_clients([client_id]) {
                        let _ = send_y_message(&mut ws, &YMessage::Awareness(update));
                    }
                    let _ = ws.close(None);
                    let _ = events.try_send(CollabEvent::Status(CollabStatus::Disconnected {
                        reason: None,
                    }));
                    return;
                }

                attempt = attempt.saturating_add(1);
                let _ = events.try_send(CollabEvent::Status(CollabStatus::Reconnecting {
                    attempt,
                    reason: "connection closed".to_owned(),
                }));
                if sleep_with_cancel(backoff_for(attempt), &commands, &mut pending_local_text) {
                    return;
                }
            }
            Err(err) => {
                attempt = attempt.saturating_add(1);
                let _ = events.try_send(CollabEvent::Status(CollabStatus::Reconnecting {
                    attempt,
                    reason: err.to_string(),
                }));
                if sleep_with_cancel(backoff_for(attempt), &commands, &mut pending_local_text) {
                    return;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_connected_loop(
    ws: &mut WebSocket<MaybeTlsStream<TcpStream>>,
    awareness: &mut Awareness,
    target: &FlokTarget,
    active_doc_id: &mut Option<String>,
    last_emitted_text: &mut Option<String>,
    pending_local_text: &mut Option<String>,
    commands: &Receiver<CollabCommand>,
    events: &SyncSender<CollabEvent>,
) -> bool {
    let mut synced = false;
    let mut last_ping = Instant::now();
    let mut last_peers: Vec<CollabPeer> = Vec::new();

    loop {
        // 1. Drain local commands from Studio.
        loop {
            match commands.try_recv() {
                Ok(CollabCommand::Disconnect) => return true,
                Ok(CollabCommand::LocalEdit(text)) => {
                    *pending_local_text = Some(text);
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return true,
            }
        }

        // Flush any pending local edit once initial sync has bound the Flok pane.
        if synced && let Some(new_text) = pending_local_text.take() {
            let doc_id = ensure_active_doc(ws, awareness, target, active_doc_id);
            if let Some(update) = apply_local_text_edit(awareness.doc(), &doc_id, &new_text) {
                *last_emitted_text = Some(new_text);
                if send_y_message(ws, &YMessage::Sync(SyncMessage::Update(update))).is_err() {
                    return false;
                }
            }
        }

        // 2. Poll incoming WebSocket frames.
        match ws.read() {
            Ok(WsMessage::Binary(payload)) => {
                let Ok(message) = YMessage::decode_v1(&payload) else {
                    continue;
                };
                let was_sync_step2 = matches!(message, YMessage::Sync(SyncMessage::SyncStep2(_)));
                let response = DefaultProtocol.handle_message(awareness, message);
                if let Ok(Some(reply)) = response
                    && send_y_message(ws, &reply).is_err()
                {
                    return false;
                }

                if was_sync_step2 && !synced {
                    synced = true;
                    let doc_id = ensure_active_doc(ws, awareness, target, active_doc_id);
                    let peers = collect_remote_peers(awareness);
                    last_peers = peers.clone();
                    let _ = events.try_send(CollabEvent::Status(CollabStatus::Connected {
                        peers,
                        doc_id: doc_id.clone(),
                    }));
                    let text = read_doc_text(awareness.doc(), &doc_id);
                    *last_emitted_text = Some(text.clone());
                    let _ = events.try_send(CollabEvent::RemoteText { text, doc_id });
                } else if synced {
                    // Check if remote peer updated targets or text.
                    let doc_id = ensure_active_doc(ws, awareness, target, active_doc_id);
                    let text = read_doc_text(awareness.doc(), &doc_id);
                    if last_emitted_text.as_deref() != Some(text.as_str()) {
                        *last_emitted_text = Some(text.clone());
                        let _ = events.try_send(CollabEvent::RemoteText {
                            text,
                            doc_id: doc_id.clone(),
                        });
                    }
                    let peers = collect_remote_peers(awareness);
                    if peers != last_peers {
                        last_peers = peers.clone();
                        let _ = events.try_send(CollabEvent::Status(CollabStatus::Connected {
                            peers,
                            doc_id,
                        }));
                    }
                }
            }
            Ok(WsMessage::Ping(data)) => {
                if ws.send(WsMessage::Pong(data)).is_err() {
                    return false;
                }
            }
            Ok(WsMessage::Close(_)) => return false,
            Ok(_) => {}
            Err(tungstenite::Error::Io(ref err))
                if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => return false,
        }

        // 3. Keepalive ping.
        if last_ping.elapsed() >= PING_INTERVAL {
            last_ping = Instant::now();
            if ws.send(WsMessage::Ping(Vec::new().into())).is_err() {
                return false;
            }
        }
    }
}

fn send_initial_handshake(
    ws: &mut WebSocket<MaybeTlsStream<TcpStream>>,
    awareness: &Awareness,
) -> Result<(), tungstenite::Error> {
    let sv = awareness.doc().transact().state_vector();
    send_y_message(ws, &YMessage::Sync(SyncMessage::SyncStep1(sv)))?;
    if let Ok(update) = awareness.update() {
        send_y_message(ws, &YMessage::Awareness(update))?;
    }
    Ok(())
}

fn send_y_message(
    ws: &mut WebSocket<MaybeTlsStream<TcpStream>>,
    message: &YMessage,
) -> Result<(), tungstenite::Error> {
    let bytes = message.encode_v1();
    ws.send(WsMessage::Binary(bytes.into()))
}

/// Resolve which Flok pane document ID (`"1"`, `"2"`, ...) this client edits,
/// matching `munshkr/flok`'s `targets` map (`Y.Map<string>`) and `text:<id>`
/// (`Y.Text`) document layout.
fn ensure_active_doc(
    ws: &mut WebSocket<MaybeTlsStream<TcpStream>>,
    awareness: &Awareness,
    target: &FlokTarget,
    active_doc_id: &mut Option<String>,
) -> String {
    let doc = awareness.doc();
    let targets = doc.get_or_insert_map("targets");

    // 1. If we already bound a doc ID and it still exists (or was explicitly requested), keep it.
    if let Some(id) = active_doc_id.clone() {
        let txn = doc.transact();
        let existing_target = targets.get(&txn, &id).map(|v| v.to_string(&txn));
        drop(txn);
        if existing_target.is_some() {
            return id;
        }
        // Explicit doc ID not yet present in `targets`: register it as `target.target`.
        if target.doc_id.is_some() {
            let mut txn = doc.transact_mut();
            targets.insert(&mut txn, id.clone(), target.target.as_str());
            let update = txn.encode_update_v1();
            drop(txn);
            let _ = send_y_message(ws, &YMessage::Sync(SyncMessage::Update(update)));
            return id;
        }
    }

    // 2. Scan existing panes in `targets` for one matching `target.target` (default `"strudel"`).
    let (matching_id, existing_ids) = {
        let txn = doc.transact();
        let mut entries: Vec<(String, String)> = targets
            .iter(&txn)
            .map(|(k, v)| (k.to_owned(), v.to_string(&txn)))
            .collect();
        entries.sort_by(|a, b| numeric_key_cmp(&a.0, &b.0));
        let matching = entries
            .iter()
            .find(|(_, tgt)| tgt.eq_ignore_ascii_case(&target.target))
            .map(|(id, _)| id.clone());
        let ids: Vec<String> = entries.into_iter().map(|(id, _)| id).collect();
        (matching, ids)
    };

    if let Some(id) = matching_id {
        *active_doc_id = Some(id.clone());
        return id;
    }

    // 3. No `"strudel"` pane exists yet: pick `"1"` for an empty session or the next numeric slot.
    let next_num = existing_ids
        .iter()
        .filter_map(|id| id.parse::<usize>().ok())
        .max()
        .unwrap_or(0)
        + 1;
    let new_id = next_num.to_string();
    let mut txn = doc.transact_mut();
    targets.insert(&mut txn, new_id.clone(), target.target.as_str());
    let update = txn.encode_update_v1();
    drop(txn);
    let _ = send_y_message(ws, &YMessage::Sync(SyncMessage::Update(update)));

    *active_doc_id = Some(new_id.clone());
    new_id
}

fn numeric_key_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    match (a.parse::<usize>(), b.parse::<usize>()) {
        (Ok(na), Ok(nb)) => na.cmp(&nb),
        _ => a.cmp(b),
    }
}

fn read_doc_text(doc: &Doc, doc_id: &str) -> String {
    let key = format!("text:{doc_id}");
    let text = doc.get_or_insert_text(key);
    let txn = doc.transact();
    text.get_string(&txn)
}

fn apply_local_text_edit(doc: &Doc, doc_id: &str, new_text: &str) -> Option<Vec<u8>> {
    let key = format!("text:{doc_id}");
    let text = doc.get_or_insert_text(key);
    let current = {
        let txn = doc.transact();
        text.get_string(&txn)
    };
    let diff = minimal_diff(&current, new_text)?;
    let mut txn = doc.transact_mut();
    if diff.delete_utf16 > 0 {
        text.remove_range(&mut txn, diff.start_utf16, diff.delete_utf16);
    }
    if !diff.insert.is_empty() {
        text.insert(&mut txn, diff.start_utf16, diff.insert);
    }
    Some(txn.encode_update_v1())
}

fn collect_remote_peers(awareness: &Awareness) -> Vec<CollabPeer> {
    let local_id = awareness.client_id();
    let mut peers = Vec::new();
    for (client_id, state) in awareness.iter() {
        if client_id == local_id {
            continue;
        }
        let Some(raw) = state.data.as_deref() else {
            continue;
        };
        let parsed: serde_json::Value = serde_json::from_str(raw).unwrap_or_default();
        let user = parsed.get("user");
        let name = user
            .and_then(|u| u.get("name"))
            .and_then(|n| n.as_str())
            .filter(|n| !n.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("peer-{client_id}"));
        let color = user
            .and_then(|u| u.get("color"))
            .and_then(|c| c.as_str())
            .map(str::to_owned);
        peers.push(CollabPeer {
            client_id: client_id.get(),
            name,
            color,
        });
    }
    peers.sort_by_key(|peer| peer.client_id);
    peers
}

fn configure_socket_timeout(stream: &mut MaybeTlsStream<TcpStream>, timeout: Duration) {
    match stream {
        MaybeTlsStream::Plain(tcp) => {
            let _ = tcp.set_read_timeout(Some(timeout));
        }
        MaybeTlsStream::Rustls(tls) => {
            let _ = tls.sock.set_read_timeout(Some(timeout));
        }
        _ => {}
    }
}

fn backoff_for(attempt: u32) -> Duration {
    let shift = attempt.saturating_sub(1).min(5);
    INITIAL_BACKOFF
        .saturating_mul(1u32 << shift)
        .min(MAX_BACKOFF)
}

fn drain_offline_commands(
    commands: &Receiver<CollabCommand>,
    pending_local_text: &mut Option<String>,
) -> bool {
    loop {
        match commands.try_recv() {
            Ok(CollabCommand::Disconnect) | Err(TryRecvError::Disconnected) => return true,
            Ok(CollabCommand::LocalEdit(text)) => *pending_local_text = Some(text),
            Err(TryRecvError::Empty) => return false,
        }
    }
}

fn sleep_with_cancel(
    duration: Duration,
    commands: &Receiver<CollabCommand>,
    pending_local_text: &mut Option<String>,
) -> bool {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if drain_offline_commands(commands, pending_local_text) {
            return true;
        }
        let step = deadline
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(25));
        if !step.is_zero() {
            thread::sleep(step);
        }
    }
    false
}
