//! Live Flok (`flok.cc`) collaborative editing over `y-websocket` and `yrs`.

mod client;
pub mod diff;
mod target;

#[cfg(test)]
mod tests;

pub use client::{CollabEvent, CollabPeer, CollabSession, CollabStatus};
pub use target::{
    DEFAULT_FLOK_HOST, DEFAULT_FLOK_TARGET, FlokTarget, ParseTargetError, parse_flok_target,
};
