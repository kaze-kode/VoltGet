// SPDX-License-Identifier: AGPL-3.0-only
//! BitTorrent transfers for VoltGet.
//!
//! This crate is the whole of VoltGet's torrent knowledge: reading what the
//! user gave us ([`MagnetLink`], [`TorrentInfo`]), refusing what a torrent
//! may not do to the file system ([`safety`], the engine's rules for any
//! untrusted name), and driving the engine that
//! actually talks to peers ([`engine`]).
//!
//! It deliberately stops there. It knows nothing about jobs, queues,
//! categories, the scheduler or the desktop: the Core drives it exactly as it
//! drives the HTTP engine and the media job, and everything a torrent has in
//! common with those lives in the Core, not here.
//!
//! **The engine** is [libtorrent](https://libtorrent.org) 2.1 (BSD-3-Clause),
//! driven through VoltGet's narrow C shim (`voltget-torrent-lt`). It speaks
//! BitTorrent v1 and v2, verifies every piece against the torrent's hashes,
//! and can spread one torrent's peers over several adapters. VoltGet keeps
//! ownership of everything the user sees: identity, persistence, queueing,
//! limits and lifecycle are the Core's, not the engine's. Everything a user or
//! a peer hands VoltGet is read by VoltGet's own reader ([`bencode`],
//! [`input`]) before the engine sees it.

pub mod bencode;
pub mod create;
pub mod engine;
pub mod input;
pub mod ipfilter;
pub mod resume;
pub mod share;
pub mod strict;

/// Where a torrent's files are allowed to land.
///
/// The rules are [`voltget_core::paths`]: torrents, archives and debrid file
/// lists are all names chosen by somebody else, and they get the same answer.
pub use voltget_core::paths as safety;
#[cfg(feature = "test-support")]
pub mod testing;

pub use engine::{PeerSnapshot, TorrentEngine, TorrentEngineConfig, TorrentHandleId, TorrentSnapshot, TorrentPhase};
pub use input::{InfoHash, InfoHashes, MagnetLink, TorrentFile, TorrentInfo, is_magnet};

/// Everything that can go wrong with a torrent, in the user's terms.
///
/// Each variant is a sentence the desktop can show as it is; the Core maps
/// them to its own error kinds so a torrent failure reaches the user through
/// the same path as any other.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TorrentError {
    #[error("{0}")]
    InvalidMagnet(String),
    #[error("this .torrent file could not be read: {0}")]
    InvalidTorrentFile(String),
    #[error("{0}")]
    UnsafePath(String),
    #[error("no peer answered with this torrent's details")]
    MetadataTimeout,
    #[error("the torrent engine could not start: {0}")]
    EngineStart(String),
    #[error("{0}")]
    Engine(String),
    #[error("this torrent is already in VoltGet")]
    AlreadyAdded,
    /// Through a proxy, nothing is left to find peers by that stays inside
    /// it; the torrent is refused rather than leaked around the proxy.
    #[error("{0}")]
    NoSafeDiscovery(String),
    /// With Multi-WAN, nothing is left to find peers by: that session uses no
    /// DHT, LSD or port mapping (engine contract), and the torrent names no
    /// tracker, web seed or peer. Refused at once rather than after the
    /// metadata timeout.
    #[error("{0}")]
    NoMultiWanDiscovery(String),
    /// The caller asked for this to stop — the user paused it, cancelled it,
    /// or closed VoltGet. Not a failure, and never shown as one.
    #[error("stopped")]
    Cancelled,
}

pub type TorrentResult<T> = Result<T, TorrentError>;
