//! The network side of a Flok room: one thread that holds the document
//! socket and the evaluation socket, and passes their messages to and from
//! the interface over bounded channels. It knows the framing, not the
//! document.

use std::io::ErrorKind;
use std::net::TcpStream;
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, TrySendError, sync_channel};
use std::thread::{self, JoinHandle};

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message as Frame, WebSocket};

/// Room for typing bursts and a slow frame, without unbounded growth.
const CAPACITY: usize = 256;
/// How long one read waits, so both sockets and the outbox stay responsive.
const POLL: Duration = Duration::from_millis(10);
/// The Yjs client's backoff: 100 ms doubling, at most 2.5 s.
const FIRST_RETRY: Duration = Duration::from_millis(100);
const LAST_RETRY: Duration = Duration::from_millis(2500);
/// A socket that has said nothing for this long is gone. The server pings
/// every 30 s.
const SILENT_LIMIT: Duration = Duration::from_secs(45);

type Socket = WebSocket<MaybeTlsStream<TcpStream>>;

/// To the network.
pub enum Up {
    /// A document frame. Dropped while the socket is down: the next
    /// connection resyncs the whole document anyway.
    Doc(Vec<u8>),
    /// An evaluation for the room, `{topic, msg}`.
    Publish { topic: String, message: Value },
    /// Say goodbye with this frame, then close.
    Leave(Option<Vec<u8>>),
}

/// From the network.
pub enum Down {
    /// The document socket is open: the room owes its opening frames.
    DocOpened,
    Doc(Vec<u8>),
    /// The document socket dropped; it is retried.
    DocClosed(String),
    /// A message on a subscribed topic.
    Published {
        topic: String,
        message: Value,
        from_me: bool,
    },
}

pub struct Link {
    up: SyncSender<Up>,
    down: Receiver<Down>,
    worker: Option<JoinHandle<()>>,
}

impl Link {
    /// Start the thread. `topics` are subscribed on every evaluation
    /// connection.
    pub fn start(
        doc_url: String,
        pubsub_url: Option<String>,
        topics: Vec<String>,
    ) -> std::io::Result<Self> {
        let (up, outbox) = sync_channel(CAPACITY);
        let (inbox, down) = sync_channel(CAPACITY);
        let worker = thread::Builder::new()
            .name("studio-flok".into())
            .spawn(move || run(&doc_url, pubsub_url.as_deref(), &topics, &outbox, &inbox))?;
        Ok(Self {
            up,
            down,
            worker: Some(worker),
        })
    }

    /// Queue a message. A full queue hands it back to retry next frame.
    pub fn send(&self, message: Up) -> Result<(), Up> {
        match self.up.try_send(message) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(message)) => Err(message),
            // The thread is gone; nothing will carry it.
            Err(TrySendError::Disconnected(_)) => Ok(()),
        }
    }

    pub fn try_recv(&self) -> Option<Down> {
        self.down.try_recv().ok()
    }

    /// Say goodbye. The thread closes the sockets and ends on its own; it
    /// is not waited for, because a connect in progress can take as long
    /// as the network does.
    pub fn close(&mut self, farewell: Option<Vec<u8>>) {
        if self.worker.take().is_some() {
            let _ = self.up.try_send(Up::Leave(farewell));
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.close(None);
    }
}

struct Channel {
    url: String,
    socket: Option<Socket>,
    retry_at: Instant,
    failures: u32,
    heard: Instant,
}

impl Channel {
    fn new(url: String) -> Self {
        let now = Instant::now();
        Self {
            url,
            socket: None,
            retry_at: now,
            failures: 0,
            heard: now,
        }
    }

    /// Connect when the backoff allows. True when this call opened it.
    fn connect(&mut self) -> bool {
        if self.socket.is_some() || Instant::now() < self.retry_at {
            return false;
        }
        match tungstenite::connect(self.url.as_str()) {
            Ok((mut socket, _)) => {
                set_read_timeout(socket.get_mut(), POLL);
                self.socket = Some(socket);
                self.failures = 0;
                self.heard = Instant::now();
                true
            }
            Err(_) => {
                self.drop_socket();
                false
            }
        }
    }

    fn drop_socket(&mut self) {
        self.socket = None;
        self.failures = self.failures.saturating_add(1);
        let backoff = FIRST_RETRY
            .saturating_mul(1 << self.failures.min(5))
            .min(LAST_RETRY);
        self.retry_at = Instant::now() + backoff;
    }

    fn send(&mut self, frame: Frame) {
        if let Some(socket) = self.socket.as_mut()
            && socket.send(frame).is_err()
        {
            self.drop_socket();
        }
    }

    /// One read. `Err` means the socket dropped.
    fn read(&mut self) -> Result<Option<Frame>, String> {
        let Some(socket) = self.socket.as_mut() else {
            return Ok(None);
        };
        let result = socket.read();
        // A pong the library queued goes out now.
        let _ = socket.flush();
        match result {
            Ok(Frame::Close(_)) => Err("closed by the server".into()),
            Ok(frame) => {
                self.heard = Instant::now();
                Ok(Some(frame))
            }
            Err(tungstenite::Error::Io(error))
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                if self.heard.elapsed() > SILENT_LIMIT {
                    Err("no answer for 45 s".into())
                } else {
                    Ok(None)
                }
            }
            Err(error) => Err(error.to_string()),
        }
    }
}

fn run(
    doc_url: &str,
    pubsub_url: Option<&str>,
    topics: &[String],
    outbox: &Receiver<Up>,
    inbox: &SyncSender<Down>,
) {
    let mut doc = Channel::new(doc_url.to_owned());
    let mut pubsub = pubsub_url.map(|url| Channel::new(url.to_owned()));
    loop {
        if doc.connect() && inbox.send(Down::DocOpened).is_err() {
            return;
        }
        if let Some(pubsub) = pubsub.as_mut()
            && pubsub.connect()
        {
            let state = json!({ "type": "state", "payload": { "topics": topics } });
            pubsub.send(Frame::Text(state.to_string().into()));
        }

        loop {
            match outbox.try_recv() {
                Ok(Up::Doc(frame)) => doc.send(Frame::Binary(frame.into())),
                Ok(Up::Publish { topic, message }) => {
                    if let Some(pubsub) = pubsub.as_mut() {
                        let publish = json!({ "type": "publish", "payload": { "topic": topic, "msg": message } });
                        pubsub.send(Frame::Text(publish.to_string().into()));
                    }
                }
                Ok(Up::Leave(farewell)) => {
                    if let Some(frame) = farewell {
                        doc.send(Frame::Binary(frame.into()));
                    }
                    close(&mut doc);
                    if let Some(pubsub) = pubsub.as_mut() {
                        close(pubsub);
                    }
                    return;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }

        let was_open = doc.socket.is_some();
        match doc.read() {
            Ok(Some(Frame::Binary(bytes))) => {
                // A full inbox waits here: the interface drains it every
                // frame, and a document frame must never be dropped.
                if inbox.send(Down::Doc(bytes.to_vec())).is_err() {
                    return;
                }
            }
            Ok(_) => {}
            Err(reason) => {
                doc.drop_socket();
                if was_open && inbox.send(Down::DocClosed(reason)).is_err() {
                    return;
                }
            }
        }

        if let Some(pubsub) = pubsub.as_mut() {
            match pubsub.read() {
                Ok(Some(Frame::Text(text))) => {
                    if let Some(down) = published(&text)
                        && inbox.send(down).is_err()
                    {
                        return;
                    }
                }
                Ok(_) => {}
                Err(_) => pubsub.drop_socket(),
            }
        }

        if doc.socket.is_none() && pubsub.as_ref().is_none_or(|p| p.socket.is_none()) {
            thread::sleep(POLL);
        }
    }
}

/// `{"type":"publish","payload":{"topic","message","publisher","fromMe"}}`.
fn published(text: &str) -> Option<Down> {
    let value: Value = serde_json::from_str(text).ok()?;
    if value.get("type")?.as_str()? != "publish" {
        return None;
    }
    let payload = value.get("payload")?;
    Some(Down::Published {
        topic: payload.get("topic")?.as_str()?.to_owned(),
        message: payload.get("message")?.clone(),
        from_me: payload
            .get("fromMe")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

fn close(channel: &mut Channel) {
    if let Some(socket) = channel.socket.as_mut() {
        let _ = socket.close(None);
        let _ = socket.flush();
    }
    channel.socket = None;
}

fn set_read_timeout(stream: &mut MaybeTlsStream<TcpStream>, timeout: Duration) {
    let tcp = match stream {
        MaybeTlsStream::Plain(tcp) => tcp,
        MaybeTlsStream::Rustls(tls) => &mut tls.sock,
        _ => return,
    };
    let _ = tcp.set_read_timeout(Some(timeout));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_publish_reads_its_topic_message_and_sender() {
        let text = r#"{"type":"publish","payload":{"topic":"session:jam:target:strudel:eval","message":{"docId":"1","body":"s(\"bd\")","user":"ana","mode":"web","from":0,"to":7},"publisher":"x","fromMe":false}}"#;
        let Some(Down::Published {
            topic,
            message,
            from_me,
        }) = published(text)
        else {
            panic!("a publish");
        };
        assert_eq!(topic, "session:jam:target:strudel:eval");
        assert_eq!(message["user"], "ana");
        assert!(!from_me);
        assert!(published(r#"{"type":"id","payload":{"id":"x"}}"#).is_none());
    }
}
