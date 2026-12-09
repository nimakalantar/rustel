//! Live Flok (`flok.cc`) rooms: shared text, the people in it, and the
//! evaluations they send.

mod client;
pub mod diff;
mod link;
mod room;
mod target;

pub use client::{CollabEvent, CollabSession, CollabStatus};
pub use room::{ByteEdit, EvalMessage, Peer};
pub use target::{FlokTarget, parse_flok_target};
