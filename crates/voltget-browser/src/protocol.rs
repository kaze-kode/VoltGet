// SPDX-License-Identifier: AGPL-3.0-only
//! Messages between the extension and VoltGet.
//!
//! ```json
//! {"v":1,"id":"r7","auth":{"install_id":"…","token":"…"},
//!  "body":{"type":"handoff","data":{…}}}
//! ```
//!
//! Every struct refuses unknown fields. A message with a field this build does
//! not know is rejected rather than half-understood, which also means a later
//! version cannot rely on an older app silently ignoring a security-relevant
//! field.

use serde::{Deserialize, Serialize};

use crate::validate::{self, BrowserCookie, ValidationError};
use crate::PROTOCOL_VERSION;

/// Proof that the sender completed pairing.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Auth {
    pub install_id: String,
    pub token: String,
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Auth")
            .field("install_id", &self.install_id)
            .field("token", &"<redacted>")
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserKind {
    Chrome,
    Edge,
    Brave,
    Firefox,
    /// Sent only to a VoltGet that lists `more_browsers`; an older one is
    /// told `other_chromium`.
    Opera,
    Vivaldi,
    /// Another Chromium browser. Works, but is not a validated target.
    OtherChromium,
}

impl BrowserKind {
    pub fn display_name(self) -> &'static str {
        match self {
            BrowserKind::Chrome => "Google Chrome",
            BrowserKind::Edge => "Microsoft Edge",
            BrowserKind::Brave => "Brave",
            BrowserKind::Firefox => "Mozilla Firefox",
            BrowserKind::Opera => "Opera",
            BrowserKind::Vivaldi => "Vivaldi",
            BrowserKind::OtherChromium => "Chromium browser",
        }
    }
}

/// What the extension reports about itself. Informational: identity for
/// security decisions comes from the browser-asserted origin and the token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientInfo {
    pub browser: BrowserKind,
    pub browser_version: String,
    pub extension_version: String,
    /// Random UUID the extension creates on install; one per browser profile.
    pub install_id: String,
}

impl ClientInfo {
    pub fn validate(&self) -> Result<(), ValidationError> {
        validate::short_text("browser version", &self.browser_version, validate::MAX_VERSION_BYTES)?;
        validate::short_text("extension version", &self.extension_version, validate::MAX_VERSION_BYTES)?;
        validate::uuid("install id", &self.install_id)
    }
}

/// The first frame the host writes to the app pipe, before relaying anything.
///
/// Carries the caller origin the *browser* asserted on the host's command
/// line. The extension cannot influence it: the host builds it from its own
/// arguments, and the app additionally checks which executable is at the
/// other end of the pipe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostPreface {
    pub host_v: u32,
    pub origin: crate::origin::CallerOrigin,
}

// ── requests ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequestEnvelope {
    pub v: u32,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<Auth>,
    /// Read by the host only: when VoltGet is not running, start it for this
    /// request. False for status checks (opening the popup must not launch the
    /// app), true for user actions and, if the user allows, handoffs.
    #[serde(default, skip_serializing_if = "is_false")]
    pub launch: bool,
    pub body: Request,
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// First message on a connection. Needs no auth; reports whether the
    /// supplied auth (if any) is still valid.
    Hello(Hello),
    /// Ask the user to approve this browser profile.
    PairRequest(PairRequest),
    /// Poll an outstanding pairing request.
    PairPoll(PairPoll),
    /// Forget this browser profile on the VoltGet side.
    Unpair,
    Status,
    /// Boxed: by far the largest request, and the rest are small.
    Handoff(Box<Handoff>),
    HandoffStatus(HandoffRef),
    HandoffRelease(HandoffRef),
    Add(Add),
    /// What the extension may do in this browser profile, for VoltGet's
    /// browser settings. Informational only.
    ClientState(ClientState),
    /// Video Intelligence (feature `media_v2`): what a page's media really is.
    MediaAnalyze(Box<MediaAnalyze>),
    /// Video Intelligence (feature `media_v2`): download a choice from an
    /// analysis, through VoltGet's confirmation unless `confirm` is false.
    MediaDownload(MediaDownload),
    /// Stop the `media_analyze` this connection sent under `request_id`
    /// (feature `media_cancel`): the menu closed, the page went away. That
    /// request is answered `cancelled`, this one `media_cancelled`.
    MediaCancel(MediaCancel),
}

/// Optional abilities this app understands, listed in `hello_ok`. An
/// extension sends a newer field or request only when the app lists it, so a
/// new extension never breaks an older VoltGet (whose messages refuse
/// unknown fields).
pub const FEATURES: &[&str] = &["client_state", "user_agent", "more_browsers", "observed", "review", "media_v2", "partitioned_cookies", "review_many", "media_embedder", "media_progress", "media_cancel", "media_output"];

/// Most media candidates one analysis may carry.
pub const MAX_CANDIDATES: usize = 30;

/// What the browser saw on a page (`media_analyze`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaAnalyze {
    /// The page the user is on.
    pub page_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_title: Option<String>,
    /// Media this frame was seen loading, newest first.
    #[serde(default)]
    pub candidates: Vec<MediaCandidate>,
    /// Cookies for the page's own origin (matched again by VoltGet).
    #[serde(default)]
    pub cookies: Vec<BrowserCookie>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    pub private: bool,
    /// The tab's own address when `page_url` is an embedded player's frame
    /// (feature `media_embedder`): only ever sent as a referer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embedder_url: Option<String>,
    /// Answer with `media_progress` for every usable answer found before the
    /// last, which is `media_analysis` (feature `media_progress`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub progress: bool,
    /// Read it again even if the same was read a moment ago (feature
    /// `media_progress`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fresh: bool,
    /// Which player it is about, opaque to VoltGet: two players never share
    /// an answer (feature `media_progress`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// How long that player says its video is (feature `media_progress`): a
    /// captured stream of another length is another player's, or an advert.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// The frame has several such players, or what it loaded could not be
    /// tied to this one: a stream is then its only if the length says so.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub several: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaCancel {
    pub request_id: String,
}

/// The file a chosen quality becomes, always without re-encoding (feature
/// `media_output`): one of the `outputs` its choice listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputFormat {
    /// As the source delivers it.
    Original,
    Mp4,
    Mkv,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CandidateKind {
    Hls,
    Dash,
    Video,
    Audio,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaCandidate {
    pub url: String,
    pub kind: CandidateKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Cookies for this candidate's own origin, when it is not the page's.
    #[serde(default)]
    pub cookies: Vec<BrowserCookie>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SubtitleMode {
    #[default]
    Sidecar,
    Embed,
}

/// A choice from an analysis (`media_download`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaDownload {
    pub analysis_id: String,
    pub option_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_language: Option<String>,
    #[serde(default)]
    pub subtitles: Vec<String>,
    #[serde(default)]
    pub subtitle_mode: SubtitleMode,
    /// Show VoltGet's confirmation first (the default from every browser surface).
    #[serde(default = "yes")]
    pub confirm: bool,
    pub private: bool,
    /// Absent: VoltGet's automatic choice, as before outputs were offered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<OutputFormat>,
}

fn yes() -> bool {
    true
}

impl MediaAnalyze {
    pub fn validate(&self) -> Result<(), ValidationError> {
        validate::page_url("page url", &self.page_url)?;
        if let Some(e) = &self.embedder_url {
            validate::page_url("embedder url", e)?;
        }
        if let Some(t) = &self.page_title {
            validate::short_text("page title", t, 1600)?;
        }
        if let Some(ua) = &self.user_agent {
            validate::user_agent(ua)?;
        }
        if self.target.as_ref().is_some_and(|t| t.is_empty() || t.len() > 200 || !t.bytes().all(|b| b.is_ascii_graphic())) {
            return Err(ValidationError::InvalidId { field: "target" });
        }
        if self.candidates.len() > MAX_CANDIDATES {
            return Err(ValidationError::TooMany { field: "media candidates" });
        }
        let page: http::Uri = self.page_url.parse().map_err(|_| ValidationError::InvalidUrl { field: "page url" })?;
        validate::cookie_header_for(&page, &self.cookies)?;
        for c in &self.candidates {
            let u = validate::download_url("candidate url", &c.url)?;
            if let Some(m) = &c.mime {
                validate::short_text("mime type", m, validate::MAX_MIME_BYTES)?;
            }
            validate::cookie_header_for(&u, &c.cookies)?;
        }
        Ok(())
    }
}

impl MediaDownload {
    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.analysis_id.len() != 32 || !self.analysis_id.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
            return Err(ValidationError::InvalidId { field: "analysis id" });
        }
        if self.option_id.is_empty() || self.option_id.len() > 400 || !self.option_id.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(ValidationError::InvalidId { field: "option id" });
        }
        if let Some(l) = &self.audio_language {
            if l.is_empty() || l.len() > 35 || !l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                return Err(ValidationError::InvalidId { field: "audio language" });
            }
        }
        if self.subtitles.len() > 32 || self.subtitles.iter().any(|k| k.is_empty() || k.len() > 35 || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')) {
            return Err(ValidationError::InvalidId { field: "subtitles" });
        }
        Ok(())
    }
}

/// What the extension may do in its browser profile. `None`: it could not tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientState {
    /// Allowed to run in private/incognito windows.
    #[serde(default)]
    pub incognito_allowed: Option<bool>,
    /// Has access to the sites the user visits (needed for cookies and media).
    #[serde(default)]
    pub host_access: Option<bool>,
    /// Allowed to read `file://` pages.
    #[serde(default)]
    pub file_urls_allowed: Option<bool>,
}

impl From<Handoff> for Request {
    fn from(h: Handoff) -> Self {
        Request::Handoff(Box::new(h))
    }
}

impl Request {
    /// Whether this request may be served without a valid pairing token.
    pub fn requires_auth(&self) -> bool {
        !matches!(self, Request::Hello(_) | Request::PairRequest(_) | Request::PairPoll(_))
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Request::Hello(_) => "hello",
            Request::PairRequest(_) => "pair_request",
            Request::PairPoll(_) => "pair_poll",
            Request::Unpair => "unpair",
            Request::Status => "status",
            Request::Handoff(_) => "handoff",
            Request::HandoffStatus(_) => "handoff_status",
            Request::HandoffRelease(_) => "handoff_release",
            Request::Add(_) => "add",
            Request::ClientState(_) => "client_state",
            Request::MediaAnalyze(_) => "media_analyze",
            Request::MediaDownload(_) => "media_download",
            Request::MediaCancel(_) => "media_cancel",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
    pub client: ClientInfo,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairRequest {
    pub client: ClientInfo,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairPoll {
    pub install_id: String,
    pub pairing_id: String,
}

/// A browser download VoltGet is asked to take over.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Handoff {
    /// UUID chosen by the extension *before* sending. Resending the same id is
    /// safe: VoltGet returns the download it already created.
    pub handoff_id: String,
    /// The URL the browser is fetching, after redirects when known.
    pub url: String,
    #[serde(default)]
    pub referrer: Option<String>,
    /// The browser's chosen file name, without directories.
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub mime: Option<String>,
    #[serde(default)]
    pub total_bytes: Option<u64>,
    /// Whether the download started in a private/incognito context.
    pub private: bool,
    /// Cookies for `url`, from the cookie store of the context the download
    /// started in.
    #[serde(default)]
    pub cookies: Vec<BrowserCookie>,
    /// The browser's User-Agent, so a site that serves by browser sees the
    /// same one. Sent only to an app that lists `user_agent` in `FEATURES`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
    /// What the browser actually fetched, when it differs from `url` or
    /// matters to the resolver: **memory-only evidence**, never the
    /// download's address, never persisted, logged or answered back. Sent
    /// only to an app that lists `observed` in `FEATURES`; with it, `url` is
    /// the address the browser was asked for (before any redirect).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed: Option<Observed>,
}

/// How the browser asked for what it observed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservedMethod {
    Get,
    /// A form's submission. Never repeated: such a download stays with the
    /// browser (`handoff_rejected` / `not_repeatable`).
    Post,
    /// Any other method; never repeated either.
    Other,
}

/// What the observed request was to the download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservedRelation {
    /// The browser's own download of the file.
    Download,
    /// The final response of a navigation.
    Navigation,
    /// A request a page made for itself (fetch, media element).
    Subresource,
    /// A streaming manifest a page loaded.
    Manifest,
}

/// Browser evidence for one handoff (Universal Resolver V3,
/// `voltget_core::source::BrowserEvidence`): the request that actually
/// served the bytes. Its URL is often a signed, expiring CDN address, so it
/// is held in memory only and used, never stored.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Observed {
    /// The URL the bytes came from, after redirects.
    pub final_url: String,
    pub method: ObservedMethod,
    pub relation: ObservedRelation,
    #[serde(default)]
    pub mime: Option<String>,
    #[serde(default)]
    pub total_bytes: Option<u64>,
    /// Cookies for `final_url`'s origin, checked against it like the
    /// handoff's own; used for that origin only.
    #[serde(default)]
    pub cookies: Vec<BrowserCookie>,
}

impl std::fmt::Debug for Observed {
    /// Neither the address nor any cookie: the kind of request and what came
    /// back.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Observed")
            .field("method", &self.method)
            .field("relation", &self.relation)
            .field("mime", &self.mime)
            .field("total_bytes", &self.total_bytes)
            .field("cookies", &self.cookies.len())
            .finish_non_exhaustive()
    }
}

impl Observed {
    /// The same rules as a download URL (and the resolver's evidence
    /// bound on its length), the same cookie rules, a bounded type. Returns
    /// the parsed final URL.
    pub fn validate(&self) -> Result<http::Uri, ValidationError> {
        if self.final_url.len() > validate::MAX_OBSERVED_URL_BYTES {
            return Err(ValidationError::TooLong { field: "observed url" });
        }
        let url = validate::download_url("observed url", &self.final_url)?;
        if let Some(m) = &self.mime {
            validate::short_text("observed mime type", m, validate::MAX_MIME_BYTES)?;
        }
        validate::cookie_header_for(&url, &self.cookies)?;
        Ok(url)
    }

    /// Whether VoltGet may make this request itself: only a `GET` is ever
    /// repeated.
    pub fn repeatable(&self) -> bool {
        self.method == ObservedMethod::Get
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffRef {
    pub handoff_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AddKind {
    /// A direct file URL.
    File,
    /// A page on a video site, resolved by VoltGet's media resolver.
    MediaPage,
    /// An HLS (`.m3u8`) or DASH (`.mpd`) manifest.
    Stream,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Quality {
    Best,
    P2160,
    P1440,
    P1080,
    P720,
    P480,
    P360,
    Audio,
    Mp3,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddItem {
    pub url: String,
    pub kind: AddKind,
    #[serde(default)]
    pub referrer: Option<String>,
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub quality: Option<Quality>,
    #[serde(default)]
    pub cookies: Vec<BrowserCookie>,
    /// As for [`Handoff::user_agent`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_agent: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Add {
    pub items: Vec<AddItem>,
    pub private: bool,
    /// Start immediately rather than queueing paused.
    pub start: bool,
    /// The user asked for these from the browser's menu ("Download with
    /// VoltGet", Owner Override 05): create nothing yet — VoltGet opens its
    /// Add Download window with the link filled in, for the user to see what
    /// it is and confirm. Sent only to an app that lists `review` in
    /// [`FEATURES`].
    #[serde(default, skip_serializing_if = "is_false")]
    pub review: bool,
}

impl Handoff {
    pub fn validate(&self) -> Result<http::Uri, ValidationError> {
        validate::uuid("handoff id", &self.handoff_id)?;
        let url = validate::download_url("url", &self.url)?;
        if let Some(r) = &self.referrer {
            validate::page_url("referrer", r)?;
        }
        if let Some(n) = &self.file_name {
            validate::file_name_hint(n)?;
        }
        if let Some(m) = &self.mime {
            validate::short_text("mime type", m, validate::MAX_MIME_BYTES)?;
        }
        if let Some(ua) = &self.user_agent {
            validate::user_agent(ua)?;
        }
        validate::cookie_header_for(&url, &self.cookies)?;
        if let Some(o) = &self.observed {
            o.validate()?;
        }
        Ok(url)
    }
}

impl AddItem {
    pub fn validate(&self) -> Result<http::Uri, ValidationError> {
        let url = validate::download_url("url", &self.url)?;
        if let Some(r) = &self.referrer {
            validate::page_url("referrer", r)?;
        }
        if let Some(n) = &self.file_name {
            validate::file_name_hint(n)?;
        }
        if let Some(ua) = &self.user_agent {
            validate::user_agent(ua)?;
        }
        validate::cookie_header_for(&url, &self.cookies)?;
        Ok(url)
    }
}

impl Add {
    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.items.is_empty() {
            return Err(ValidationError::Empty { field: "items" });
        }
        // Reviewed in VoltGet before anything exists: as many as a page has
        // links, up to what the Batch window takes (`review_many`, ENG-085).
        let most = if self.review { validate::MAX_REVIEW_ITEMS } else { validate::MAX_BATCH_ITEMS };
        if self.items.len() > most {
            return Err(ValidationError::TooMany { field: "items" });
        }
        Ok(())
    }
}

// ── responses ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResponseEnvelope {
    pub v: u32,
    /// Echo of the request id; empty when the request was unreadable.
    pub id: String,
    pub body: Response,
}

impl ResponseEnvelope {
    pub fn new(id: impl Into<String>, body: Response) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            id: id.into(),
            body,
        }
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        // Serialising these plain structs cannot fail.
        serde_json::to_vec(self).expect("response serialises")
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "data", rename_all = "snake_case", deny_unknown_fields)]
pub enum Response {
    HelloOk(HelloOk),
    PairPending(PairPending),
    Paired(Paired),
    PairDenied,
    PairExpired,
    Unpaired,
    /// Missing, wrong or revoked token: the extension must pair again.
    Unauthorized,
    Status(StatusOk),
    HandoffAccepted(HandoffAccepted),
    HandoffRejected(HandoffRejected),
    HandoffState(HandoffStateOk),
    HandoffReleased(HandoffReleased),
    Added(Added),
    /// A `client_state` report was recorded.
    ClientStateOk,
    /// VoltGet is not running and could not be started. Sent by the host.
    AppUnavailable,
    Error(ProtocolError),
    /// The answer to `media_analyze`: VoltGet's analysis, as the Core gives
    /// it (choices by id only; no address ever comes back).
    MediaAnalysis(MediaAnalysisOk),
    /// The answer to `media_download` and to a confirmed `add`.
    MediaQueued(MediaQueued),
    /// A usable answer to `media_analyze` before its last one: same id, and
    /// more to come.
    MediaProgress(MediaAnalysisOk),
    /// The answer to `media_cancel`.
    MediaCancelled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaAnalysisOk {
    pub analysis: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaQueued {
    /// The download, when it was created at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_id: Option<u64>,
    /// `shown`: VoltGet's confirmation is open; `held`: created, waiting for
    /// the user's answer about a plain-HTTP site; `started`: created and started.
    pub confirmation: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HelloOk {
    pub app_name: String,
    pub app_version: String,
    pub protocol: u32,
    /// Whether the `auth` sent with this hello is valid.
    pub paired: bool,
    /// Optional abilities; see [`FEATURES`]. Absent from an older app.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub features: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PairPending {
    pub pairing_id: String,
    /// Short code shown in both the popup and VoltGet, so the user can tell
    /// which request they are approving.
    pub code: String,
    pub expires_in_secs: u64,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Paired {
    pub token: String,
}

impl std::fmt::Debug for Paired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Paired { token: <redacted> }")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusOk {
    pub app_version: String,
    pub active: usize,
    pub queued: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffAccepted {
    pub handoff_id: String,
    pub download_id: u64,
    /// True when this handoff id was already accepted earlier.
    pub duplicate: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RejectReason {
    InvalidRequest,
    BlockedAddress,
    /// The user turned off handoffs from private windows.
    PrivateNotAllowed,
    /// Could not be persisted; the browser should keep the download.
    StoreFailure,
    /// The user turned off downloads from this browser in VoltGet.
    BrowserNotAccepted,
    /// The browser's request cannot be repeated (it was a form's `POST`):
    /// the download stays with the browser.
    NotRepeatable,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffRejected {
    pub handoff_id: String,
    pub reason: RejectReason,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffStateOk {
    pub handoff_id: String,
    /// The download created for this handoff, if it was ever accepted.
    pub download_id: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffReleased {
    pub handoff_id: String,
    /// False when there was nothing to release (unknown, or already finished).
    pub released: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AddResult {
    pub index: usize,
    pub download_id: Option<u64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Added {
    pub results: Vec<AddResult>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    BadFrame,
    BadRequest,
    UnsupportedVersion,
    Forbidden,
    RateLimited,
    Internal,
    /// The request was cancelled by `media_cancel`.
    Cancelled,
    /// Too many analyses at once on this connection.
    Busy,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtocolError {
    pub code: ErrorCode,
    pub message: String,
}

/// Parse and structurally validate a request frame.
///
/// On failure returns the request id when one could be recovered, so the
/// error can still be correlated by the sender. The message never echoes the
/// payload: it may contain cookies.
pub fn parse_request(bytes: &[u8]) -> Result<RequestEnvelope, (String, ProtocolError)> {
    let env: RequestEnvelope = match serde_json::from_slice(bytes) {
        Ok(e) => e,
        Err(e) => {
            let id = serde_json::from_slice::<serde_json::Value>(bytes)
                .ok()
                .and_then(|v| v.get("id").and_then(|i| i.as_str()).map(str::to_string))
                .filter(|id| validate::request_id(id).is_ok())
                .unwrap_or_default();
            return Err((
                id,
                ProtocolError {
                    code: ErrorCode::BadRequest,
                    message: format!("malformed request: {}", e.classify_str()),
                },
            ));
        }
    };
    if validate::request_id(&env.id).is_err() {
        return Err((
            String::new(),
            ProtocolError {
                code: ErrorCode::BadRequest,
                message: "invalid request id".into(),
            },
        ));
    }
    if env.v != PROTOCOL_VERSION {
        return Err((
            env.id,
            ProtocolError {
                code: ErrorCode::UnsupportedVersion,
                message: format!("protocol version {} is not supported; expected {PROTOCOL_VERSION}", env.v),
            },
        ));
    }
    if let Some(auth) = &env.auth {
        if validate::uuid("install id", &auth.install_id).is_err() || validate::token(&auth.token).is_err() {
            return Err((
                env.id,
                ProtocolError {
                    code: ErrorCode::BadRequest,
                    message: "malformed auth".into(),
                },
            ));
        }
    }
    Ok(env)
}

trait ClassifyStr {
    fn classify_str(&self) -> &'static str;
}

impl ClassifyStr for serde_json::Error {
    fn classify_str(&self) -> &'static str {
        match self.classify() {
            serde_json::error::Category::Io => "io",
            serde_json::error::Category::Syntax => "invalid JSON",
            serde_json::error::Category::Data => "unexpected shape",
            serde_json::error::Category::Eof => "truncated JSON",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const INSTALL: &str = "123e4567-e89b-42d3-a456-426614174000";

    #[test]
    fn a_handoff_round_trips_through_json() {
        let env = RequestEnvelope {
            v: 1,
            id: "r1".into(),
            launch: true,
            auth: Some(Auth {
                install_id: INSTALL.into(),
                token: "a".repeat(64),
            }),
            body: Request::Handoff(Box::new(Handoff {
                handoff_id: INSTALL.into(),
                url: "https://example.com/file.zip".into(),
                referrer: Some("https://example.com/page".into()),
                file_name: Some("file.zip".into()),
                mime: Some("application/zip".into()),
                total_bytes: Some(10),
                private: false,
                cookies: vec![],
                user_agent: Some("Mozilla/5.0 (Windows NT 10.0; Win64; x64) Chrome/153.0".into()),
                observed: None,
            })),
        };
        let bytes = serde_json::to_vec(&env).unwrap();
        assert_eq!(parse_request(&bytes).unwrap(), env);
    }

    #[test]
    fn newer_fields_are_optional_and_checked() {
        // An extension that sends no User-Agent (or an older one) still parses.
        let raw = format!(
            r#"{{"v":1,"id":"r","auth":{{"install_id":"{INSTALL}","token":"{}"}},"body":{{"type":"handoff","data":{{"handoff_id":"{INSTALL}","url":"https://example.com/f","private":false}}}}}}"#,
            "a".repeat(64)
        );
        let Request::Handoff(h) = parse_request(raw.as_bytes()).unwrap().body else { panic!() };
        assert_eq!(h.user_agent, None);
        let mut bad = h.clone();
        bad.user_agent = Some("Mozilla\r\nX-Injected: 1".into());
        assert!(bad.validate().is_err(), "a header value cannot carry a line break");
        bad.user_agent = Some("M".repeat(513));
        assert!(bad.validate().is_err());
        bad.user_agent = Some("Mozilla/5.0 (Windows NT 10.0) Firefox/140.0".into());
        assert!(bad.validate().is_ok());

        let state = r#"{"v":1,"id":"c","body":{"type":"client_state","data":{"incognito_allowed":false,"host_access":true}}}"#;
        let Request::ClientState(s) = parse_request(state.as_bytes()).unwrap().body else { panic!() };
        assert_eq!((s.incognito_allowed, s.host_access, s.file_urls_allowed), (Some(false), Some(true), None));
        assert!(Request::ClientState(s).requires_auth());
        assert!(parse_request(br#"{"v":1,"id":"c","body":{"type":"client_state","data":{"admin":true}}}"#).is_err());
        // What the app offers, so a new extension knows what it may send.
        assert!(FEATURES.contains(&"user_agent") && FEATURES.contains(&"client_state"));
    }

    #[test]
    fn a_review_may_carry_every_link_on_a_page_and_an_add_only_two_hundred() {
        let item = |i: usize| AddItem {
            url: format!("https://cdn.example/f{i}.zip"),
            kind: AddKind::File,
            referrer: None,
            cookies: Vec::new(),
            file_name: None,
            quality: None,
            user_agent: None,
        };
        let add = |n: usize, review: bool| Add { items: (0..n).map(item).collect(), private: false, start: false, review };
        assert!(add(validate::MAX_BATCH_ITEMS, false).validate().is_ok());
        assert!(add(validate::MAX_BATCH_ITEMS + 1, false).validate().is_err(), "an add that creates keeps its limit");
        assert!(add(validate::MAX_REVIEW_ITEMS, true).validate().is_ok());
        assert!(add(validate::MAX_REVIEW_ITEMS + 1, true).validate().is_err());
        assert!(FEATURES.contains(&"review_many"));
    }

    #[test]
    fn an_add_from_the_menu_asks_for_review_and_an_older_add_still_parses() {
        let item = r#"{"url":"https://cdn.example.com/a.zip","kind":"file","referrer":null,"file_name":null,"quality":null}"#;
        let old = format!(r#"{{"v":1,"id":"a","body":{{"type":"add","data":{{"items":[{item}],"private":false,"start":true}}}}}}"#);
        let Request::Add(a) = parse_request(old.as_bytes()).unwrap().body else { panic!() };
        assert!(!a.review, "absent: add as before");
        // Not sent when false: an app without `review` never sees the field.
        assert!(!serde_json::to_string(&a).unwrap().contains("review"));
        let new = format!(r#"{{"v":1,"id":"a","body":{{"type":"add","data":{{"items":[{item}],"private":false,"start":true,"review":true}}}}}}"#);
        let Request::Add(a) = parse_request(new.as_bytes()).unwrap().body else { panic!() };
        assert!(a.review);
        assert!(serde_json::to_string(&a).unwrap().contains(r#""review":true"#));
        assert!(FEATURES.contains(&"review"));
    }

    #[test]
    fn unknown_fields_are_refused_at_every_level() {
        for raw in [
            r#"{"v":1,"id":"r","body":{"type":"status"},"extra":1}"#,
            r#"{"v":1,"id":"r","body":{"type":"status","data":null,"x":1}}"#,
            r#"{"v":1,"id":"r","body":{"type":"handoff_status","data":{"handoff_id":"x","path":"C:/"}}}"#,
            r#"{"v":1,"id":"r","body":{"type":"run_command","data":{"cmd":"calc"}}}"#,
        ] {
            assert!(parse_request(raw.as_bytes()).is_err(), "{raw}");
        }
        // The minimal valid form parses.
        parse_request(br#"{"v":1,"id":"r","body":{"type":"status"}}"#).unwrap();
    }

    #[test]
    fn errors_keep_the_id_but_never_echo_the_payload() {
        let raw = br#"{"v":1,"id":"r9","body":{"type":"handoff","data":{"cookie_secret":"hunter2"}}}"#;
        let (id, err) = parse_request(raw).unwrap_err();
        assert_eq!(id, "r9");
        assert!(!err.message.contains("hunter2"), "{}", err.message);
        assert!(!err.message.contains("cookie_secret"), "{}", err.message);
    }

    #[test]
    fn version_and_auth_shape_are_checked() {
        let (_, e) = parse_request(br#"{"v":2,"id":"r","body":{"type":"status"}}"#).unwrap_err();
        assert_eq!(e.code, ErrorCode::UnsupportedVersion);
        let raw = format!(r#"{{"v":1,"id":"r","auth":{{"install_id":"{INSTALL}","token":"short"}},"body":{{"type":"status"}}}}"#);
        assert_eq!(parse_request(raw.as_bytes()).unwrap_err().1.code, ErrorCode::BadRequest);
        let (id, _) = parse_request(br#"{"v":1,"id":"bad id!","body":{"type":"status"}}"#).unwrap_err();
        assert_eq!(id, "", "an invalid id is not echoed");
    }

    #[test]
    fn only_bootstrap_requests_skip_auth() {
        let client = ClientInfo {
            browser: BrowserKind::Brave,
            browser_version: "153".into(),
            extension_version: "3.0.0".into(),
            install_id: INSTALL.into(),
        };
        assert!(!Request::Hello(Hello { client: client.clone() }).requires_auth());
        assert!(!Request::PairRequest(PairRequest { client }).requires_auth());
        assert!(Request::Status.requires_auth());
        assert!(Request::Unpair.requires_auth());
        assert!(Request::HandoffRelease(HandoffRef { handoff_id: INSTALL.into() }).requires_auth());
    }

    #[test]
    fn secrets_are_redacted_in_debug_output() {
        let a = Auth {
            install_id: INSTALL.into(),
            token: "f".repeat(64),
        };
        assert!(!format!("{a:?}").contains(&"f".repeat(64)));
        let p = Paired { token: "e".repeat(64) };
        assert!(!format!("{p:?}").contains(&"e".repeat(64)));
    }
}
