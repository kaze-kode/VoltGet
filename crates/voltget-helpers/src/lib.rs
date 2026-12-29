// SPDX-License-Identifier: AGPL-3.0-only
//! Optional media helpers: FFmpeg, ffprobe and yt-dlp.
//!
//! VoltGet downloads with its own Rust Core. These helpers do only what that
//! cannot: FFmpeg combines or converts finished local files; yt-dlp reads a
//! video site's page and says where the streams are. Neither is ever given a
//! shell, `PATH`, or a string built from page content.
//!
//! * [`resolve`] — where a helper may come from ([`HelperSource`]) and whether
//!   the binary found there is an approved build (pinned SHA-256 and the
//!   version it reports). How the shipped product obtains helpers (first-use
//!   download, installer, bundle) is a packaging decision; only the source
//!   changes, not the media engine.
//! * [`process`] — runs an approved helper with an argument array, a minimal
//!   environment, capped output, a timeout and cancellation, inside a Windows
//!   job object (on Linux, its own process group) so no helper process (or
//!   child of one) outlives its job.
//! * [`ffmpeg`] — stream-copy muxing, MP3 encoding, ffprobe validation.
//! * [`ytdlp`] — structured extraction (`-J`), bounded and validated, and
//!   format selection for a quality.
//! * [`proxy`] — a per-job, authenticated loopback proxy yt-dlp's own requests
//!   go through, which refuses local destinations after DNS resolution.

pub mod evidence;
pub mod ffmpeg;
pub mod process;
pub mod proxy;
pub mod resolve;
pub mod ytdlp;
mod ytdlp_files;

pub use process::{RunError, RunOptions, RunOutput, StdinSecret};
pub use resolve::{ApprovedBuild, HelperBinary, HelperError, HelperKind, HelperSource, HelperTarget, Helpers};
