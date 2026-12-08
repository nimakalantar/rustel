//! Deterministic integration tests against a local in-process `y-websocket` + `yrs` server.

use std::io::ErrorKind;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tungstenite::{Message as WsMessage, WebSocket, accept};
use yrs::sync::{Awareness, DefaultProtocol, Message as YMessage, Protocol, SyncMessage};
use yrs::updates::decoder::Decode;
use yrs::updates::encoder::Encode;
use yrs::{Doc, Map, OffsetKind, Options, ReadTxn, Text, Transact};

use super::*;

struct MockFlokServer {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl MockFlokServer {
    fn start(initial_targets: Vec<(&str, &str)>, initial_texts: Vec<(&str, &str)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        listener.set_nonblocking(true).expect("nonblocking");

        let opts = Options {
            offset_kind: OffsetKind::Utf16,
            ..Options::default()
        };
        let doc = Doc::with_options(opts);
        {
            let targets = doc.get_or_insert_map("targets");
            let texts: Vec<_> = initial_texts
                .iter()
                .map(|(id, body)| (doc.get_or_insert_text(format!("text:{id}")), *body))
                .collect();
            let mut txn = doc.transact_mut();
            for (id, target) in initial_targets {
                targets.insert(&mut txn, id, target);
            }
            for (text, body) in texts {
                text.insert(&mut txn, 0, body);
            }
        }

        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);

        let join = thread::Builder::new()
            .name("mock-flok-server".into())
            .spawn(move || run_mock_server(listener, doc, stop_flag))
            .expect("spawn mock server");

        Self {
            addr,
            stop,
            join: Some(join),
        }
    }

    fn ws_url(&self, room: &str) -> String {
        format!("ws://{}/doc/{room}", self.addr)
    }
}

impl Drop for MockFlokServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

enum ClientPacket {
    Binary(usize, Vec<u8>),
    Closed(usize),
}

fn run_mock_server(listener: TcpListener, doc: Doc, stop: Arc<AtomicBool>) {
    let mut awareness = Awareness::new(doc);
    let (pkt_tx, pkt_rx): (Sender<ClientPacket>, Receiver<ClientPacket>) = mpsc::channel();
    let mut clients: Vec<(usize, Sender<Vec<u8>>)> = Vec::new();
    let mut next_id = 1usize;
    let mut reader_joins: Vec<JoinHandle<()>> = Vec::new();

    while !stop.load(Ordering::Relaxed) {
        // Accept any new WebSocket clients.
        while let Ok((stream, _)) = listener.accept() {
            stream.set_nonblocking(false).expect("blocking handshake");
            if let Ok(mut ws) = accept(stream) {
                let client_id = next_id;
                next_id += 1;
                let (out_tx, out_rx): (Sender<Vec<u8>>, Receiver<Vec<u8>>) = mpsc::channel();

                // Standard y-websocket server initiates SyncStep1 on connect.
                let sv = awareness.doc().transact().state_vector();
                let _ = out_tx.send(YMessage::Sync(SyncMessage::SyncStep1(sv)).encode_v1());
                if let Ok(update) = awareness.update() {
                    let _ = out_tx.send(YMessage::Awareness(update).encode_v1());
                }

                clients.push((client_id, out_tx));
                let tx = pkt_tx.clone();
                let stop_client = Arc::clone(&stop);
                let handle = thread::spawn(move || {
                    pump_mock_client(client_id, &mut ws, out_rx, tx, stop_client);
                });
                reader_joins.push(handle);
            }
        }

        // Process inbound Yjs messages and broadcast updates to peers.
        while let Ok(pkt) = pkt_rx.try_recv() {
            match pkt {
                ClientPacket::Closed(cid) => {
                    clients.retain(|(id, _)| *id != cid);
                }
                ClientPacket::Binary(sender_id, bytes) => {
                    let Ok(msg) = YMessage::decode_v1(&bytes) else {
                        continue;
                    };
                    let broadcast_raw = matches!(
                        msg,
                        YMessage::Sync(SyncMessage::Update(_)) | YMessage::Awareness(_)
                    );
                    if let Ok(Some(reply)) = DefaultProtocol.handle_message(&mut awareness, msg) {
                        let encoded = reply.encode_v1();
                        if let Some((_, tx)) = clients.iter().find(|(id, _)| *id == sender_id) {
                            let _ = tx.send(encoded);
                        }
                    }
                    if broadcast_raw {
                        for (id, tx) in &clients {
                            if *id != sender_id {
                                let _ = tx.send(bytes.clone());
                            }
                        }
                    }
                }
            }
        }

        thread::sleep(Duration::from_millis(5));
    }

    drop(clients);
    for join in reader_joins {
        let _ = join.join();
    }
}

fn pump_mock_client(
    client_id: usize,
    ws: &mut WebSocket<TcpStream>,
    outbound: Receiver<Vec<u8>>,
    inbound: Sender<ClientPacket>,
    stop: Arc<AtomicBool>,
) {
    let _ = ws
        .get_mut()
        .set_read_timeout(Some(Duration::from_millis(10)));
    while !stop.load(Ordering::Relaxed) {
        while let Ok(frame) = outbound.try_recv() {
            if ws.send(WsMessage::Binary(frame.into())).is_err() {
                let _ = inbound.send(ClientPacket::Closed(client_id));
                return;
            }
        }
        match ws.read() {
            Ok(WsMessage::Binary(data)) => {
                if inbound
                    .send(ClientPacket::Binary(client_id, data.to_vec()))
                    .is_err()
                {
                    return;
                }
            }
            Ok(WsMessage::Ping(data)) => {
                if ws.send(WsMessage::Pong(data)).is_err() {
                    let _ = inbound.send(ClientPacket::Closed(client_id));
                    return;
                }
            }
            Ok(WsMessage::Close(_)) => {
                let _ = inbound.send(ClientPacket::Closed(client_id));
                return;
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(ref err))
                if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => {
                let _ = inbound.send(ClientPacket::Closed(client_id));
                return;
            }
        }
    }
    let _ = ws.close(None);
}

fn wait_until<F>(timeout: Duration, mut cond: F) -> bool
where
    F: FnMut() -> bool,
{
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    false
}

#[test]
fn bidirectional_yjs_sync_and_peer_awareness_converge_between_two_clients() {
    let server = MockFlokServer::start(
        vec![("1", "hydra"), ("2", "strudel")],
        vec![("2", r#"$: s("bd sd")"#)],
    );
    let url = server.ws_url("jam-room");
    let target_a = parse_flok_target(&url).expect("parse ws url");
    let target_b = parse_flok_target(&url).expect("parse ws url");

    let mut peer_a = CollabSession::connect(target_a, "alice".into()).expect("connect alice");
    let mut peer_b = CollabSession::connect(target_b, "bob".into()).expect("connect bob");

    let mut text_a = String::new();
    let mut text_b = String::new();

    // Both clients should sync initial content from pane "2" (the strudel pane) and see each other.
    let synced = wait_until(Duration::from_secs(2), || {
        for ev in peer_a.poll_events() {
            if let CollabEvent::RemoteText { text, doc_id } = ev {
                assert_eq!(doc_id, "2");
                text_a = text;
            }
        }
        for ev in peer_b.poll_events() {
            if let CollabEvent::RemoteText { text, doc_id } = ev {
                assert_eq!(doc_id, "2");
                text_b = text;
            }
        }
        text_a == r#"$: s("bd sd")"#
            && text_b == r#"$: s("bd sd")"#
            && peer_a.status.peer_count() >= 1
            && peer_b.status.peer_count() >= 1
    });
    assert!(
        synced,
        "initial sync failed: a=({text_a:?}, {:?}), b=({text_b:?}, {:?})",
        peer_a.status, peer_b.status
    );

    // Peer A edits locally -> Peer B receives the exact updated Strudel score.
    let edited_by_a = r#"$: s("bd*4, ~ sd ~ sd").lpf(1200)"#.to_owned();
    peer_a.send_local_edit(edited_by_a.clone());

    let b_got_a = wait_until(Duration::from_secs(2), || {
        for ev in peer_b.poll_events() {
            if let CollabEvent::RemoteText { text, .. } = ev {
                text_b = text;
            }
        }
        text_b == edited_by_a
    });
    assert!(b_got_a, "peer B did not receive A's edit: got {text_b:?}");

    // Peer B replies with a Unicode-containing edit -> Peer A converges cleanly.
    let edited_by_b = "// 🎵 collab\n$: note(\"c3 e3 g3\").s(\"sawtooth\")".to_owned();
    peer_b.send_local_edit(edited_by_b.clone());

    let a_got_b = wait_until(Duration::from_secs(2), || {
        for ev in peer_a.poll_events() {
            if let CollabEvent::RemoteText { text, .. } = ev {
                text_a = text;
            }
        }
        text_a == edited_by_b
    });
    assert!(a_got_b, "peer A did not receive B's edit: got {text_a:?}");

    // Graceful disconnect removes peer B cleanly and joins both worker threads without hanging.
    peer_b.disconnect();
    let saw_peer_leave = wait_until(Duration::from_secs(2), || {
        let _ = peer_a.poll_events();
        peer_a.status.peer_count() == 0
    });
    assert!(
        saw_peer_leave,
        "peer A should see peer B leave: {:?}",
        peer_a.status
    );
    peer_a.disconnect();
}

#[test]
fn empty_flok_room_initializes_pane_1_as_strudel() {
    let server = MockFlokServer::start(vec![], vec![]);
    let target = parse_flok_target(&server.ws_url("fresh-room")).expect("parse ws url");
    let mut client = CollabSession::connect(target, "solo".into()).expect("connect");

    let connected = wait_until(Duration::from_secs(5), || {
        let _ = client.poll_events();
        matches!(
            &client.status,
            CollabStatus::Connected { doc_id, .. } if doc_id == "1"
        )
    });
    assert!(
        connected,
        "expected empty room to bind doc_id 1, got {:?}",
        client.status
    );
    client.disconnect();
}
