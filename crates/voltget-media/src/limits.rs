// SPDX-License-Identifier: AGPL-3.0-only
//! Resource bounds applied while parsing hostile manifests.

use std::time::Duration;

/// Bounds enforced by every parser and planner in this crate.
///
/// Manifests come from arbitrary web pages. A few kilobytes of text can
/// describe billions of segments (a `SegmentTemplate` with a tiny duration,
/// a `SegmentTimeline` with a huge `r`) or nest XML deeply enough to exhaust
/// memory. Each bound turns such input into [`MediaError::TooLarge`] *before*
/// the expensive work happens, rather than after the process has run out of
/// memory. The defaults are far above anything a real VOD stream needs.
///
/// [`MediaError::TooLarge`]: crate::MediaError::TooLarge
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    /// Largest manifest accepted, checked before any parsing (8 MiB).
    pub max_manifest_bytes: usize,
    /// Most lines in an HLS playlist (1,000,000).
    pub max_lines: usize,
    /// Most HLS variants, or DASH video representations (200).
    pub max_variants: usize,
    /// Most HLS audio renditions, or DASH audio representations (200).
    pub max_renditions: usize,
    /// Most segments in a single track (100,000).
    pub max_segments_per_track: u64,
    /// Longest presentation accepted (24 hours).
    pub max_total_duration: Duration,
    /// Longest URL accepted, in bytes, before and after resolution (8192).
    pub max_url_len: usize,
    /// Most bytes of resolved URLs one HLS media playlist may hold across its
    /// segments, their keys and their init sections (128 MiB). Each segment
    /// carries its own resolved URL and copies of the key and `EXT-X-MAP`
    /// URLs in effect, so a short relative URI under a long base, or one long
    /// key URL ahead of many segments, would otherwise turn an 8 MiB playlist
    /// into gigabytes of strings (100,000 segments × 3 × 8 KiB). A 24-hour
    /// stream of 2-second segments with 300-byte URLs needs about 26 MiB.
    pub max_playlist_url_bytes: usize,
    /// Deepest XML element nesting (64). Real MPDs are about six levels deep.
    pub max_xml_depth: usize,
    /// Most XML elements in one MPD (500,000).
    pub max_xml_elements: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_manifest_bytes: 8 * 1024 * 1024,
            max_lines: 1_000_000,
            max_variants: 200,
            max_renditions: 200,
            max_segments_per_track: 100_000,
            max_total_duration: Duration::from_secs(24 * 60 * 60),
            max_url_len: 8192,
            max_playlist_url_bytes: 128 * 1024 * 1024,
            max_xml_depth: 64,
            max_xml_elements: 500_000,
        }
    }
}

impl Limits {
    pub(crate) fn max_total_duration_ns(&self) -> u128 {
        self.max_total_duration.as_nanos()
    }

    pub(crate) fn check_manifest_size(&self, len: usize) -> Result<(), crate::MediaError> {
        if len > self.max_manifest_bytes {
            return Err(crate::error::too_large(format!(
                "manifest is {len} bytes; the limit is {}",
                self.max_manifest_bytes
            )));
        }
        Ok(())
    }
}
