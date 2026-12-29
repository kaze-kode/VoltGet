// SPDX-License-Identifier: AGPL-3.0-only
//! libtorrent, for Torrent Multi-WAN.
//!
//! VoltGet's torrents run on librqbit, which on Windows cannot bind a socket to
//! an adapter, so a torrent uses whatever route Windows picks (and waits when
//! that route is excluded). libtorrent can spread one torrent's peer
//! connections over several local adapters: `outgoing_interfaces` hands new
//! connections out in turn over the listed addresses (a name listed twice gets
//! twice the share), and trackers are announced from each listen address.
//! Measured on loopback in MP3 Phase G3 (VoltGet-experiment-results/33-…/G3-DECISION.md).
//!
//! What this crate keeps true, from those measurements:
//! * the outgoing list is never empty — an empty one lets Windows choose;
//! * an address taken off the list stops carrying traffic at once: libtorrent
//!   keeps existing connections when the list changes, so every torrent
//!   reconnects ([`LtSession::set_interfaces`] with `reconnect`);
//! * a torrent is not "done" until what it wrote is on disk
//!   ([`LtSession::flush`]): libtorrent can report a finished torrent before its
//!   last blocks reach the file.
//!
//! The crate compiles to almost nothing without the `native` feature;
//! [`available`] says which build this is.

/// Whether this build carries libtorrent.
pub const fn available() -> bool {
    cfg!(feature = "native")
}

pub mod scheduler;

#[cfg(feature = "native")]
pub mod multiwan;
#[cfg(feature = "native")]
mod session;
#[cfg(feature = "native")]
pub use session::*;

/// What can go wrong talking to libtorrent.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LtError {
    #[error("libtorrent could not start: {0}")]
    Start(String),
    #[error("libtorrent refused the torrent: {0}")]
    Add(String),
    #[error("no such torrent in the libtorrent session")]
    NoSuchTorrent,
    #[error("an adapter list must name at least one address")]
    NoInterfaces,
    #[error("the torrent's details are not known yet")]
    NoMetadata,
    #[error("libtorrent did not answer in time")]
    Timeout,
    #[error("libtorrent failed: {0}")]
    Failed(String),
    /// libtorrent would write a file of the torrent somewhere other than the
    /// caller expects (`LtAdd::expect_names`); the torrent was not added.
    #[error("{0}")]
    NamesDiffer(String),
}
