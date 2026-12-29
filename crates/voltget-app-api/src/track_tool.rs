// SPDX-License-Identifier: AGPL-3.0-only
//! Combining finished tracks with what the system itself offers.
//!
//! On Windows and Linux an approved FFmpeg does this (`media_helpers`).
//! Android runs no program an app brings along after its installation, but has
//! a muxer of its own, which copies tracks into MP4, WebM or Ogg. The shell
//! hands it over as [`crate::CoreConfig::track_tool`]; the Core decides what
//! is copied, checks what came of it and publishes it, as with FFmpeg.
//!
//! Nothing here encodes: no MP3, and no file whose codecs the system's
//! containers do not hold.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use voltget_media::choices::{AudioCodec, VideoCodec};

pub use voltget_media::choices::Copier;

/// What a track of a file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrackSort {
    Video,
    Audio,
}

/// One track, read from its first sample to its last.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrackRead {
    pub sort: TrackSort,
    /// `h264`, `hevc`, `av1`, `vp9`, `vp8`, `aac`, `opus`, `vorbis`, … as
    /// FFmpeg names them; another codec by its own name.
    pub codec: String,
    pub samples: u64,
    /// From the first sample's time to the end of the last one.
    pub duration_ms: u64,
    #[serde(default)]
    pub height: Option<u32>,
}

impl TrackRead {
    pub(crate) fn video_codec(&self) -> VideoCodec {
        VideoCodec::from_codec(&self.codec)
    }
    pub(crate) fn audio_codec(&self) -> AudioCodec {
        AudioCodec::from_codec(&self.codec)
    }
}

/// A source of the output: files that follow one another, each starting its
/// clock anew.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyInput {
    pub files: Vec<PathBuf>,
    pub video: bool,
    pub audio: bool,
    /// How much later than the other input's first time this one's is, where
    /// the files themselves say (transport streams, whose clocks a reader
    /// sets to zero), in microseconds.
    #[serde(default)]
    pub lead_us: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyJob {
    pub inputs: Vec<CopyInput>,
    /// A new file.
    pub output: PathBuf,
    /// `mp4`, `m4a`, `webm` or `opus`: what [`Copier::container`] said.
    pub container: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TrackToolError {
    #[error("stopped")]
    Cancelled,
    /// A file could not be written, or there is no room.
    #[error("{0}")]
    Storage(String),
    #[error("{0}")]
    Failed(String),
}

/// The system's muxer. Every call blocks and runs on a thread of its own;
/// `cancel` is looked at between samples.
pub trait TrackTool: Send + Sync {
    /// What it writes.
    fn copier(&self) -> Copier;
    /// Read every sample of `file`.
    fn read(&self, file: &Path, cancel: &Arc<AtomicBool>) -> Result<Vec<TrackRead>, TrackToolError>;
    /// Copy every sample of the inputs into the output, unchanged; the answer
    /// is what was written.
    fn copy(&self, job: &CopyJob, cancel: &Arc<AtomicBool>) -> Result<Vec<TrackRead>, TrackToolError>;
}
