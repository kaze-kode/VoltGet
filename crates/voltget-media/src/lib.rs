// SPDX-License-Identifier: AGPL-3.0-only
//! Parsing and download planning for streamed media (HLS and DASH).
//!
//! This crate is pure and deterministic: no networking, no file I/O, no
//! processes. Another layer fetches manifests and bytes and writes files; this
//! one decides *what* to fetch. Every input is treated as hostile:
//!
//! - [`Limits`] bounds manifest size, line and element counts, XML depth,
//!   segment counts and total duration. Segment counts are computed
//!   arithmetically and checked before anything is allocated.
//! - Every URL is resolved and checked: http or https only, no credentials,
//!   no fragment, bounded length. Violations are [`MediaError::UnsafeUrl`].
//! - Errors never contain full URLs (query strings carry signed tokens); at
//!   most `scheme://host`.
//! - Things that would produce unplayable output (DRM, SAMPLE-AES,
//!   multi-period MPDs whose periods a stream copy cannot join) are refused,
//!   not skipped. Live streams are captured, not planned in one shot.
//!
//! # Flow
//!
//! HLS: [`hls::parse_playlist`] → for a master playlist
//! [`plan::select_hls`], fetch the chosen media playlists, parse them, then
//! [`plan::plan_hls_selected`]; for a media playlist [`plan::plan_hls`].
//! Encrypted segments are decrypted with [`hls::decrypt_aes128`].
//!
//! DASH: [`dash::parse_mpd`] → [`plan::plan_dash`].
//!
//! Live DASH: [`dash::parse_mpd_live`] reads a dynamic MPD at a given
//! moment, [`plan::plan_dash_live`] chooses the representations (refusing
//! DRM as the static planner does), and one [`live::DashLiveTracker`] per
//! track turns successive readings into a capture with an exact record.
//!
//! The resulting [`StreamPlan`] states whether muxing or transcoding is
//! needed; both require an external helper this crate does not provide.
//!
//! Before planning, [`probe::probe`] classifies a manifest (on demand or
//! live, clear, AES-128 or DRM with its key systems, tracks and languages)
//! and reports exactly what the planner would answer. A live or event HLS
//! media playlist is followed reload by reload with [`live::HlsLiveTracker`],
//! which hands out each new segment once and records gaps, restarts and why
//! the capture ended. Planning and capture never decrypt anything but plain
//! whole-segment AES-128 with the key the playlist names; DRM is detected
//! and refused.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod dash;
mod error;
pub mod hls;
mod iso8601;
mod limits;
pub mod live;
pub mod metalink;
pub mod mp3;
pub mod choices;
pub mod plan;
pub mod probe;
pub mod webvtt;
mod urls;
mod xml;

pub use error::{redact, MediaError};
pub use limits::Limits;
pub use plan::{
    ContainerHint, Encryption, Quality, Resource, StreamPlan, TrackKind, TrackPlan, TrackPreferences,
};
