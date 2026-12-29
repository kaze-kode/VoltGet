// SPDX-License-Identifier: AGPL-3.0-only
//! Resource identity: proving that every ranged request is fetching the same
//! bytes of the same version of the same file.
//!
//! Multi-connection downloading is only safe if all the connections are reading
//! one immutable representation. If the origin swaps the file mid-download — a
//! nightly build being republished, a CDN edge serving a newer object — then
//! concatenating ranges produces a file that never existed, passes no checksum,
//! and gives no error. The 2.0.0 engine accepted a resume when URL, size and
//! chunk size matched, which are all preserved across exactly that kind of swap.
//!
//! The defence is a validator captured at probe time and re-checked on every
//! response.
//!
//! # Strong vs weak validators
//!
//! RFC 9110 §8.8.1 defines weak ETags (`W/"..."`) as comparing equal for
//! representations that are *semantically* equivalent but may differ byte for
//! byte. That is exactly the wrong guarantee for range assembly. Weak ETags are
//! therefore recorded for diagnostics but never used to authorise resuming or
//! to populate `If-Range`.

use serde::{Deserialize, Serialize};

use crate::scheduler::ByteRange;
use crate::{Error, Result};

/// An HTTP entity validator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Validator {
    /// `ETag: "abc"` — safe for range assembly.
    Strong(String),
    /// `ETag: W/"abc"` — must not authorise range assembly.
    Weak(String),
    /// `Last-Modified` only. Second-granularity, so weaker than a strong ETag,
    /// but still catches the common republish case.
    LastModified(String),
    /// Nothing usable was offered.
    None,
}

impl Validator {
    /// Parse from response headers.
    pub fn from_headers(etag: Option<&str>, last_modified: Option<&str>) -> Self {
        if let Some(raw) = etag.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(rest) = raw.strip_prefix("W/").or_else(|| raw.strip_prefix("w/")) {
                return Validator::Weak(rest.trim().to_string());
            }
            return Validator::Strong(raw.to_string());
        }
        if let Some(lm) = last_modified.map(str::trim).filter(|s| !s.is_empty()) {
            return Validator::LastModified(lm.to_string());
        }
        Validator::None
    }

    /// Whether this validator may be used in `If-Range` and to authorise resume.
    pub fn is_strong(&self) -> bool {
        matches!(self, Validator::Strong(_))
    }

    /// The value to send in `If-Range`, if any.
    ///
    /// Only strong validators qualify. `Last-Modified` is technically allowed by
    /// RFC 9110 when the origin is known to be careful, but we cannot know that,
    /// and a wrong answer here is silent corruption.
    pub fn if_range_value(&self) -> Option<&str> {
        match self {
            Validator::Strong(v) => Some(v),
            _ => None,
        }
    }

    /// Why `observed` proves this is no longer the same resource, if it does.
    ///
    /// Asymmetric on purpose. A validator that is *absent* from a response
    /// proves nothing — origins routinely send an `ETag` on the probe and omit
    /// it on subsequent `206`s, and failing those downloads would be a
    /// regression for a large share of real servers. A validator that is
    /// *present and different* is positive evidence, and the only kind we act
    /// on.
    ///
    /// Weak tags count here even though they may not authorise `If-Range`.
    /// The two questions are different: "may I assemble ranges on this
    /// evidence" (no) versus "does this evidence contradict what I recorded"
    /// (yes, a weak tag that changed still means the resource changed).
    pub fn contradicted_by(&self, observed: &Validator) -> Option<String> {
        match (self, observed) {
            // No evidence either side: nothing is proven.
            (_, Validator::None) | (Validator::None, _) => None,

            (Validator::Strong(a), Validator::Strong(b))
            | (Validator::Weak(a), Validator::Weak(b)) => (a != b).then(|| {
                format!("the resource's ETag changed from {a} to {b} while downloading")
            }),

            (Validator::LastModified(a), Validator::LastModified(b)) => (a != b).then(|| {
                format!("the resource's Last-Modified changed from {a} to {b} while downloading")
            }),

            // The *kind* of validator changed. That usually means the origin
            // (or a CDN node in front of it) changed rather than the resource,
            // so there is no comparison to make and nothing is proven.
            _ => None,
        }
    }

    pub fn describe(&self) -> String {
        match self {
            Validator::Strong(v) => format!("strong etag {v}"),
            Validator::Weak(v) => format!("weak etag W/{v}"),
            Validator::LastModified(v) => format!("last-modified {v}"),
            Validator::None => "none".to_string(),
        }
    }
}

/// Everything we learned about a resource at probe time.
///
/// Persisted with the resume state and re-verified on every response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceIdentity {
    /// URL after following redirects — the one workers actually request.
    pub final_url: String,
    /// Total size in bytes.
    pub size: u64,
    pub validator: Validator,
    pub content_type: Option<String>,
    /// Whether the origin demonstrated working range support.
    pub range_capable: bool,
}

/// How strongly two identities agree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityCheck {
    /// Same resource, proven by a strong validator.
    Match,
    /// Consistent, but only on weaker evidence (size, or Last-Modified).
    ///
    /// Carries the reason so the UI and logs can be honest about the level of
    /// proof rather than implying certainty.
    Plausible(String),
    /// Definitely a different resource — do not mix bytes.
    Mismatch(String),
}

impl ResourceIdentity {
    /// Compare a freshly observed identity against this (recorded) one.
    pub fn check(&self, observed: &ResourceIdentity) -> IdentityCheck {
        // Size is the cheapest hard signal and catches most republishes.
        if self.size != observed.size {
            return IdentityCheck::Mismatch(format!(
                "size changed from {} to {} bytes",
                self.size, observed.size
            ));
        }

        match (&self.validator, &observed.validator) {
            (Validator::Strong(a), Validator::Strong(b)) => {
                if a == b {
                    IdentityCheck::Match
                } else {
                    IdentityCheck::Mismatch(format!("ETag changed from {a} to {b}"))
                }
            }
            (Validator::LastModified(a), Validator::LastModified(b)) => {
                if a == b {
                    IdentityCheck::Plausible(
                        "matched on Last-Modified; no strong ETag offered".into(),
                    )
                } else {
                    IdentityCheck::Mismatch(format!("Last-Modified changed from {a} to {b}"))
                }
            }
            (Validator::Weak(a), Validator::Weak(b)) if a == b => IdentityCheck::Plausible(
                "matched on a weak ETag, which does not guarantee byte equality".into(),
            ),
            (Validator::Weak(a), Validator::Weak(b)) => {
                IdentityCheck::Mismatch(format!("weak ETag changed from {a} to {b}"))
            }
            // The origin stopped offering (or started offering) a validator.
            // Size still matches, so this is not proof of change, but it is not
            // proof of sameness either.
            (a, b) => IdentityCheck::Plausible(format!(
                "validator changed from [{}] to [{}]; only size matches",
                a.describe(),
                b.describe()
            )),
        }
    }

    /// Fail unless the observed identity is safe to keep downloading against.
    ///
    /// `require_strong` is used when *resuming across a process restart*, where
    /// we have no live connection to vouch for continuity and the cost of being
    /// wrong is a corrupt file on disk.
    pub fn enforce(&self, observed: &ResourceIdentity, require_strong: bool) -> Result<()> {
        match self.check(observed) {
            IdentityCheck::Match => Ok(()),
            IdentityCheck::Plausible(why) => {
                if require_strong {
                    Err(Error::ResourceChanged(format!(
                        "cannot safely resume: {why}"
                    )))
                } else {
                    tracing::debug!(reason = %why, "resource identity accepted on weak evidence");
                    Ok(())
                }
            }
            IdentityCheck::Mismatch(why) => Err(Error::ResourceChanged(why)),
        }
    }
}

/// A parsed `Content-Range: bytes START-END/TOTAL` header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContentRange {
    pub range: ByteRange,
    pub total: u64,
}

/// Parse `Content-Range`.
///
/// Returns `None` for anything that is not a complete, well-formed byte range
/// with a known total. `bytes */1234` (unsatisfied) and unknown totals (`*`)
/// deliberately do not parse, because a worker cannot place such a response.
pub fn parse_content_range(value: &str) -> Option<ContentRange> {
    let rest = value.trim().strip_prefix("bytes")?.trim_start();
    let (span, total) = rest.split_once('/')?;
    let total: u64 = total.trim().parse().ok()?;
    let (start, end) = span.trim().split_once('-')?;
    let start: u64 = start.trim().parse().ok()?;
    let end_inclusive: u64 = end.trim().parse().ok()?;
    let range = ByteRange::from_inclusive(start, end_inclusive)?;
    // A range extending past the stated total is malformed.
    if range.end > total {
        return None;
    }
    Some(ContentRange { range, total })
}

/// Validate a 206 response against what we asked for.
///
/// Every one of these checks corresponds to a way a real origin or a
/// misbehaving intermediary can hand back bytes that do not belong where the
/// worker is about to write them.
pub fn validate_partial_response(
    asked: ByteRange,
    expected_total: u64,
    content_range: Option<&str>,
    content_length: Option<u64>,
) -> Result<ByteRange> {
    let Some(raw) = content_range else {
        // A 206 without Content-Range is unusable: we cannot know what we got.
        return Err(Error::ContentRangeMismatch {
            asked: asked.to_http_range().unwrap_or_default(),
            got: None,
        });
    };
    let Some(cr) = parse_content_range(raw) else {
        return Err(Error::ContentRangeMismatch {
            asked: asked.to_http_range().unwrap_or_default(),
            got: Some(raw.to_string()),
        });
    };

    // The file must not have changed size underneath us.
    if cr.total != expected_total {
        return Err(Error::ResourceChanged(format!(
            "Content-Range total is {} but the resource was {} bytes",
            cr.total, expected_total
        )));
    }

    // The response must start exactly where we asked. A server that "helpfully"
    // returns a different offset would have the worker write correct bytes to
    // the wrong place — the 2.0.0 engine accepted this.
    if cr.range.start != asked.start {
        return Err(Error::ContentRangeMismatch {
            asked: asked.to_http_range().unwrap_or_default(),
            got: Some(raw.to_string()),
        });
    }

    // A shorter response than requested is legal and normal (the origin may cap
    // range length). A *longer* one is not: it would overrun the lease.
    if cr.range.end > asked.end {
        return Err(Error::ContentRangeMismatch {
            asked: asked.to_http_range().unwrap_or_default(),
            got: Some(raw.to_string()),
        });
    }

    // Content-Length must agree with the range it claims to carry.
    if let Some(len) = content_length {
        if len != cr.range.len() {
            return Err(Error::ContentRangeMismatch {
                asked: asked.to_http_range().unwrap_or_default(),
                got: Some(format!("{raw} with Content-Length {len}")),
            });
        }
    }

    Ok(cr.range)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ident(size: u64, v: Validator) -> ResourceIdentity {
        ResourceIdentity {
            final_url: "https://example.com/f.bin".into(),
            size,
            validator: v,
            content_type: None,
            range_capable: true,
        }
    }

    #[test]
    fn weak_etag_is_never_used_for_if_range() {
        let w = Validator::from_headers(Some("W/\"abc\""), None);
        assert_eq!(w, Validator::Weak("\"abc\"".into()));
        assert!(!w.is_strong());
        assert_eq!(w.if_range_value(), None);

        let s = Validator::from_headers(Some("\"abc\""), None);
        assert!(s.is_strong());
        assert_eq!(s.if_range_value(), Some("\"abc\""));
    }

    #[test]
    fn a_validator_only_contradicts_when_it_is_present_and_different() {
        let strong = |v: &str| Validator::from_headers(Some(v), None);
        let lm = |v: &str| Validator::from_headers(None, Some(v));

        // Present and different: positive evidence the resource changed.
        assert!(strong("\"v1\"").contradicted_by(&strong("\"v2\"")).is_some());
        assert!(strong("W/\"v1\"").contradicted_by(&strong("W/\"v2\"")).is_some());
        assert!(lm("Wed, 21 Oct 2026 07:28:00 GMT")
            .contradicted_by(&lm("Thu, 22 Oct 2026 07:28:00 GMT"))
            .is_some());

        // Present and identical: no contradiction.
        assert!(strong("\"v1\"").contradicted_by(&strong("\"v1\"")).is_none());
        assert!(lm("Wed, 21 Oct 2026 07:28:00 GMT")
            .contradicted_by(&lm("Wed, 21 Oct 2026 07:28:00 GMT"))
            .is_none());

        // Absent proves nothing, in either direction. Origins routinely send an
        // ETag on the probe and omit it on the 206s that follow; reading that
        // as a change would fail a large share of perfectly good downloads.
        assert!(strong("\"v1\"").contradicted_by(&Validator::None).is_none());
        assert!(Validator::None.contradicted_by(&strong("\"v1\"")).is_none());

        // A different *kind* of validator is a different origin answering, not
        // a changed resource — there is no comparison to make.
        assert!(strong("\"v1\"")
            .contradicted_by(&lm("Wed, 21 Oct 2026 07:28:00 GMT"))
            .is_none());

        // A weak tag cannot authorise `If-Range`, but a weak tag that *moved*
        // still proves the resource moved. Those are separate questions.
        let weak = strong("W/\"v1\"");
        assert_eq!(weak.if_range_value(), None, "must never reach If-Range");
        assert!(weak.contradicted_by(&strong("W/\"v9\"")).is_some());
    }

    #[test]
    fn last_modified_is_a_fallback_validator_only() {
        let v = Validator::from_headers(None, Some("Wed, 21 Oct 2026 07:28:00 GMT"));
        assert!(matches!(v, Validator::LastModified(_)));
        assert!(!v.is_strong());
        assert_eq!(v.if_range_value(), None, "must not drive If-Range");
    }

    #[test]
    fn etag_wins_over_last_modified() {
        let v = Validator::from_headers(Some("\"x\""), Some("Wed, 21 Oct 2026 07:28:00 GMT"));
        assert_eq!(v, Validator::Strong("\"x\"".into()));
    }

    #[test]
    fn size_change_is_always_a_mismatch() {
        let a = ident(1000, Validator::Strong("\"x\"".into()));
        let b = ident(2000, Validator::Strong("\"x\"".into()));
        assert!(matches!(a.check(&b), IdentityCheck::Mismatch(_)));
    }

    #[test]
    fn etag_change_at_same_size_is_caught() {
        // The dangerous case: a republished file that happens to be the same
        // length. Size alone would pass; the ETag catches it.
        let a = ident(1000, Validator::Strong("\"v1\"".into()));
        let b = ident(1000, Validator::Strong("\"v2\"".into()));
        match a.check(&b) {
            IdentityCheck::Mismatch(why) => assert!(why.contains("ETag")),
            other => panic!("expected mismatch, got {other:?}"),
        }
    }

    #[test]
    fn matching_strong_etag_is_a_full_match() {
        let a = ident(1000, Validator::Strong("\"v1\"".into()));
        assert_eq!(a.check(&a.clone()), IdentityCheck::Match);
        assert!(a.enforce(&a.clone(), true).is_ok());
    }

    #[test]
    fn resume_across_restart_refuses_weak_evidence() {
        // Same size, no validator at all: might be the same file, might not.
        let a = ident(1000, Validator::None);
        let b = ident(1000, Validator::None);
        assert!(matches!(a.check(&b), IdentityCheck::Plausible(_)));
        // Live continuation tolerates it...
        assert!(a.enforce(&b, false).is_ok());
        // ...but a cold resume does not, because being wrong writes a corrupt
        // file with no way to notice.
        assert!(matches!(
            a.enforce(&b, true),
            Err(Error::ResourceChanged(_))
        ));
    }

    #[test]
    fn weak_etag_match_is_plausible_not_proven() {
        let a = ident(1000, Validator::Weak("\"w\"".into()));
        let b = ident(1000, Validator::Weak("\"w\"".into()));
        assert!(matches!(a.check(&b), IdentityCheck::Plausible(_)));
        assert!(a.enforce(&b, true).is_err(), "weak etag cannot authorise cold resume");
    }

    #[test]
    fn content_range_parsing() {
        let cr = parse_content_range("bytes 0-1023/4096").unwrap();
        assert_eq!(cr.range, ByteRange::new(0, 1024));
        assert_eq!(cr.total, 4096);

        // Single byte probe response.
        let cr = parse_content_range("bytes 0-0/12345").unwrap();
        assert_eq!(cr.range, ByteRange::new(0, 1));
        assert_eq!(cr.total, 12345);

        // Tolerate extra whitespace.
        assert!(parse_content_range("bytes  100-199 / 1000").is_some());
    }

    #[test]
    fn content_range_rejects_unusable_forms() {
        // Unknown total: a worker cannot size the file.
        assert!(parse_content_range("bytes 0-1023/*").is_none());
        // Unsatisfied-range form.
        assert!(parse_content_range("bytes */4096").is_none());
        // Wrong unit.
        assert!(parse_content_range("items 0-10/100").is_none());
        // Inverted.
        assert!(parse_content_range("bytes 100-50/1000").is_none());
        // Past the stated total.
        assert!(parse_content_range("bytes 0-5000/1000").is_none());
        assert!(parse_content_range("garbage").is_none());
    }

    #[test]
    fn accepts_a_well_formed_partial_response() {
        let got = validate_partial_response(
            ByteRange::new(0, 1024),
            4096,
            Some("bytes 0-1023/4096"),
            Some(1024),
        )
        .unwrap();
        assert_eq!(got, ByteRange::new(0, 1024));
    }

    #[test]
    fn accepts_a_short_but_correctly_placed_response() {
        // Origins may cap range length; starting at the right offset is what matters.
        let got = validate_partial_response(
            ByteRange::new(1024, 8192),
            65536,
            Some("bytes 1024-2047/65536"),
            Some(1024),
        )
        .unwrap();
        assert_eq!(got, ByteRange::new(1024, 2048));
    }

    #[test]
    fn rejects_response_at_the_wrong_offset() {
        // This is the 2.0.0 bug: a server returning a different start was
        // accepted and its bytes written at the offset we asked for.
        let err = validate_partial_response(
            ByteRange::new(1024, 2048),
            65536,
            Some("bytes 0-1023/65536"),
            Some(1024),
        )
        .unwrap_err();
        assert!(matches!(err, Error::ContentRangeMismatch { .. }));
    }

    #[test]
    fn rejects_response_longer_than_requested() {
        let err = validate_partial_response(
            ByteRange::new(0, 1024),
            65536,
            Some("bytes 0-4095/65536"),
            Some(4096),
        )
        .unwrap_err();
        assert!(matches!(err, Error::ContentRangeMismatch { .. }));
    }

    #[test]
    fn rejects_total_size_change() {
        let err = validate_partial_response(
            ByteRange::new(0, 1024),
            65536,
            Some("bytes 0-1023/99999"),
            Some(1024),
        )
        .unwrap_err();
        assert!(matches!(err, Error::ResourceChanged(_)));
    }

    #[test]
    fn rejects_content_length_disagreeing_with_content_range() {
        let err = validate_partial_response(
            ByteRange::new(0, 1024),
            65536,
            Some("bytes 0-1023/65536"),
            Some(512), // says 512 bytes but claims 1024
        )
        .unwrap_err();
        assert!(matches!(err, Error::ContentRangeMismatch { .. }));
    }

    #[test]
    fn rejects_206_without_content_range() {
        let err =
            validate_partial_response(ByteRange::new(0, 1024), 65536, None, Some(1024)).unwrap_err();
        assert!(matches!(
            err,
            Error::ContentRangeMismatch { got: None, .. }
        ));
    }
}
