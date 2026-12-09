//! One Studio scene joined to one Flok pane: the room on this thread, the
//! link on its own, and the queue between them.

use std::collections::VecDeque;
use std::time::Instant;

use super::link::{Down, Link, Up};
use super::room::{ByteEdit, EvalMessage, PaneWish, Peer, Room};
use super::target::FlokTarget;

/// Where the connection stands.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CollabStatus {
    Connecting,
    Connected,
    Reconnecting(String),
}

/// What changed since the last poll.
#[derive(Debug)]
pub enum CollabEvent {
    Status(CollabStatus),
    /// The pane is bound; these edits replace the scene's text with it.
    Joined(Vec<ByteEdit>),
    /// Text other people typed.
    Edits(Vec<ByteEdit>),
    /// Someone came, left, or moved their caret.
    Peers,
    /// Someone evaluated this pane.
    Evaluated(EvalMessage),
}

pub struct CollabSession {
    pub target: FlokTarget,
    pub status: CollabStatus,
    room: Room,
    link: Link,
    /// Messages the link had no room for, sent first next time.
    waiting: VecDeque<Up>,
    eval_topic: String,
}

impl CollabSession {
    /// Join `target` as `name`.
    pub fn connect(target: FlokTarget, name: String) -> std::io::Result<Self> {
        let eval_topic = format!("session:{}:target:{}:eval", target.room, target.target);
        let link = Link::start(
            target.ws_url.clone(),
            target.pubsub_url.clone(),
            vec![eval_topic.clone()],
        )?;
        let room = Room::new(
            name,
            PaneWish {
                target: target.target.clone(),
                doc_id: target.doc_id.clone(),
            },
        );
        Ok(Self {
            target,
            status: CollabStatus::Connecting,
            room,
            link,
            waiting: VecDeque::new(),
            eval_topic,
        })
    }

    pub fn room(&self) -> &Room {
        &self.room
    }

    pub fn peers(&self) -> &[Peer] {
        self.room.peers()
    }

    pub fn is_joined(&self) -> bool {
        self.room.pane_id().is_some()
    }

    /// Take what the network brought.
    pub fn poll(&mut self) -> Vec<CollabEvent> {
        self.flush();
        let mut events = Vec::new();
        while let Some(down) = self.link.try_recv() {
            match down {
                Down::DocOpened => {
                    for frame in self.room.opening() {
                        self.send(Up::Doc(frame));
                    }
                    if self.room.pane_id().is_some() {
                        self.set_status(CollabStatus::Connected, &mut events);
                    }
                }
                Down::Doc(frame) => {
                    let received = self.room.receive(&frame);
                    for reply in received.replies {
                        self.send(Up::Doc(reply));
                    }
                    if received.bound {
                        self.set_status(CollabStatus::Connected, &mut events);
                        events.push(CollabEvent::Joined(received.edits));
                    } else if !received.edits.is_empty() {
                        events.push(CollabEvent::Edits(received.edits));
                    }
                    if received.peers_changed {
                        events.push(CollabEvent::Peers);
                    }
                }
                Down::DocClosed(reason) => {
                    self.set_status(CollabStatus::Reconnecting(reason), &mut events);
                }
                Down::Published {
                    topic,
                    message,
                    from_me,
                } => {
                    if from_me || topic != self.eval_topic {
                        continue;
                    }
                    let Ok(message) = serde_json::from_value::<EvalMessage>(message) else {
                        continue;
                    };
                    if Some(message.doc_id.as_str()) == self.room.pane_id() {
                        events.push(CollabEvent::Evaluated(message));
                    }
                }
            }
        }
        let (renewal, quiet) = self.room.tick(Instant::now());
        if let Some(frame) = renewal {
            self.send(Up::Doc(frame));
        }
        if quiet {
            events.push(CollabEvent::Peers);
        }
        events
    }

    /// The scene's text changed here.
    pub fn push_text(&mut self, text: &str) {
        if let Some(frame) = self.room.local_text(text) {
            self.send(Up::Doc(frame));
        }
    }

    /// The scene's caret moved here.
    pub fn push_caret(&mut self, anchor: usize, head: usize) {
        if let Some(frame) = self.room.local_caret(anchor, head) {
            self.send(Up::Doc(frame));
        }
    }

    /// Undo this Studio's own last edit. `None` when the pane is not bound.
    pub fn undo(&mut self) -> Option<Vec<ByteEdit>> {
        let (edits, frame) = self.room.undo()?;
        self.send_update(frame);
        Some(edits)
    }

    pub fn redo(&mut self) -> Option<Vec<ByteEdit>> {
        let (edits, frame) = self.room.redo()?;
        self.send_update(frame);
        Some(edits)
    }

    /// Ask everyone in the room to play `body`, as Flok's own Ctrl+Enter does.
    pub fn publish_evaluation(&mut self, body: &str) {
        let Some(message) = self.room.evaluation(body) else {
            return;
        };
        let Ok(message) = serde_json::to_value(message) else {
            return;
        };
        let topic = self.eval_topic.clone();
        self.send(Up::Publish { topic, message });
    }

    /// Leave the room.
    pub fn disconnect(mut self) {
        let farewell = self.room.leaving();
        self.link.close(farewell);
    }

    fn send_update(&mut self, frame: Vec<u8>) {
        if !frame.is_empty() {
            self.send(Up::Doc(frame));
        }
    }

    fn send(&mut self, message: Up) {
        if !self.waiting.is_empty() {
            self.waiting.push_back(message);
            self.flush();
            return;
        }
        if let Err(message) = self.link.send(message) {
            self.waiting.push_back(message);
        }
    }

    fn flush(&mut self) {
        while let Some(message) = self.waiting.pop_front() {
            if let Err(message) = self.link.send(message) {
                self.waiting.push_front(message);
                return;
            }
        }
    }

    fn set_status(&mut self, status: CollabStatus, events: &mut Vec<CollabEvent>) {
        if self.status != status {
            self.status = status.clone();
            events.push(CollabEvent::Status(status));
        }
    }
}
