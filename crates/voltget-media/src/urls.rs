// SPDX-License-Identifier: AGPL-3.0-only
//! URL resolution under the crate's safety policy.
//!
//! Every URL that leaves this crate went through [`resolve`] or [`check`].
//! Scheme, credentials, fragment and length are enforced here; whether a host
//! is on a local network is decided later by the HTTP client, which sees the
//! actual addresses.

use url::Url;

use crate::error::{malformed, redact, redact_url, MediaError};
use crate::limits::Limits;

fn unsafe_url(url: &Url, reason: &'static str) -> MediaError {
    MediaError::UnsafeUrl {
        origin: redact_url(url),
        reason,
    }
}

/// Checks an absolute URL against the policy.
pub(crate) fn check(url: &Url, limits: &Limits) -> Result<(), MediaError> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(unsafe_url(url, "only http and https are allowed"));
    }
    // Credentials in a manifest would be sent to whatever host it names, and a
    // fragment is never sent to a server at all: both signal hostile intent or
    // confusion, and neither has a legitimate use in a segment URL.
    if !url.username().is_empty() || url.password().is_some() {
        return Err(unsafe_url(url, "credentials in URL"));
    }
    if url.fragment().is_some() {
        return Err(unsafe_url(url, "fragment in URL"));
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(unsafe_url(url, "missing host"));
    }
    if url.as_str().len() > limits.max_url_len {
        return Err(unsafe_url(url, "URL too long"));
    }
    Ok(())
}

/// Resolves `reference` against `base` and applies the policy to the result.
pub(crate) fn resolve(base: &Url, reference: &str, limits: &Limits) -> Result<Url, MediaError> {
    let reference = reference.trim();
    if reference.is_empty() {
        return Err(malformed("empty URI"));
    }
    if reference.len() > limits.max_url_len {
        // Do not bother parsing something this large just to name it.
        let origin = if reference.contains("://") {
            redact(reference)
        } else {
            redact_url(base)
        };
        return Err(MediaError::UnsafeUrl {
            origin,
            reason: "URL too long",
        });
    }
    let url = base.join(reference).map_err(|_| MediaError::UnsafeUrl {
        origin: redact_url(base),
        reason: "reference is not a valid URL",
    })?;
    check(&url, limits)?;
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://cdn.example.com/v/master.m3u8?sig=abc").expect("static URL")
    }

    fn reason(r: Result<Url, MediaError>) -> &'static str {
        match r {
            Err(MediaError::UnsafeUrl { reason, .. }) => reason,
            other => panic!("expected UnsafeUrl, got {other:?}"),
        }
    }

    #[test]
    fn resolves_relative_and_absolute() {
        let l = Limits::default();
        assert_eq!(
            resolve(&base(), "low/index.m3u8", &l).map(String::from),
            Ok("https://cdn.example.com/v/low/index.m3u8".to_owned())
        );
        assert_eq!(
            resolve(&base(), "http://other.example/x.ts", &l).map(String::from),
            Ok("http://other.example/x.ts".to_owned())
        );
        assert_eq!(resolve(&base(), "  ", &l), Err(malformed("empty URI")));
    }

    #[test]
    fn rejects_policy_violations() {
        let l = Limits::default();
        let scheme = "only http and https are allowed";
        assert_eq!(reason(resolve(&base(), "javascript:alert(1)", &l)), scheme);
        assert_eq!(
            reason(resolve(&base(), "file:///C:/Windows/win.ini", &l)),
            scheme
        );
        assert_eq!(reason(resolve(&base(), "data:text/plain,hi", &l)), scheme);
        assert_eq!(reason(resolve(&base(), "ftp://h.example/x", &l)), scheme);
        assert_eq!(
            reason(resolve(&base(), "https://u:p@evil.example/x", &l)),
            "credentials in URL"
        );
        assert_eq!(
            reason(resolve(&base(), "https://u@evil.example/x", &l)),
            "credentials in URL"
        );
        assert_eq!(
            reason(resolve(&base(), "seg.ts#t=1", &l)),
            "fragment in URL"
        );
        let long = format!("seg{}.ts", "a".repeat(9000));
        assert_eq!(reason(resolve(&base(), &long, &l)), "URL too long");
    }

    #[test]
    fn length_is_also_checked_after_resolution() {
        let l = Limits {
            max_url_len: 60,
            ..Limits::default()
        };
        // The reference itself fits; the resolved URL does not.
        let r = resolve(&base(), "abcdefghijklmnopqrstuvwxyz0123456789.ts", &l);
        assert_eq!(reason(r), "URL too long");
    }

    #[test]
    fn inherited_credentials_on_base_are_rejected() {
        let l = Limits::default();
        let b = Url::parse("https://u:p@cdn.example.com/a.m3u8").expect("static URL");
        assert_eq!(reason(resolve(&b, "seg.ts", &l)), "credentials in URL");
    }
}
