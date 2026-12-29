// SPDX-License-Identifier: AGPL-3.0-only
//! The one error type for the crate.
//!
//! Manifest URLs routinely carry signed, time-limited tokens in their query
//! strings. Errors end up in logs and bug reports, so no variant ever holds a
//! full URL: when a URL is the subject of an error only its scheme and host
//! are kept (see [`redact`]). Other messages never echo raw manifest text.

use thiserror::Error;
use url::Url;

/// Everything that can go wrong while parsing or planning a stream.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum MediaError {
    /// The manifest violates its format in a way we will not guess around.
    #[error("malformed manifest: {0}")]
    Malformed(String),
    /// A valid feature this crate deliberately does not handle, such as live
    /// streams, DRM or SAMPLE-AES. Producing output anyway would yield a file
    /// that cannot be played, so we refuse up front.
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// A [`Limits`](crate::Limits) bound was exceeded.
    #[error("manifest exceeds a safety limit: {0}")]
    TooLarge(String),
    /// A URL was not http(s), carried credentials or a fragment, was too long,
    /// or could not be parsed. `origin` is only `scheme://host`.
    #[error("unsafe URL {origin}: {reason}")]
    UnsafeUrl {
        /// Redacted form of the offending URL: scheme and host only.
        origin: String,
        /// Why it was rejected.
        reason: &'static str,
    },
    /// An audio-only download was requested but the stream has no track that
    /// is provably audio-only.
    #[error("the stream has no audio-only track")]
    NoAudioOnlyTrack,
    /// The manifest contains nothing that can be downloaded.
    #[error("the stream has no playable track")]
    NoTrack,
    /// The exact video the person chose is not in the manifest any more, or
    /// more than one entry could be it. Another one is never taken instead.
    #[error("the chosen quality is no longer offered by this stream; choose again")]
    ChoiceGone,
    /// Inputs handed to a planning function do not belong together.
    #[error("mismatched planning input: {0}")]
    MismatchedInput(&'static str),
    /// AES-128 decryption failed (bad length or padding, usually a wrong key).
    #[error("decryption failed: {0}")]
    Decrypt(&'static str),
}

impl MediaError {
    /// The stream is protected for a licensed player (DRM): a chosen track
    /// with `ContentProtection`, a FairPlay `skd:` key, a key system other
    /// than `identity`, or SAMPLE-AES. Not a fault of the stream or of the
    /// download, and nothing a retry or a helper changes.
    pub fn is_drm(&self) -> bool {
        let MediaError::Unsupported(what) = self else { return false };
        matches!(what.as_str(), "DRM-protected" | "FairPlay DRM key (skd:)" | "SAMPLE-AES" | "SAMPLE-AES-CTR") || what.starts_with("KEYFORMAT ")
    }

    /// The on-demand planners refused the stream because it is live (an HLS
    /// media playlist without `EXT-X-ENDLIST`, a dynamic MPD). A live stream
    /// is captured with [`crate::live`] instead.
    pub fn is_live(&self) -> bool {
        matches!(self, MediaError::Unsupported(what) if what == "live stream")
    }
}

pub(crate) fn malformed(msg: impl Into<String>) -> MediaError {
    MediaError::Malformed(msg.into())
}

pub(crate) fn too_large(msg: impl Into<String>) -> MediaError {
    MediaError::TooLarge(msg.into())
}

pub(crate) fn unsupported(msg: impl Into<String>) -> MediaError {
    MediaError::Unsupported(msg.into())
}

/// Reduces a URL (or URL-like string) to `scheme://host` for messages.
///
/// Anything that does not parse becomes `<invalid URL>`; overlong schemes or
/// hosts are elided rather than echoed.
pub fn redact(raw: &str) -> String {
    match Url::parse(raw) {
        Ok(url) => redact_url(&url),
        Err(_) => "<invalid URL>".to_owned(),
    }
}

pub(crate) fn redact_url(url: &Url) -> String {
    let scheme = url.scheme();
    let scheme = if scheme.len() <= 16 {
        scheme
    } else {
        "<scheme>"
    };
    match url.host_str() {
        Some(host) if host.len() <= 255 => format!("{scheme}://{host}"),
        Some(_) => format!("{scheme}://<host>"),
        None => format!("{scheme}:"),
    }
}

/// Returns `token` if it is short and plainly an identifier, else `fallback`.
/// Used when naming an unsupported value (a METHOD, KEYFORMAT, template
/// identifier) so that hostile input cannot smuggle URLs into messages.
pub(crate) fn safe_token<'a>(token: &'a str, fallback: &'a str) -> &'a str {
    let ok = !token.is_empty()
        && token.len() <= 64
        && token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':'));
    if ok {
        token
    } else {
        fallback
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_keeps_only_scheme_and_host() {
        assert_eq!(
            redact("https://user:pw@cdn.example.com:8443/a/b.m3u8?token=SECRET#frag"),
            "https://cdn.example.com"
        );
        assert_eq!(redact("javascript:alert(1)"), "javascript:");
        assert_eq!(redact("not a url ?token=SECRET"), "<invalid URL>");
    }

    #[test]
    fn safe_token_rejects_url_like_values() {
        assert_eq!(safe_token("SAMPLE-AES", "x"), "SAMPLE-AES");
        assert_eq!(safe_token("https://a/b?token=1", "x"), "x");
        assert_eq!(safe_token("", "x"), "x");
        assert_eq!(safe_token(&"A".repeat(65), "x"), "x");
    }
}
