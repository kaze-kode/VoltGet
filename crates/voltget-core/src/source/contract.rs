// SPDX-License-Identifier: AGPL-3.0-only
//! **The Universal Resolver V3 contract.** What the session (lane A), the app
//! and its error codes, the browser bridge and extension, and the media
//! resolver may rely on, frozen at [`CONTRACT_VERSION`]. A change to anything
//! listed here is a contract change: `tests/resolver_corpus.rs` (`contract_*`)
//! uses every item the way a consumer does, so it fails to compile or to pass
//! when one breaks.
//!
//! # Public items
//!
//! | Item | Use |
//! |---|---|
//! | [`super::UniversalResolver`] | `new(canonical)` · `origin_page(Option<&str>)` · `file(name, size, other_addresses)` · `fallback(Option<Arc<dyn SourceResolver>>)` · `pages(bool)` · `browser(Option<BrowserEvidence>)` · `reads_pages()` · `can_refresh(failing)` · `hints()` · `resolve_through(client, ctx, Need, exclude) -> Result<Resolved, ResolveError>` · `transfer_context(&Resolved, &RequestContext) -> RequestContext`; also a [`super::SourceResolver`] (`provider() == "universal"`) |
//! | [`super::Need`] | `Certain` (nothing on disk: High only) · `Verifiable` (bytes on disk are compared first: Medium is enough) |
//! | [`super::Confidence`] | `Low < Medium < High`, `as_str()` |
//! | [`super::Resolved`] | `url` (memory-only) · `stage` (one of the `STAGE_*` below, or a fallback's `provider()`) · `confidence` · `expires_in: Option<Duration>`; `Debug` never shows `url` |
//! | [`super::ResolveError`] | below; `as_str`, `status`, `weight`, `is_transient`, `needs_browser`, `describe`; [`suggested_error_code`] |
//! | [`super::SourceResolver`], [`super::BoxFuture`], [`super::fetch_page`] | a specialised fallback (app-api `resolvers`) |
//! | [`super::verify_source`] → [`super::Verdict`] `Same{windows, bytes}` / `Different(why)` / `Unverifiable(why)`; [`super::sample_windows`], [`super::SAMPLE_WINDOW`], [`super::SAMPLES`] | same-file proof before a fresh link writes |
//! | [`super::verify_spread`] → [`super::Verdict`]; [`super::spread_windows`], [`super::SPREAD_SAMPLES`] (added after V3 froze, additive) | same-version proof before a validator-less segmented download takes its name (IDM-REA feature 1) |
//! | [`super::BrowserEvidence`], [`super::EvidenceMethod`], [`super::Relation`], [`super::evidence::Rejected`], [`super::evidence::MAX_LIFETIME`], [`super::evidence::ALLOWED_HEADERS`] | browser-assisted resolution |
//! | [`super::expiry::refresh_after`], [`super::expiry::refresh_due`], `MIN_LEAD`, `MAX_LEAD`, `UNTRUSTED_BELOW` | proactive refresh before expiry |
//! | [`super::classify`]: `SourceKind`, `SourceProfile`, `profile`, `is_page`, `is_json_answer`, `is_json_type`, `expects_json`, `leads_to_file`, `file_expected`, `is_signature_key`, `looks_temporary`, `expires_at`, `expires_in` | capabilities read from behaviour |
//! | [`super::page`]: `scan`, `scan_json`, `read` → (`PageFacts`, `Declared` with `size_of(url)`; added after V3 froze, additive), `add_refresh_header`, `score`, `Hints`, `Candidate`, `Found`, `PageFacts` (+ `script_shell()`), `Reasons`, `absolute`, `identifiers`, `file_name_in`, `extension`, `is_page_ext`, `site_of`, `MAX_PAGE` | the bounded page reader (also for the media resolver) |
//!
//! # Stages, in order
//!
//! [`STAGE_BROWSER`] → [`STAGE_REDIRECT`] → [`STAGE_LANDING_PAGE`] (its
//! interstitial refreshes followed up to three more pages) →
//! [`STAGE_ORIGIN_PAGE`] → fallback (`provider()`).
//!
//! # Confidence
//!
//! * **High** — the redirect stage's file; a fallback's answer; a page link
//!   whose length matches the download already begun (no rival of that
//!   length within 25 points), or with a strong sign (`download` attribute
//!   or data key, the file's name, its identifier, a confirmation form, a
//!   `Content-Disposition` name of the expected kind of file, a length the
//!   page or API declared for the link equal to the probed one) scoring
//!   ≥ 90 with a 25-point lead, or the
//!   page's own refresh with a 25-point lead; the browser's own **download**
//!   of the probed length, or browser evidence of the begun download's length.
//! * **Medium** — any other file a page or the browser offers. A page link
//!   whose `Content-Disposition` names another kind of file than expected
//!   loses 30 points and gives no strong sign; one naming a program where
//!   no program is expected is never taken.
//! * **Low** — no file. Never taken.
//!
//! `Need::Certain` takes High only; `Need::Verifiable` takes Medium too,
//! because every link is proven with [`super::verify_source`] before it
//! writes over bytes on disk.
//!
//! # Errors
//!
//! | `ResolveError` | `as_str` | transient | `needs_browser` | [`suggested_error_code`] |
//! |---|---|---|---|---|
//! | `AuthRequired` | `sign_in_required` | no | yes | `source_sign_in_required` |
//! | `HumanCheck` | `human_check` | no | yes | `source_needs_browser` |
//! | `PostOnly` | `post_only` | no | yes | `source_needs_browser` |
//! | `ScriptRequired` | `script_required` | no | yes | `source_needs_browser` |
//! | `Expired` | `expired` | no | yes | `source_needs_browser` |
//! | `LowConfidence` | `low_confidence` | no | no | `source_unresolved` |
//! | `NoLink` | `no_link` | no | no | `source_unresolved` |
//! | `Refused(status)` | `refused` | no | no | `source_unresolved` |
//! | `PageUnavailable(status)` | `page_unavailable` | 408/429/5xx/none | no | `source_unresolved` |
//! | `Unsafe` | `unsafe_link` | no | no | `blocked_destination` |
//! | `TooManyRedirects` | `too_many_redirects` | no | no | `http_protocol` |
//! | `Network` | `network` | yes | no | `connection_failed` |
//!
//! A page none of whose links served the file reports `AuthRequired` when
//! its best link (or one with a strong sign) answered `401` or was sent on
//! to a sign-in page (a `login`/`signin` path): the download is behind the
//! site's sign-in, which only the browser does.
//!
//! `source_needs_browser` is a proposed app `ErrorCode` (integration request
//! R4); until it exists those four map to `source_unresolved` with their own
//! `describe()` sentence. Of several stages' failures the one with the
//! highest `weight()` is reported (AuthRequired > HumanCheck > PostOnly >
//! LowConfidence > ScriptRequired > Unsafe > Expired > NoLink >
//! TooManyRedirects > Refused = PageUnavailable > Network).
//!
//! # Memory only
//!
//! * `Resolved::url`, every link a stage produced, and everything in a
//!   `BrowserEvidence` (its URL, cookie, referrer, headers) live in memory
//!   for one running download. They are never persisted (job store, resume
//!   manifest, backups), logged, displayed, or put in an API or CLI answer.
//!   Nothing logged by this module carries a URL; `Debug` of `Resolved` and
//!   `BrowserEvidence` shows no address or secret.
//! * Only the canonical address is persisted: the address the download was
//!   created with, as given, since it is the download's identity and what a
//!   restart starts from. A signed link a stage produced is never persisted
//!   (`final_url` is dropped when `is_temporary`; the resume manifest blanks
//!   it). When the canonical address is itself a signed link that has
//!   expired, a restart resolves the source again from the page it came
//!   from, the caller's resolver or the browser, where there is one
//!   (`UniversalResolver::can_refresh`), and otherwise reports the refusal.
//! * Browser evidence is never handed to an installed provider; its cookie
//!   and headers go to its own URL's origin only.
//! * Only a `GET` is repeated; nothing answers a human check, submits a form
//!   that posts, signs in or runs a script.

use super::ResolveError;

/// The resolver contract version these items describe.
pub const CONTRACT_VERSION: u32 = 3;

/// The browser's own observation, verified.
pub const STAGE_BROWSER: &str = "browser";
/// The download's address followed again.
pub const STAGE_REDIRECT: &str = "redirect";
/// The page the address ended on (and the interstitials it refreshes to).
pub const STAGE_LANDING_PAGE: &str = "landing_page";
/// The page the browser came from.
pub const STAGE_ORIGIN_PAGE: &str = "origin_page";

/// The app error code (`ErrorCode`, as serialised) a resolution failure is
/// best shown as. `source_needs_browser` is proposed (R4); see the table in
/// the module documentation.
pub fn suggested_error_code(e: ResolveError) -> &'static str {
    match e {
        ResolveError::AuthRequired => "source_sign_in_required",
        ResolveError::HumanCheck | ResolveError::PostOnly | ResolveError::ScriptRequired | ResolveError::Expired => "source_needs_browser",
        ResolveError::LowConfidence | ResolveError::NoLink | ResolveError::Refused(_) | ResolveError::PageUnavailable(_) => "source_unresolved",
        ResolveError::Unsafe => "blocked_destination",
        ResolveError::TooManyRedirects => "http_protocol",
        ResolveError::Network => "connection_failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needing_the_browser_and_the_suggested_code_agree() {
        let all = [
            ResolveError::AuthRequired,
            ResolveError::HumanCheck,
            ResolveError::PostOnly,
            ResolveError::ScriptRequired,
            ResolveError::Expired,
            ResolveError::LowConfidence,
            ResolveError::NoLink,
            ResolveError::Refused(Some(403)),
            ResolveError::PageUnavailable(Some(503)),
            ResolveError::Unsafe,
            ResolveError::TooManyRedirects,
            ResolveError::Network,
        ];
        for e in all {
            let code = suggested_error_code(e);
            assert_eq!(e.needs_browser(), matches!(code, "source_sign_in_required" | "source_needs_browser"), "{e:?}");
            assert!(!e.describe().contains("http"), "no URL in what a person reads");
        }
        // The weights the module documentation orders them by.
        let weights: Vec<u8> = all.iter().map(|e| e.weight()).collect();
        assert_eq!(weights, vec![11, 10, 9, 7, 5, 8, 4, 2, 2, 6, 3, 1]);
    }
}
