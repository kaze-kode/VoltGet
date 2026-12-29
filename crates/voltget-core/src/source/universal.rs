// SPDX-License-Identifier: AGPL-3.0-only
//! The universal source resolver: how any download's address is turned into
//! a link that serves its bytes, through a given network, by behaviour alone.
//!
//! The same pipeline runs for every HTTP download, in order, stopping at the
//! first stage that yields a link:
//!
//! 0. **browser** — when the browser handed over what it saw succeed
//!    ([`super::evidence::BrowserEvidence`]): that request, if it is still
//!    live, a `GET`, and about this download, probed through the network
//!    with the browser's cookie for its own origin; taken when it serves a
//!    file (not a page) of the length the browser saw. Memory only.
//! 1. **redirect** — the download's own address, requested again through the
//!    network, its redirects followed (safely: `http`/`https` only, no
//!    downgrade a download forbids, no loop, a bounded number of hops). A file
//!    at the end is the link: a signed CDN link, a link issued per address.
//! 2. **landing page** — the address ended on a page instead: the page is read
//!    for the links it offers ([`super::page`]; a `Refresh` header it came
//!    with counts as one), the best few are probed, and one is taken only
//!    with enough confidence (below). An API's JSON reply where a file was
//!    expected is read the same way, for the URLs its fields hold
//!    ([`page::scan_json`]), unless the address names a JSON file, which is
//!    then the file; so is the data a page carries for its scripts
//!    (`application/json`, `application/ld+json`).
//! 3. **origin page** — the page the browser was on when the download started
//!    (its `Referer`), read the same way: the stable page a file host hands
//!    out fresh links from.
//! 4. **fallback** — a resolver the caller supplied for a source that follows
//!    none of these patterns (a provider's own API or page shape). It is the
//!    exception; nothing in the engine names it.
//!
//! **Confidence.** A link found on a page is *high* when the probe shows it
//! serves a file (not a page) that matches what is known — the length of the
//! download already begun, or strong signs on the page (a `download`
//! attribute, the file's name, the file's identifier carried into the link,
//! a `Content-Disposition` naming it) with no close rival, or it is where the
//! page itself sends the browser (its refresh) with no close rival — the
//! page navigating, as a redirect does. *Medium* is a file
//! with weaker signs, or rivals close behind. *Low* is no file at all. A
//! download with bytes on disk takes medium, because every link is compared
//! with those bytes before it may write ([`super::verify_source`]); a new
//! download takes only high. Anything less is refused with a reason rather
//! than guessed: the wrong file is worse than no file.
//!
//! **What only a browser does.** A page that asks for a password, or an
//! address answered with a login challenge, is reported as needing the
//! browser's sign-in; a page with a human check, one whose download is a
//! form that posts, and one that shows nothing without its scripts are
//! reported as such ([`ResolveError::needs_browser`]). Nothing is answered,
//! submitted or run, and nothing is bypassed: the download carries only the
//! cookie, login and headers its own site gave it, and each goes to that
//! site alone ([`crate::net::context::RequestContext`]).
//!
//! Every request goes through the network's own client, under the download's
//! own rules (the proxy, local-address blocking, the downgrade policy).
//! Nothing it logs contains a link.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use http::{StatusCode, Uri};
use http_body_util::{BodyExt, Full, Limited};

use super::evidence::{BrowserEvidence, EvidenceMethod, Relation};
use super::page::{self, Hints};
use super::{BoxFuture, ResolveError, SourceResolver};
use crate::net::context::RequestContext;
use crate::net::InterfaceClient;

/// Candidates probed from one page, best first.
const MAX_PROBES: usize = 3;
/// A candidate must score this much from the page alone to be probed.
const MIN_PROBE_SCORE: i32 = 20;
/// A candidate needs this much, probe included, and a strong sign, to be
/// taken for a new download.
const HIGH_SCORE: i32 = 90;
/// How far ahead of the next file the best must be to be unambiguous.
const MARGIN: i32 = 25;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// How sure a link from a page is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Confidence {
    Low,
    Medium,
    High,
}

impl Confidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Confidence::Low => "low",
            Confidence::Medium => "medium",
            Confidence::High => "high",
        }
    }
}

/// How sure a resolution has to be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    /// Nothing on disk to compare the link with: only a high-confidence link.
    Certain,
    /// The link is compared byte for byte with what is on disk before it may
    /// write: medium is enough.
    Verifiable,
}

/// A link, the stage that found it, and how sure it is.
///
/// The link is memory-only: it may be signed and temporary, and is never
/// persisted, logged or shown. `Debug` shows its stage, confidence and
/// expiry, never the link.
#[derive(Clone, PartialEq, Eq)]
pub struct Resolved {
    pub url: String,
    /// `browser`, `redirect`, `landing_page`, `origin_page`, or a
    /// fallback's name. For the log.
    pub stage: &'static str,
    pub confidence: Confidence,
    /// How long the link says it stays good for, when it says
    /// ([`super::classify::expires_at`]): when to refresh it ahead of a
    /// refusal. `None` for most links.
    pub expires_in: Option<Duration>,
}

impl Resolved {
    fn new(url: String, stage: &'static str, confidence: Confidence) -> Self {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let expires_in = super::classify::expires_in(&url, now).map(Duration::from_secs);
        Self { url, stage, confidence, expires_in }
    }
}

impl std::fmt::Debug for Resolved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resolved")
            .field("stage", &self.stage)
            .field("confidence", &self.confidence)
            .field("expires_in", &self.expires_in)
            .finish_non_exhaustive()
    }
}

/// See the module documentation.
#[derive(Debug, Clone)]
pub struct UniversalResolver {
    canonical: String,
    origin_page: Option<String>,
    hints: Hints,
    fallbacks: Vec<Arc<dyn SourceResolver>>,
    pages: bool,
    browser: Option<BrowserEvidence>,
}

impl UniversalResolver {
    /// The pipeline for the download known by `canonical`, with pages read.
    pub fn new(canonical: impl Into<String>) -> Self {
        let canonical = canonical.into();
        let mut hints = Hints { file_name: page::file_name_in(&canonical), identifiers: page::identifiers(&canonical), ..Hints::default() };
        if let Some(h) = canonical.parse::<Uri>().ok().and_then(|u| u.host().map(page::site_of)) {
            hints.sites.push(h);
        }
        Self { canonical, origin_page: None, hints, fallbacks: Vec::new(), pages: true, browser: None }
    }

    /// The page the download came from (the browser's `Referer`), when it is
    /// an `http`/`https` page other than the address itself.
    pub fn origin_page(mut self, page: Option<&str>) -> Self {
        self.origin_page = page
            .filter(|p| *p != self.canonical)
            .filter(|p| p.parse::<Uri>().ok().is_some_and(|u| matches!(u.scheme_str(), Some("http" | "https")) && u.host().is_some()))
            .map(str::to_string);
        if let Some(site) = self.origin_page.as_deref().and_then(|p| p.parse::<Uri>().ok()).and_then(|u| u.host().map(page::site_of)) {
            if !self.hints.sites.contains(&site) {
                self.hints.sites.push(site);
            }
        }
        self
    }

    /// What is known about the file: added to what the address says.
    pub fn file(mut self, name: Option<&str>, size: Option<u64>, other_addresses: &[&str]) -> Self {
        if self.hints.file_name.is_none() {
            self.hints.file_name = name.filter(|n| page::extension(n).is_some()).map(str::to_string);
        }
        self.hints.size = size.filter(|s| *s > 0);
        for a in other_addresses {
            for id in page::identifiers(a) {
                if !self.hints.identifiers.contains(&id) && self.hints.identifiers.len() < 12 {
                    self.hints.identifiers.push(id);
                }
            }
        }
        self
    }

    /// A resolver for sources none of the generic stages understands, tried
    /// last.
    pub fn fallback(mut self, r: Option<Arc<dyn SourceResolver>>) -> Self {
        self.fallbacks.extend(r);
        self
    }

    /// Whether pages may be read. Off for links an account or a provider
    /// generated: those are refreshed only by following the address again.
    pub fn pages(mut self, on: bool) -> Self {
        self.pages = on;
        self
    }

    pub fn reads_pages(&self) -> bool {
        self.pages
    }

    /// What the browser saw succeed for this download, tried first while it
    /// is live (see [`BrowserEvidence`]). Kept in memory with the resolver
    /// and nowhere else.
    pub fn browser(mut self, evidence: Option<BrowserEvidence>) -> Self {
        self.browser = evidence;
        self
    }

    /// The request context to download `resolved` with: the browser's
    /// (its cookie and headers for its own origin, see
    /// [`BrowserEvidence::context`]) when the browser's link is what was
    /// taken; otherwise `base`, the download's own.
    pub fn transfer_context(&self, resolved: &Resolved, base: &RequestContext) -> RequestContext {
        match &self.browser {
            Some(ev) if resolved.stage == BROWSER => ev.context(base),
            _ => base.clone(),
        }
    }

    /// Whether asking again could give a network a link other than
    /// `failing`: the link differs from the download's address (a redirect
    /// produced it, or it was a network's own and expired), or there is a
    /// page to read or a fallback to ask. An address that is itself the link
    /// that refused, with neither, would only refuse again: the network is
    /// benched as it always was.
    pub fn can_refresh(&self, failing: &str) -> bool {
        failing != self.canonical
            || (self.pages && self.origin_page.is_some())
            || !self.fallbacks.is_empty()
            || self.browser.as_ref().is_some_and(|b| b.is_live() && b.url() != failing)
    }

    pub fn hints(&self) -> &Hints {
        &self.hints
    }

    /// A link for this download, fetched through `client`; `exclude` are
    /// links known not to work for it (the one just turned away).
    pub async fn resolve_through(&self, client: &InterfaceClient, ctx: &RequestContext, need: Need, exclude: &[String]) -> Result<Resolved, ResolveError> {
        let mut worst: Option<ResolveError> = None;
        let mut note = |e: ResolveError| {
            if worst.is_none_or(|w| e.weight() > w.weight()) {
                worst = Some(e);
            }
        };

        // 0. What the browser saw succeed.
        if let Some(ev) = &self.browser {
            match self.browser_stage(client, ctx, ev, need, exclude).await {
                Ok(r) => return Ok(r),
                Err(e) => note(e),
            }
        }

        // 1. The address, followed again.
        let mut landing: Option<Uri> = None;
        let json_is_file = super::classify::expects_json(&self.canonical) || self.hints.file_name.as_deref().is_some_and(|n| super::classify::expects_json(&format!("https://x/{n}")));
        match follow(client, ctx, &self.canonical, json_is_file).await {
            Ok(Landing::File(url)) if !exclude.contains(&url) => {
                return Ok(Resolved::new(url, super::contract::STAGE_REDIRECT, Confidence::High));
            }
            Ok(Landing::File(_)) => note(ResolveError::NoLink),
            // 2. It ended on a page.
            Ok(Landing::Page { url, body, json, refresh }) => {
                if self.pages {
                    match self.read_page(client, ctx, &url, &body, json, refresh.as_deref(), need, exclude, super::contract::STAGE_LANDING_PAGE).await {
                        Ok(r) => return Ok(r),
                        Err(e) => note(e),
                    }
                } else {
                    note(ResolveError::NoLink);
                }
                landing = Some(url);
            }
            Err(e) => note(e),
        }

        // 3. The page the download came from.
        if let (true, Some(origin)) = (self.pages, self.origin_page.as_deref()) {
            let same_as_landing = landing.as_ref().is_some_and(|l| l == origin);
            if !same_as_landing {
                match get_page(client, ctx, origin).await {
                    Ok((url, body, json, refresh)) => match self.read_page(client, ctx, &url, &body, json, refresh.as_deref(), need, exclude, super::contract::STAGE_ORIGIN_PAGE).await {
                        Ok(r) => return Ok(r),
                        Err(e) => note(e),
                    },
                    Err(e) => note(e),
                }
            }
        }

        // 4. A resolver of the caller's.
        for f in &self.fallbacks {
            match f.resolve(client, ctx).await {
                Ok(url) if url.parse::<Uri>().ok().is_some_and(|u| matches!(u.scheme_str(), Some("http" | "https"))) && !exclude.contains(&url) => {
                    return Ok(Resolved::new(url, f.provider(), Confidence::High));
                }
                Ok(_) => note(ResolveError::NoLink),
                Err(e) => note(e),
            }
        }
        Err(worst.unwrap_or(ResolveError::NoLink))
    }

    /// The browser's link, if it is still live, about this download, and
    /// serves its file: the length the browser saw, and the download's if it
    /// has begun.
    async fn browser_stage(&self, client: &InterfaceClient, ctx: &RequestContext, ev: &BrowserEvidence, need: Need, exclude: &[String]) -> Result<Resolved, ResolveError> {
        let relation = ev.relation().as_str();
        if !ev.is_live() {
            tracing::info!(stage = BROWSER, relation, "the browser's evidence outlived its lifetime; not used");
            return Err(ResolveError::Expired);
        }
        if ev.method() != EvidenceMethod::Get {
            tracing::info!(stage = BROWSER, relation, "the browser's request was not a GET; VoltGet does not repeat it");
            return Err(ResolveError::PostOnly);
        }
        if !ev.in_scope(&self.canonical, self.origin_page.as_deref()) {
            tracing::info!(stage = BROWSER, relation, "the browser's evidence is about another site; not used");
            return Err(ResolveError::NoLink);
        }
        if exclude.iter().any(|x| x == ev.url()) {
            return Err(ResolveError::NoLink);
        }
        let o = match tokio::time::timeout(REQUEST_TIMEOUT, crate::probe::probe(client, ev.url(), &ev.context(ctx))).await {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => {
                let why = probe_failure(&e);
                tracing::info!(stage = BROWSER, relation, reason = why.as_str(), status = why.status(), "the browser's link did not answer this network");
                return Err(why);
            }
            Err(_) => return Err(ResolveError::Network),
        };
        if super::classify::leads_to_file(&o, &self.canonical) {
            tracing::info!(stage = BROWSER, relation, "the browser's link served a page, not the file");
            return Err(ResolveError::NoLink);
        }
        if exclude.contains(&o.identity.final_url) {
            return Err(ResolveError::NoLink);
        }
        let size = o.identity.size;
        let browser_saw = ev.content_length();
        if size > 0 && (self.hints.size.is_some_and(|s| s != size) || browser_saw.is_some_and(|s| s != size)) {
            tracing::info!(stage = BROWSER, relation, "the browser's link serves another length; not the file");
            return Err(ResolveError::NoLink);
        }
        // The browser's own download of this length, or the length of the
        // download already begun: the same file, as far as a probe can say.
        let same_length = size > 0 && (self.hints.size == Some(size) || (browser_saw == Some(size) && ev.relation() == Relation::Download));
        let confidence = if same_length { Confidence::High } else { Confidence::Medium };
        let enough = match need {
            Need::Certain => confidence == Confidence::High,
            Need::Verifiable => confidence >= Confidence::Medium,
        };
        tracing::info!(stage = BROWSER, relation, confidence = confidence.as_str(), taken = enough, "the browser's link was verified for this network");
        if !enough {
            return Err(ResolveError::LowConfidence);
        }
        Ok(Resolved::new(o.identity.final_url, BROWSER, confidence))
    }

    /// The file a page offers, if one stands out enough for `need`.
    #[allow(clippy::too_many_arguments)]
    fn read_page<'a>(
        &'a self,
        client: &'a InterfaceClient,
        ctx: &'a RequestContext,
        page_url: &'a Uri,
        body: &'a str,
        json: bool,
        refresh: Option<&'a str>,
        need: Need,
        exclude: &'a [String],
        stage: &'static str,
    ) -> BoxFuture<'a, Result<Resolved, ResolveError>> {
        self.read_page_hop(client, ctx, page_url, body, json, refresh, need, exclude, stage, 0)
    }

    /// [`Self::read_page`], `hops` refreshes into an interstitial chain;
    /// boxed, so a chain is read by recursion.
    #[allow(clippy::too_many_arguments)]
    fn read_page_hop<'a>(
        &'a self,
        client: &'a InterfaceClient,
        ctx: &'a RequestContext,
        page_url: &'a Uri,
        body: &'a str,
        json: bool,
        refresh: Option<&'a str>,
        need: Need,
        exclude: &'a [String],
        stage: &'static str,
        hops: u8,
    ) -> BoxFuture<'a, Result<Resolved, ResolveError>> {
        Box::pin(self.read_page_at(client, ctx, page_url, body, json, refresh, need, exclude, stage, hops))
    }

    #[allow(clippy::too_many_arguments)]
    async fn read_page_at(&self, client: &InterfaceClient, ctx: &RequestContext, page_url: &Uri, body: &str, json: bool, refresh: Option<&str>, need: Need, exclude: &[String], stage: &'static str, hops: u8) -> Result<Resolved, ResolveError> {
        let (mut facts, declared) = page::read(body, page_url, json);
        if let Some(r) = refresh {
            page::add_refresh_header(&mut facts, page_url, r);
        }
        let mut hints = self.hints.clone();
        hints.exclude.extend(exclude.iter().cloned());
        let mut ranked: Vec<(i32, page::Reasons, &page::Candidate)> = facts
            .candidates
            .iter()
            .map(|c| {
                let (s, why) = page::score(c, &hints, page_url);
                (s, why, c)
            })
            .filter(|(s, _, _)| *s >= MIN_PROBE_SCORE)
            .collect();
        // Best first; equal scores in a fixed order, so the same page always
        // gives the same answer.
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.2.url.cmp(&b.2.url)));
        ranked.truncate(MAX_PROBES);
        if ranked.is_empty() {
            let why = blocker(&facts, true);
            tracing::info!(stage, candidates = facts.candidates.len(), reason = why.as_str(), "a page offered no link worth trying");
            return Err(why);
        }

        let mut viable: Vec<Viable> = Vec::new();
        // An interstitial that sends the browser to another interstitial:
        // the next page of the chain, when the page's own refresh led to one.
        let mut next_page: Option<String> = None;
        // The page's download link asked for a sign-in: it answered 401, or
        // sent the browser on to a sign-in page. Watched for the best link
        // and for any with a strong sign; a rival that does so says nothing.
        let mut sign_in = false;
        for (rank, (static_score, why, c)) in ranked.iter().enumerate() {
            let watched = rank == 0 || why.iter().any(|r| is_strong(r));
            let probed = tokio::time::timeout(REQUEST_TIMEOUT, crate::probe::probe(client, &c.url, ctx)).await;
            let o = match probed {
                Ok(Ok(o)) => o,
                Ok(Err(e)) => {
                    sign_in |= watched && probe_failure(&e) == ResolveError::AuthRequired;
                    continue;
                }
                Err(_) => continue,
            };
            if watched && super::classify::is_page(&o) && o.identity.final_url != c.url && is_sign_in(&o.identity.final_url) {
                sign_in = true;
            }
            if c.found == page::Found::Refresh && super::classify::is_page(&o) && next_page.is_none() {
                next_page = Some(o.identity.final_url.clone());
            }
            if super::classify::leads_to_file(&o, &self.canonical) || (o.identity.size == 0 && !o.range_support.allows_segmentation()) {
                continue;
            }
            if hints.size.is_some_and(|want| o.identity.size != want) {
                continue;
            }
            if exclude.contains(&o.identity.final_url) {
                continue;
            }
            let mut total = static_score + 40;
            let mut strong = why.iter().any(|r| is_strong(r));
            if let Some(named) = o.suggested_file_name.as_deref() {
                // The server names what it serves. The same kind of file as
                // the one expected (or none expected): a strong sign. Another
                // kind: not this file, and an installer where a document or
                // an archive was expected is never taken at all.
                let served = page::extension(named);
                let wanted = hints.file_name.as_deref().and_then(page::extension).filter(|e| page::names_a_kind(e));
                match (served.as_deref(), wanted.as_deref()) {
                    (Some(s), Some(w)) if s != w && page::is_program(s) && !page::is_program(w) => {
                        tracing::info!(stage, "a link served an installer under another name; not the file");
                        continue;
                    }
                    (Some(s), Some(w)) if s != w => total -= 30,
                    _ => {
                        total += 20;
                        strong = true;
                        if hints.file_name.as_deref().is_some_and(|n| n.eq_ignore_ascii_case(named)) {
                            total += 20;
                        }
                    }
                }
            }
            // The page (or the API) declared this link's length, and the
            // link serves exactly that: it is the file the page describes.
            if o.identity.size > 0 && declared.size_of(&c.url) == Some(o.identity.size) {
                total += 30;
                strong = true;
            }
            let size_matched = hints.size.is_some_and(|s| s == o.identity.size);
            if size_matched {
                total += 50;
            }
            let refresh = c.found == page::Found::Refresh;
            viable.push(Viable { url: o.identity.final_url.clone(), total, strong, size_matched, refresh });
        }
        viable.sort_by(|a, b| b.total.cmp(&a.total).then_with(|| a.url.cmp(&b.url)));

        if viable.is_empty() {
            if let Some(next) = next_page.filter(|n| hops < MAX_REFRESH_HOPS && n.parse::<Uri>().ok().as_ref() != Some(page_url)) {
                tracing::info!(stage, hop = hops + 1, "the page refreshes to another page; reading it");
                let (url, body, json, refresh) = get_page(client, ctx, &next).await?;
                return self.read_page_hop(client, ctx, &url, &body, json, refresh.as_deref(), need, exclude, stage, hops + 1).await;
            }
        }
        let Some(best) = viable.first() else {
            let why = if sign_in { ResolveError::AuthRequired } else { blocker(&facts, false) };
            tracing::info!(stage, candidates = facts.candidates.len(), probed = ranked.len(), reason = why.as_str(), "no link on the page served a file");
            return Err(why);
        };
        let runner_up = viable.get(1);
        let margin = runner_up.map(|r| best.total - r.total).unwrap_or(i32::MAX);
        // The same length as the download already begun, with no rival of
        // that length close behind; or, knowing no length, strong signs and a
        // clear lead.
        let matched = best.size_matched && runner_up.is_none_or(|r| !r.size_matched || margin >= MARGIN);
        let evident = best.strong && best.total >= HIGH_SCORE && margin >= MARGIN;
        // Where the page itself sends the browser, and a file: the page
        // navigating, as a redirect does (an interstitial's countdown).
        let navigated = best.refresh && margin >= MARGIN;
        let confidence = if matched || evident || navigated {
            Confidence::High
        } else {
            Confidence::Medium
        };
        let enough = match need {
            Need::Certain => confidence == Confidence::High,
            Need::Verifiable => confidence >= Confidence::Medium,
        };
        tracing::info!(
            stage,
            candidates = facts.candidates.len(),
            probed = ranked.len(),
            files = viable.len(),
            confidence = confidence.as_str(),
            taken = enough,
            "a page was read for the download's file"
        );
        if !enough {
            tracing::info!(stage, confidence = confidence.as_str(), "page resolution confidence too low; not guessing");
            return Err(ResolveError::LowConfidence);
        }
        Ok(Resolved::new(best.url.clone(), stage, confidence))
    }
}

/// The browser stage's name.
const BROWSER: &str = super::contract::STAGE_BROWSER;

/// Interstitial pages followed through their own refreshes, after the first.
const MAX_REFRESH_HOPS: u8 = 3;

/// A reason [`page::score`] gives that marks a link as the file, not merely
/// as a link: the `download` attribute (or a key naming the download), the
/// file's name, its identifier, the page's own refresh, a confirmation form.
fn is_strong(reason: &str) -> bool {
    matches!(reason, "download_attribute" | "file_name" | "identifier" | "refresh" | "confirmation_form")
}

/// An address that is a sign-in page: a path segment that says so. Read only
/// of where a download link *sent* the probe, never of a link on its own.
fn is_sign_in(url: &str) -> bool {
    url.parse::<Uri>().ok().is_some_and(|u| {
        u.path().split('/').any(|seg| matches!(seg.to_ascii_lowercase().as_str(), "login" | "log-in" | "signin" | "sign-in" | "logon"))
    })
}

/// What stands between a page and its file, when no link on it served one:
/// a sign-in, a human check, a form that posts; and, when it offered no
/// link at all (`none_offered`), scripts it needs to run
/// ([`page::PageFacts::script_shell`]). Otherwise simply no link.
fn blocker(facts: &page::PageFacts, none_offered: bool) -> ResolveError {
    if facts.password_field {
        ResolveError::AuthRequired
    } else if facts.human_check {
        ResolveError::HumanCheck
    } else if facts.post_download_form {
        ResolveError::PostOnly
    } else if none_offered && facts.script_shell() {
        ResolveError::ScriptRequired
    } else {
        ResolveError::NoLink
    }
}

/// A probe's failure, as a resolution's.
fn probe_failure(e: &crate::Error) -> ResolveError {
    match e {
        crate::Error::BlockedDestination(_) | crate::Error::InsecureRedirect(_) | crate::Error::UnsupportedScheme(_) => ResolveError::Unsafe,
        crate::Error::TooManyRedirects(_) => ResolveError::TooManyRedirects,
        _ => match e.http_status() {
            Some(401) => ResolveError::AuthRequired,
            Some(s @ (403 | 451)) => ResolveError::Refused(Some(s)),
            Some(410) => ResolveError::Expired,
            Some(s) => ResolveError::PageUnavailable(Some(s)),
            None => ResolveError::Network,
        },
    }
}

struct Viable {
    url: String,
    total: i32,
    strong: bool,
    size_matched: bool,
    /// Found as the page's own refresh.
    refresh: bool,
}

impl SourceResolver for UniversalResolver {
    fn provider(&self) -> &'static str {
        "universal"
    }

    fn resolve<'a>(&'a self, client: &'a InterfaceClient, ctx: &'a RequestContext) -> BoxFuture<'a, Result<String, ResolveError>> {
        Box::pin(async move { self.resolve_through(client, ctx, Need::Verifiable, &[]).await.map(|r| r.url) })
    }
}

enum Landing {
    File(String),
    /// A page, or (`json`) an API's JSON reply, and the `Refresh` header it
    /// came with.
    Page { url: Uri, body: String, json: bool, refresh: Option<String> },
}

/// `url` requested for its first byte through `client`, redirects followed
/// safely, to a file or a page (or, unless `json_is_file`, a JSON reply).
async fn follow(client: &InterfaceClient, ctx: &RequestContext, url: &str, json_is_file: bool) -> Result<Landing, ResolveError> {
    let mut at: Uri = url.parse().map_err(|_| ResolveError::PageUnavailable(None))?;
    let mut seen = HashSet::new();
    for _ in 0..=crate::probe::MAX_REDIRECTS {
        if !seen.insert(at.to_string()) {
            return Err(ResolveError::TooManyRedirects);
        }
        let req = ctx
            .request_builder(&at)
            .map_err(|_| ResolveError::PageUnavailable(None))?
            .header(http::header::RANGE, "bytes=0-0")
            .body(Full::default())
            .map_err(|_| ResolveError::PageUnavailable(None))?;
        let resp = send(client, req).await?;
        let status = resp.status();
        if status.is_redirection() {
            at = next_hop(ctx, &at, &resp)?;
            drain(resp).await;
            continue;
        }
        if let Some(e) = refusal(status, resp.headers()) {
            return Err(e);
        }
        let json = !json_is_file && is_json(resp.headers());
        return match status {
            StatusCode::OK | StatusCode::PARTIAL_CONTENT if !is_html(resp.headers()) && !json => {
                drain(resp).await;
                Ok(Landing::File(at.to_string()))
            }
            // A page: read it whole (a server that honoured the range sent
            // one byte of it).
            StatusCode::OK => {
                let refresh = refresh_header(resp.headers());
                Ok(Landing::Page { body: read_body(resp).await?, url: at, json, refresh })
            }
            StatusCode::PARTIAL_CONTENT => {
                let (url, body, json, refresh) = get_page(client, ctx, &at.to_string()).await?;
                Ok(Landing::Page { url, body, json, refresh })
            }
            s => Err(ResolveError::PageUnavailable(Some(s.as_u16()))),
        };
    }
    Err(ResolveError::TooManyRedirects)
}

/// A page, redirects followed safely; HTML (or an API's JSON reply, `true`
/// beside it) only, at most [`page::MAX_PAGE`]; and its `Refresh` header.
async fn get_page(client: &InterfaceClient, ctx: &RequestContext, url: &str) -> Result<(Uri, String, bool, Option<String>), ResolveError> {
    let mut at: Uri = url.parse().map_err(|_| ResolveError::PageUnavailable(None))?;
    let mut seen = HashSet::new();
    for _ in 0..=crate::probe::MAX_REDIRECTS {
        if !seen.insert(at.to_string()) {
            return Err(ResolveError::TooManyRedirects);
        }
        let req = ctx
            .request_builder(&at)
            .map_err(|_| ResolveError::PageUnavailable(None))?
            .header(http::header::ACCEPT, "text/html,application/xhtml+xml,application/json;q=0.9")
            .body(Full::default())
            .map_err(|_| ResolveError::PageUnavailable(None))?;
        let resp = send(client, req).await?;
        let status = resp.status();
        if status.is_redirection() {
            at = next_hop(ctx, &at, &resp)?;
            continue;
        }
        if let Some(e) = refusal(status, resp.headers()) {
            return Err(e);
        }
        if status != StatusCode::OK {
            return Err(ResolveError::PageUnavailable(Some(status.as_u16())));
        }
        let json = is_json(resp.headers());
        if !is_html(resp.headers()) && !json {
            return Err(ResolveError::NoLink);
        }
        let refresh = refresh_header(resp.headers());
        let body = read_body(resp).await?;
        return Ok((at, body, json, refresh));
    }
    Err(ResolveError::TooManyRedirects)
}

async fn send(client: &InterfaceClient, req: http::Request<Full<bytes::Bytes>>) -> Result<http::Response<crate::net::quic::ResponseBody>, ResolveError> {
    match tokio::time::timeout(REQUEST_TIMEOUT, client.send(req)).await {
        Ok(Ok(b)) => Ok(b.response),
        Ok(Err(crate::Error::BlockedDestination(_) | crate::Error::InsecureRedirect(_) | crate::Error::UnsupportedScheme(_))) => Err(ResolveError::Unsafe),
        _ => Err(ResolveError::Network),
    }
}

/// Where a redirect goes, if it may be followed: `http`/`https` only, and no
/// step down to plain HTTP that the download forbids.
fn next_hop(ctx: &RequestContext, at: &Uri, resp: &http::Response<crate::net::quic::ResponseBody>) -> Result<Uri, ResolveError> {
    let loc = resp
        .headers()
        .get(http::header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .ok_or(ResolveError::PageUnavailable(Some(resp.status().as_u16())))?;
    let next = crate::probe::http::resolve_redirect(at, loc).map_err(|_| ResolveError::Unsafe)?;
    crate::probe::http::check_downgrade(ctx.insecure_redirects, at, &next).map_err(|_| ResolveError::Unsafe)?;
    Ok(next)
}

/// A status that turns this network away, or asks for a sign-in.
fn refusal(status: StatusCode, headers: &http::HeaderMap) -> Option<ResolveError> {
    match status.as_u16() {
        401 => Some(ResolveError::AuthRequired),
        403 if headers.contains_key(http::header::WWW_AUTHENTICATE) => Some(ResolveError::AuthRequired),
        403 | 451 => Some(ResolveError::Refused(Some(status.as_u16()))),
        _ => None,
    }
}

/// A `Refresh` header's value, bounded.
fn refresh_header(headers: &http::HeaderMap) -> Option<String> {
    headers.get("refresh").and_then(|v| v.to_str().ok()).filter(|v| v.len() <= 4096).map(str::to_string)
}

fn is_json(headers: &http::HeaderMap) -> bool {
    headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(super::classify::is_json_type)
}

fn is_html(headers: &http::HeaderMap) -> bool {
    headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|t| t.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
        .is_some_and(|t| t == "text/html" || t == "application/xhtml+xml")
}

/// Read a short answer to its end before letting it go, so its connection is
/// kept for the download the dialog's probe may become (preflight, PB-8).
/// The one byte of a `bytes=0-0` answer, or a redirect's note, often comes
/// in a packet after the headers; dropped unread, the connection could not
/// be reused and the download opened another one (W2, real app on a Node
/// origin; the in-process test origin sends both in one packet, which hid
/// it). An origin that sent the whole file instead, or did not say how much,
/// is not read: the connection closes with it, as before.
async fn drain(resp: http::Response<crate::net::quic::ResponseBody>) {
    const MOST: u64 = 16 * 1024;
    let known = resp.headers().get(http::header::CONTENT_LENGTH).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u64>().ok());
    if !known.is_some_and(|n| n <= MOST) {
        return;
    }
    let _ = tokio::time::timeout(std::time::Duration::from_millis(500), Limited::new(resp.into_body(), MOST as usize).collect()).await;
}

async fn read_body(resp: http::Response<crate::net::quic::ResponseBody>) -> Result<String, ResolveError> {
    match tokio::time::timeout(REQUEST_TIMEOUT, Limited::new(resp.into_body(), page::MAX_PAGE).collect()).await {
        Ok(Ok(b)) => Ok(String::from_utf8_lossy(&b.to_bytes()).into_owned()),
        // Longer than any page worth reading.
        Ok(Err(_)) => Err(ResolveError::NoLink),
        Err(_) => Err(ResolveError::Network),
    }
}
