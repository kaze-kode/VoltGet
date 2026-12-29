// SPDX-License-Identifier: AGPL-3.0-only
//! Download pages, read generically: what links a page offers, and which of
//! them, if any, is the file.
//!
//! A page is untrusted input. It is read by a small bounded scanner, not a
//! browser: no script runs, nothing is fetched while reading, and every limit
//! (page size, tags, candidates, attribute and URL lengths) is fixed. What it
//! finds are *candidates*, each with the structural facts about it that the
//! page states: an anchor with a `download` attribute, a confirmation form, a
//! refresh, a data attribute holding a link. Nothing here decides; scoring
//! ([`score`]) orders them, and the resolver probes the best few before any is
//! trusted (`source::universal`).
//!
//! The signals are about behaviour and structure, not wording: a link's file
//! name and extension against the file expected, an identifier of the file
//! carried from the download's own address into the link, the `download`
//! attribute, the site it is on. Words are read only as a small, multilingual
//! hint, never on their own.

use http::Uri;

/// The most of a page read.
pub const MAX_PAGE: usize = 4 * 1024 * 1024;
/// Tags looked at before the rest of a page is ignored.
const MAX_TAGS: usize = 200_000;
/// Candidates kept from one page.
const MAX_CANDIDATES: usize = 400;
/// A link longer than this is not one worth following.
const MAX_URL: usize = 4096;
/// Attribute values longer than this are skipped (inline data, not links).
const MAX_ATTR: usize = 16 * 1024;
/// Label text kept per candidate.
const MAX_LABEL: usize = 256;
/// Inputs of one form.
const MAX_INPUTS: usize = 64;
/// Visible text counted, at most.
pub const MAX_TEXT_COUNTED: usize = 64 * 1024;
/// Less visible text than this, with scripts and no link: an application
/// shell ([`PageFacts::script_shell`]).
pub const SHELL_TEXT: usize = 80;

impl PageFacts {
    /// The page shows its content only by running its scripts: it says so
    /// (`<noscript>`), or it is scripts and almost no text. Asked only when
    /// the page offered no link at all.
    pub fn script_shell(&self) -> bool {
        self.noscript || (self.scripts > 0 && self.text_len < SHELL_TEXT)
    }
}

fn count_text(facts: &mut PageFacts, text: &str) {
    if facts.text_len < MAX_TEXT_COUNTED {
        facts.text_len = (facts.text_len + text.bytes().filter(|b| !b.is_ascii_whitespace()).count()).min(MAX_TEXT_COUNTED);
    }
}

/// Where on the page a candidate was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Found {
    /// `<a href>`.
    Anchor,
    /// A `GET` form, as its submission would request it: a confirmation step.
    Form,
    /// `<meta http-equiv="refresh" content="…; url=…">`: the page itself
    /// sending the browser on.
    Refresh,
    /// A `data-*` attribute holding a link, plain or base64.
    Attribute,
    /// An `<iframe src>`: some pages start a download in a hidden frame.
    Frame,
    /// A quoted absolute URL inside a script. The weakest source.
    Script,
    /// The source of a `<video>`, `<audio>` or `<source>` element, or a page's
    /// declared media (`og:video`, `og:audio`): the page playing the file.
    Media,
    /// A URL-valued field of a JSON answer (an API's reply where a file was
    /// expected), found by [`scan_json`].
    Json,
}

/// One link a page offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// Absolute `http`/`https`, no fragment.
    pub url: String,
    pub found: Found,
    /// The anchor had a `download` attribute.
    pub download_attr: bool,
    /// Its text, `title`, `aria-label` or submit value, lowercased and
    /// bounded: compared with the file's name, and read for a few
    /// multilingual words.
    pub label: String,
    /// Its `id`, `class` or `name` mark it as the page's download control.
    pub marked: bool,
}

/// What a page says, as far as finding the file goes.
#[derive(Debug, Clone, Default)]
pub struct PageFacts {
    pub candidates: Vec<Candidate>,
    /// A password field: a sign-in page, not a download page.
    pub password_field: bool,
    /// A human check (an element carrying a `data-sitekey`, the attribute
    /// every interactive challenge widget is configured by). VoltGet never
    /// answers one: the browser is the way through.
    pub human_check: bool,
    /// A form that posts and presents itself as the download (marked as the
    /// download control, or labelled with a word for "download"): the file is
    /// given only in answer to a submission VoltGet does not make for anyone.
    pub post_download_form: bool,
    /// A `<noscript>` element: the page says what it is without its scripts.
    /// With no link on it, the file is put there by a script.
    pub noscript: bool,
    /// Script elements (external or inline; not the data a page carries for
    /// its scripts).
    pub scripts: usize,
    /// Visible text, in non-blank bytes outside tags, scripts and styles
    /// (counted up to [`MAX_TEXT_COUNTED`]). A page of scripts and almost no
    /// text is an application shell: its content, the file's link included,
    /// is drawn by a script.
    pub text_len: usize,
    /// A limit was reached; the rest of the page was not read.
    pub truncated: bool,
}

/// Read `html`, served at `base`, for the links it offers.
pub fn scan(html: &str, base: &Uri) -> PageFacts {
    scan_page(html, base, &mut Declared::default())
}

/// A page (or, `json`, an API's JSON reply) read for the links it offers
/// ([`scan`], [`scan_json`]) and for what it declares about them
/// ([`Declared`]): what the resolver reads a page with.
pub fn read(text: &str, base: &Uri, json: bool) -> (PageFacts, Declared) {
    let mut declared = Declared::default();
    let facts = if json { scan_json_into(text, base, &mut declared) } else { scan_page(text, base, &mut declared) };
    (facts, declared)
}

/// What a page or an API states about a link it offers, beside the link:
/// today the file's length in bytes (`"size": 1048576` next to
/// `"url": …`), as a JSON answer or the data a page carries for its scripts
/// writes it.
///
/// A statement, never trusted on its own: it counts only when the probe of
/// the link serves exactly that many bytes, and then as a strong sign that
/// the link is the file the object describes. A length that disagrees is
/// ignored, not held against the link: an API may count in kilobytes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Declared {
    sizes: Vec<(String, u64)>,
}

impl Declared {
    /// The length declared for `url`, when every statement about it agrees.
    pub fn size_of(&self, url: &str) -> Option<u64> {
        let mut said = self.sizes.iter().filter(|(u, _)| u == url).map(|(_, s)| *s);
        let first = said.next()?;
        said.all(|s| s == first).then_some(first)
    }

    pub fn is_empty(&self) -> bool {
        self.sizes.is_empty()
    }

    fn note(&mut self, url: &str, size: u64) {
        if self.sizes.len() < MAX_CANDIDATES {
            self.sizes.push((url.to_string(), size));
        }
    }
}

/// Keys a JSON object states its file's length in bytes under. Not
/// `length` or `duration`: a media object's length is a time.
const SIZE_KEYS: &[&str] = &["size", "filesize", "file_size", "fileSize", "bytes", "size_bytes", "sizeBytes", "byteSize", "contentLength", "content_length", "contentSize"];

/// The length in bytes a JSON object declares for its file: a whole number
/// (or a string of digits) under one of [`SIZE_KEYS`], all of them agreeing.
/// `"12 MB"`, a fraction, zero or disagreeing keys declare nothing.
fn declared_size(map: &serde_json::Map<String, serde_json::Value>) -> Option<u64> {
    let mut found: Option<u64> = None;
    for k in SIZE_KEYS {
        let n = match map.get(*k) {
            Some(serde_json::Value::Number(n)) => n.as_u64(),
            Some(serde_json::Value::String(t)) if !t.is_empty() && t.len() <= 20 && t.bytes().all(|b| b.is_ascii_digit()) => t.parse().ok(),
            _ => continue,
        };
        let n = n.filter(|n| *n > 0)?;
        if found.is_some_and(|f| f != n) {
            return None;
        }
        found = Some(n);
    }
    found
}

fn scan_page(html: &str, base: &Uri, declared: &mut Declared) -> PageFacts {
    let html = if html.len() > MAX_PAGE { &html[..floor_char_boundary(html, MAX_PAGE)] } else { html };
    let bytes = html.as_bytes();
    let mut facts = PageFacts::default();
    let mut base = base.clone();
    let mut base_set = false;
    let mut anchor: Option<usize> = None;
    let mut form: Option<Form> = None;
    let mut tags = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        let Some(lt) = memchr(b'<', &bytes[i..]).map(|p| p + i) else {
            count_text(&mut facts, &html[i..]);
            if let Some(a) = anchor {
                push_label(&mut facts.candidates[a].label, &html[i..]);
            }
            break;
        };
        count_text(&mut facts, &html[i..lt]);
        if let Some(a) = anchor {
            push_label(&mut facts.candidates[a].label, &html[i..lt]);
        }
        i = lt + 1;
        tags += 1;
        if tags > MAX_TAGS || facts.candidates.len() >= MAX_CANDIDATES {
            facts.truncated = true;
            break;
        }
        // A comment, a doctype or a processing instruction.
        if html[i..].starts_with("!--") {
            i = find(html, i + 3, "-->").map(|p| p + 3).unwrap_or(bytes.len());
            continue;
        }
        if bytes.get(i).is_some_and(|b| *b == b'!' || *b == b'?') {
            i = memchr(b'>', &bytes[i..]).map(|p| p + i + 1).unwrap_or(bytes.len());
            continue;
        }
        let closing = bytes.get(i) == Some(&b'/');
        if closing {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'-') {
            i += 1;
        }
        if i == name_start {
            continue;
        }
        let name = html[name_start..i].to_ascii_lowercase();
        let (attrs, end) = parse_attrs(html, i);
        i = end;

        if closing {
            match name.as_str() {
                "a" => anchor = None,
                "form" => {
                    if let Some(f) = form.take() {
                        f.finish(&base, &mut facts);
                    }
                }
                _ => {}
            }
            continue;
        }

        let attr = |n: &str| attrs.iter().find(|(k, _)| k == n).map(|(_, v)| v.as_str());
        let marked = ["id", "class", "name"].iter().any(|k| attr(k).is_some_and(marks_download));
        let mut label = String::new();
        for k in ["aria-label", "title", "value"] {
            if let Some(v) = attr(k) {
                push_label(&mut label, v);
            }
        }

        match name.as_str() {
            "noscript" => facts.noscript = true,
            "base" if !base_set => {
                if let Some(u) = attr("href").and_then(|h| absolute(&base, h)) {
                    if let Ok(parsed) = u.parse() {
                        base = parsed;
                    }
                }
                base_set = true;
            }
            "a" => {
                anchor = None;
                if let Some(url) = attr("href").and_then(|h| absolute(&base, h)) {
                    let download_attr = attrs.iter().any(|(k, _)| k == "download");
                    if let Some(named) = attr("download").filter(|v| !v.trim().is_empty()) {
                        push_label(&mut label, named);
                    }
                    anchor = Some(add(&mut facts, Candidate { url, found: Found::Anchor, download_attr, label: label.clone(), marked }));
                }
            }
            "form" => {
                if let Some(f) = form.take() {
                    f.finish(&base, &mut facts);
                }
                let get = attr("method").is_none_or(|m| m.trim().eq_ignore_ascii_case("get"));
                form = Some(Form { action: attr("action").unwrap_or("").to_string(), get, inputs: Vec::new(), needs_input: false, label: label.clone(), marked });
            }
            "input" => {
                let kind = attr("type").unwrap_or("text").trim().to_ascii_lowercase();
                if kind == "password" {
                    facts.password_field = true;
                    if let Some(f) = form.as_mut() {
                        f.needs_input = true;
                    }
                }
                if let Some(f) = form.as_mut() {
                    match kind.as_str() {
                        "hidden" => {
                            if let Some(n) = attr("name") {
                                if f.inputs.len() < MAX_INPUTS {
                                    f.inputs.push((n.to_string(), attr("value").unwrap_or("").to_string()));
                                }
                            }
                        }
                        "submit" | "button" | "image" => {
                            push_label(&mut f.label, &label);
                            f.marked |= marked;
                        }
                        // A field the person would have to fill in: not a
                        // confirmation step VoltGet may submit for them.
                        "checkbox" | "radio" => {}
                        _ => f.needs_input = true,
                    }
                }
            }
            "select" | "textarea" => {
                if let Some(f) = form.as_mut() {
                    f.needs_input = true;
                }
            }
            "button" => {
                if let Some(f) = form.as_mut() {
                    push_label(&mut f.label, &label);
                    f.marked |= marked;
                }
            }
            "meta" => {
                if attr("http-equiv").is_some_and(|v| v.trim().eq_ignore_ascii_case("refresh")) {
                    if let Some(url) = attr("content").and_then(refresh_target).and_then(|t| absolute(&base, t)) {
                        add(&mut facts, Candidate { url, found: Found::Refresh, download_attr: false, label: label.clone(), marked });
                    }
                }
                // The media a page declares it plays (Open Graph). An
                // `og:video` that is a player page, not a file, is found out
                // by the probe like any other candidate.
                let declared = attr("property").or_else(|| attr("name")).map(|p| p.trim().to_ascii_lowercase());
                if declared.as_deref().is_some_and(|p| matches!(p, "og:video" | "og:video:url" | "og:video:secure_url" | "og:audio" | "og:audio:url" | "og:audio:secure_url")) {
                    if let Some(url) = attr("content").and_then(|c| absolute(&base, c)) {
                        add(&mut facts, Candidate { url, found: Found::Media, download_attr: false, label: label.clone(), marked });
                    }
                }
            }
            "iframe" => {
                if let Some(url) = attr("src").and_then(|s| absolute(&base, s)) {
                    add(&mut facts, Candidate { url, found: Found::Frame, download_attr: false, label: label.clone(), marked });
                }
            }
            // The file the page itself plays.
            "video" | "audio" | "source" => {
                if let Some(url) = attr("src").and_then(|s| absolute(&base, s)) {
                    add(&mut facts, Candidate { url, found: Found::Media, download_attr: false, label: label.clone(), marked });
                }
            }
            "script" | "style" => {
                let close = format!("</{name}");
                let body_end = find_ci(html, i, &close).unwrap_or(bytes.len());
                if name == "script" && attr("src").is_some() {
                    facts.scripts += 1;
                }
                if name == "script" && attr("src").is_none() {
                    let text = &html[i..body_end];
                    // Data a page carries for its scripts (`application/json`,
                    // `application/ld+json`): read as an API's answer is, its
                    // keys saying which value is the file.
                    let data = attr("type").is_some_and(crate::source::classify::is_json_type);
                    if !data {
                        facts.scripts += 1;
                    }
                    let from_data = if data { scan_json_into(text, &base, declared).candidates } else { Vec::new() };
                    if !from_data.is_empty() {
                        for c in from_data {
                            if facts.candidates.len() >= MAX_CANDIDATES {
                                break;
                            }
                            add(&mut facts, c);
                        }
                    } else {
                        for url in script_urls(text) {
                            if facts.candidates.len() >= MAX_CANDIDATES {
                                break;
                            }
                            if let Some(url) = absolute(&base, &url) {
                                add(&mut facts, Candidate { url, found: Found::Script, download_attr: false, label: String::new(), marked: false });
                            }
                        }
                    }
                }
                i = memchr(b'>', &bytes[body_end.min(bytes.len())..]).map(|p| p + body_end + 1).unwrap_or(bytes.len());
                continue;
            }
            _ => {}
        }

        // A link kept in a data attribute, on any element: plain, or written
        // in base64 so a crawler does not see it.
        if attrs.iter().any(|(k, _)| k == "data-sitekey") {
            facts.human_check = true;
        }
        for (k, v) in &attrs {
            if !k.starts_with("data-") || !["url", "href", "link", "download", "file"].iter().any(|w| k.contains(w)) {
                continue;
            }
            // A value only counts as a link written plainly when it looks like
            // one; anything else may be base64.
            let plain = ["http://", "https://", "//", "/"].iter().any(|p| v.trim_start().starts_with(p));
            let url = if plain { absolute(&base, v) } else { decode_base64_url(v).and_then(|d| absolute(&base, &d)) };
            if let Some(url) = url {
                add(&mut facts, Candidate { url, found: Found::Attribute, download_attr: false, label: label.clone(), marked });
            }
        }
    }
    if let Some(f) = form.take() {
        f.finish(&base, &mut facts);
    }
    facts
}

struct Form {
    action: String,
    get: bool,
    inputs: Vec<(String, String)>,
    /// A field someone would have to fill in: a password, a text box, a
    /// choice.
    needs_input: bool,
    label: String,
    marked: bool,
}

impl Form {
    /// A `GET` form with nothing to fill in, as submitting it would request
    /// it. A form that posts, or asks for anything, is not VoltGet's to
    /// submit.
    fn finish(self, base: &Uri, facts: &mut PageFacts) {
        if !self.get {
            if self.marked || DOWNLOAD_WORDS.iter().any(|w| self.label.contains(w)) {
                facts.post_download_form = true;
            }
            return;
        }
        if self.needs_input {
            return;
        }
        let Some(action) = absolute(base, if self.action.trim().is_empty() { "" } else { &self.action }).or_else(|| strip_fragment(&base.to_string())) else {
            return;
        };
        // Submitting a GET form replaces the action's query with its fields.
        let path = action.split('?').next().unwrap_or(&action).to_string();
        let query: Vec<String> = self.inputs.iter().map(|(k, v)| format!("{}={}", form_encode(k), form_encode(v))).collect();
        let url = if query.is_empty() { path } else { format!("{path}?{}", query.join("&")) };
        if url.len() <= MAX_URL && url.parse::<Uri>().is_ok() {
            add(facts, Candidate { url, found: Found::Form, download_attr: false, label: self.label, marked: self.marked });
        }
    }
}

/// Add a candidate, or fold it into the same link found before. Returns its
/// index.
fn add(facts: &mut PageFacts, c: Candidate) -> usize {
    if let Some(i) = facts.candidates.iter().position(|x| x.url == c.url) {
        let x = &mut facts.candidates[i];
        x.download_attr |= c.download_attr;
        x.marked |= c.marked;
        push_label(&mut x.label, &c.label);
        // The strongest way it was offered is the one it is judged by.
        if rank(c.found) > rank(x.found) {
            x.found = c.found;
        }
        return i;
    }
    facts.candidates.push(c);
    facts.candidates.len() - 1
}

fn rank(f: Found) -> u8 {
    match f {
        Found::Script => 0,
        Found::Json => 1,
        Found::Frame => 1,
        Found::Attribute => 2,
        Found::Media => 3,
        Found::Anchor => 3,
        Found::Form => 4,
        Found::Refresh => 5,
    }
}

/// The most JSON values looked at in one answer.
const MAX_JSON_NODES: usize = 20_000;
/// How deep a JSON answer is followed.
const MAX_JSON_DEPTH: usize = 32;

/// Read a JSON answer, served at `base`, for the links it offers: an API that
/// answers a file's address with where to fetch it (`{"download_url": ...}`,
/// `{"files": [{"name": ..., "url": ...}]}`), the shape every API has some
/// form of, under no site's name.
///
/// Bounded like [`scan`]: at most [`MAX_PAGE`] of text (more is not read at
/// all), [`MAX_JSON_DEPTH`] levels, [`MAX_JSON_NODES`] values and
/// [`MAX_CANDIDATES`] links. Only string values that are absolute
/// `http`/`https` URLs, or a relative one under a key that says it is a link,
/// are candidates; a candidate is never more than that: it is scored, probed
/// and verified like a link on a page. A key with "download" in it counts as
/// the API saying so, as a `download` attribute does on a page; the object's
/// `name`, `filename` or `title` is the candidate's label, compared with the
/// file's name.
pub fn scan_json(text: &str, base: &Uri) -> PageFacts {
    scan_json_into(text, base, &mut Declared::default())
}

fn scan_json_into(text: &str, base: &Uri, declared: &mut Declared) -> PageFacts {
    let mut facts = PageFacts::default();
    if text.len() > MAX_PAGE {
        facts.truncated = true;
        return facts;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else { return facts };
    let mut nodes = 0usize;
    walk_json(&value, None, base, 0, &mut nodes, &mut facts, declared);
    facts
}

fn walk_json(v: &serde_json::Value, key: Option<&str>, base: &Uri, depth: usize, nodes: &mut usize, facts: &mut PageFacts, declared: &mut Declared) {
    *nodes += 1;
    if depth > MAX_JSON_DEPTH || *nodes > MAX_JSON_NODES || facts.candidates.len() >= MAX_CANDIDATES {
        facts.truncated = true;
        return;
    }
    match v {
        serde_json::Value::Array(items) => {
            for item in items {
                walk_json(item, key, base, depth + 1, nodes, facts, declared);
            }
        }
        serde_json::Value::Object(map) => {
            // What the object calls the file it describes.
            let mut label = String::new();
            for k in ["name", "filename", "file_name", "fileName", "title"] {
                if let Some(serde_json::Value::String(n)) = map.get(k) {
                    push_label(&mut label, n);
                }
            }
            // And how long it says that file is.
            let size = declared_size(map);
            for (k, item) in map {
                match item {
                    serde_json::Value::String(text) => {
                        *nodes += 1;
                        if let Some(url) = json_link(base, k, text) {
                            let download_attr = names_the_file(k);
                            if facts.candidates.len() < MAX_CANDIDATES {
                                if let Some(size) = size {
                                    declared.note(&url, size);
                                }
                                add(facts, Candidate { url, found: Found::Json, download_attr, label: label.clone(), marked: false });
                            }
                        }
                    }
                    other => walk_json(other, Some(k), base, depth + 1, nodes, facts, declared),
                }
            }
        }
        serde_json::Value::String(text) => {
            if let Some(url) = json_link(base, key.unwrap_or(""), text) {
                let download_attr = key.is_some_and(names_the_file);
                add(facts, Candidate { url, found: Found::Json, download_attr, label: String::new(), marked: false });
            }
        }
        _ => {}
    }
}

/// A key saying its value is the file itself: one with "download" in it, or
/// `contentUrl` (the structured-data vocabulary's "the bytes of this media
/// object", as pages declare their files in `application/ld+json`).
fn names_the_file(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    k.contains("download") || k == "contenturl" || k == "content_url"
}

/// An HTTP `Refresh` header (`5; url=/get/7`) sending the browser on from
/// the page it came with: the same instruction as a `<meta http-equiv>`
/// refresh, so the same kind of candidate.
pub fn add_refresh_header(facts: &mut PageFacts, base: &Uri, value: &str) {
    if facts.candidates.len() >= MAX_CANDIDATES {
        return;
    }
    if let Some(url) = refresh_target(value).and_then(|t| absolute(base, t)) {
        add(facts, Candidate { url, found: Found::Refresh, download_attr: false, label: String::new(), marked: false });
    }
}

/// A JSON string as a link: an absolute `http`/`https` URL, or a relative
/// one (`/files/1/get`) under a key that names a link.
fn json_link(base: &Uri, key: &str, text: &str) -> Option<String> {
    let t = text.trim();
    if t.starts_with("https://") || t.starts_with("http://") {
        return absolute(base, t);
    }
    let k = key.to_ascii_lowercase();
    let names_a_link = ["url", "uri", "href", "link", "location", "src", "download"].iter().any(|w| k.contains(w));
    if names_a_link && (t.starts_with('/') || t.starts_with("./")) {
        absolute(base, t)
    } else {
        None
    }
}

/// `href`-like value, made absolute against `base`: `http`/`https` only,
/// fragment dropped, bounded. `javascript:`, `data:`, `file:`, `blob:`,
/// `mailto:` and every other scheme are refused, as is anything that does not
/// parse as a URI.
pub fn absolute(base: &Uri, value: &str) -> Option<String> {
    let v = decode_entities(value.trim());
    let v = v.trim();
    if v.is_empty() || v.len() > MAX_URL || v.starts_with('#') || v.chars().any(|c| c.is_control() || c == ' ') {
        return None;
    }
    let v = v.split('#').next().unwrap_or("");
    let url = if let Some(q) = v.strip_prefix('?') {
        format!("{}://{}{}?{q}", base.scheme_str()?, base.authority()?.as_str(), base.path())
    } else {
        crate::probe::http::resolve_redirect(base, v).ok()?.to_string()
    };
    let parsed: Uri = url.parse().ok()?;
    matches!(parsed.scheme_str(), Some("http" | "https")).then_some(())?;
    parsed.host().filter(|h| !h.is_empty())?;
    (url.len() <= MAX_URL).then_some(url)
}

fn strip_fragment(s: &str) -> Option<String> {
    Some(s.split('#').next()?.to_string())
}

/// `0; url=https://…`, `5;URL='…'`: the target of a refresh.
fn refresh_target(content: &str) -> Option<&str> {
    let lower = content.to_ascii_lowercase();
    let at = lower.find("url")?;
    let rest = content[at + 3..].trim_start();
    let rest = rest.strip_prefix('=')?.trim();
    Some(rest.trim_matches(|c| c == '\'' || c == '"'))
}

/// Quoted absolute URLs in a script's text, JSON-escaped slashes undone.
/// At most a few dozen.
fn script_urls(js: &str) -> Vec<String> {
    let mut out = Vec::new();
    for quote in ['"', '\''] {
        let mut rest = js;
        while let Some(at) = rest.find(quote) {
            rest = &rest[at + 1..];
            let Some(end) = rest.find(quote) else { break };
            let s = &rest[..end];
            rest = &rest[end + 1..];
            let s = s.replace("\\/", "/");
            if (s.starts_with("https://") || s.starts_with("http://")) && s.len() <= MAX_URL {
                out.push(s);
                if out.len() >= 64 {
                    return out;
                }
            }
        }
    }
    out
}

fn decode_base64_url(v: &str) -> Option<String> {
    let v = v.trim();
    if v.len() < 16 || v.len() > MAX_URL * 2 || !v.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_')) {
        return None;
    }
    let bytes = base64_decode(v)?;
    let s = String::from_utf8(bytes).ok()?;
    (s.starts_with("https://") || s.starts_with("http://")).then_some(s)
}

/// Standard or URL-safe base64, padding optional.
fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0u32;
    for b in s.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => return None,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// Attributes of a tag starting at `i` (just past its name), and where the
/// tag ends. Malformed input ends the tag early rather than running on.
fn parse_attrs(html: &str, mut i: usize) -> (Vec<(String, String)>, usize) {
    let b = html.as_bytes();
    let mut attrs = Vec::new();
    loop {
        while i < b.len() && (b[i].is_ascii_whitespace() || b[i] == b'/') {
            i += 1;
        }
        if i >= b.len() {
            return (attrs, i);
        }
        if b[i] == b'>' {
            return (attrs, i + 1);
        }
        let ns = i;
        while i < b.len() && !b[i].is_ascii_whitespace() && !matches!(b[i], b'=' | b'>' | b'/') {
            i += 1;
        }
        let name = html[ns..i].to_ascii_lowercase();
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < b.len() && b[i] == b'=' {
            i += 1;
            while i < b.len() && b[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < b.len() && (b[i] == b'"' || b[i] == b'\'') {
                let q = b[i];
                let vs = i + 1;
                let ve = memchr(q, &b[vs..]).map(|p| p + vs).unwrap_or(b.len());
                if ve - vs <= MAX_ATTR {
                    value = decode_entities(&html[vs..ve]);
                }
                i = (ve + 1).min(b.len());
            } else {
                let vs = i;
                while i < b.len() && !b[i].is_ascii_whitespace() && b[i] != b'>' {
                    i += 1;
                }
                if i - vs <= MAX_ATTR {
                    value = decode_entities(&html[vs..i]);
                }
            }
        }
        if !name.is_empty() && attrs.len() < 64 {
            attrs.push((name, value));
        }
    }
}

/// The few entities links are written with.
fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        // At most 12 bytes on, cut back to a character's start: page text is
        // not ASCII (audit run 3: "Q&Aよくある質問" panicked here).
        let mut lim = rest.len().min(12);
        while !rest.is_char_boundary(lim) {
            lim -= 1;
        }
        let end = rest[..lim].find(';');
        let decoded = end.and_then(|e| {
            let ent = &rest[1..e];
            let c = match ent {
                "amp" => Some('&'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "nbsp" => Some(' '),
                _ if ent.starts_with("#x") || ent.starts_with("#X") => u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32),
                _ if ent.starts_with('#') => ent[1..].parse::<u32>().ok().and_then(char::from_u32),
                _ => None,
            };
            c.map(|c| (c, e))
        });
        match decoded {
            Some((c, e)) => {
                out.push(c);
                rest = &rest[e + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn push_label(label: &mut String, text: &str) {
    if label.len() >= MAX_LABEL {
        return;
    }
    let text = decode_entities(text);
    for word in text.split_whitespace() {
        if label.len() + word.len() + 1 > MAX_LABEL {
            break;
        }
        if !label.is_empty() {
            label.push(' ');
        }
        label.push_str(&word.to_lowercase());
    }
}

/// An `id`, `class` or `name` that marks the page's download control.
fn marks_download(v: &str) -> bool {
    v.split(|c: char| !c.is_ascii_alphanumeric())
        .any(|t| {
            let t = t.to_ascii_lowercase();
            t.starts_with("download") || t == "dl" || t == "dlbutton" || t == "dlbtn"
        })
        || v.to_ascii_lowercase().contains("downloadbutton")
}

/// Words that mean "download" in the languages VoltGet speaks. A weak hint:
/// a label is never enough on its own.
const DOWNLOAD_WORDS: &[&str] = &[
    "download", "descargar", "descarga", "télécharger", "telecharger", "herunterladen", "scarica", "baixar", "transferir", "downloaden",
    "pobierz", "stáhnout", "stahnout", "descărcare", "descarca", "indir", "скачать", "завантажити", "λήψη", "تحميل", "تنزيل", "دانلود",
    "डाउनलोड", "ดาวน์โหลด", "下载", "下載", "ダウンロード", "다운로드", "unduh", "tải xuống", "tai xuong",
];

fn memchr(needle: u8, hay: &[u8]) -> Option<usize> {
    hay.iter().position(|b| *b == needle)
}

fn find(s: &str, from: usize, needle: &str) -> Option<usize> {
    s.get(from..)?.find(needle).map(|p| p + from)
}

/// Case-insensitive find of an ASCII needle.
fn find_ci(s: &str, from: usize, needle: &str) -> Option<usize> {
    let hay = s.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || from >= hay.len() {
        return None;
    }
    (from..=hay.len().saturating_sub(n.len())).find(|&i| hay[i..i + n.len()].eq_ignore_ascii_case(n))
}

fn floor_char_boundary(s: &str, mut i: usize) -> usize {
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn form_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ── scoring ────────────────────────────────────────────────────────────────

/// What is known about the file being looked for. Every field is optional:
/// a new download may know only its address.
#[derive(Debug, Clone, Default)]
pub struct Hints {
    /// Its file name, when the address, the download or the browser names it.
    pub file_name: Option<String>,
    /// Its length, when a download of it has begun.
    pub size: Option<u64>,
    /// Distinctive tokens of the download's own address (a file key, an id)
    /// that a link to the same file is likely to carry. See [`identifiers`].
    pub identifiers: Vec<String>,
    /// Sites (registrable domains, roughly) the download already belongs to:
    /// its address's and its page's.
    pub sites: Vec<String>,
    /// Links known not to be the answer: the one just turned away.
    pub exclude: Vec<String>,
}

/// Every reason a candidate scored as it did, for tests and the log. Never
/// includes the link.
pub type Reasons = Vec<&'static str>;

/// A candidate's score from what the page says about it alone, before it is
/// probed. Deterministic: the same page and hints always give the same score.
pub fn score(c: &Candidate, hints: &Hints, page: &Uri) -> (i32, Reasons) {
    let mut s = 0i32;
    let mut why = Reasons::new();
    let mut add = |n: i32, r: &'static str| {
        s += n;
        why.push(r);
    };
    let Ok(uri) = c.url.parse::<Uri>() else { return (i32::MIN, vec!["unparsable"]) };
    let last = last_segment(&uri);
    let ext = extension(&last);
    let want_ext = hints.file_name.as_deref().and_then(extension);
    let site = site_of(uri.host().unwrap_or(""));
    let page_site = site_of(page.host().unwrap_or(""));
    let known_site = site == page_site || hints.sites.contains(&site);
    let name_match = hints.file_name.as_deref().is_some_and(|n| !n.is_empty() && last.eq_ignore_ascii_case(n));
    let carries_id = hints.identifiers.iter().any(|id| c.url.contains(id.as_str()));

    match c.found {
        Found::Refresh => add(25, "refresh"),
        Found::Form => add(10, "confirmation_form"),
        Found::Anchor => {}
        Found::Attribute => add(-5, "data_attribute"),
        Found::Frame => add(-10, "frame"),
        Found::Script => add(-20, "script"),
        Found::Media => add(10, "media_element"),
        Found::Json => {}
    }
    if c.download_attr {
        add(40, "download_attribute");
    }
    if name_match {
        add(35, "file_name");
    } else if hints.file_name.as_deref().is_some_and(|n| n.len() >= 4 && c.label.contains(&n.to_lowercase())) {
        add(15, "file_name_in_label");
    }
    if carries_id {
        add(30, "identifier");
    }
    if c.marked {
        add(10, "download_control");
    } else if DOWNLOAD_WORDS.iter().any(|w| c.label.contains(w)) {
        add(5, "download_word");
    }
    match (&ext, &want_ext) {
        (Some(e), Some(w)) if e == w => add(10, "extension"),
        (Some(e), Some(w)) if is_program(e) && !is_program(w) => add(-40, "unexpected_program"),
        (Some(e), _) if is_web_asset(e) => add(-50, "web_asset"),
        (Some(e), _) if is_page_ext(e) => add(-15, "page_extension"),
        (Some(_), _) => add(5, "file_extension"),
        _ => {}
    }
    if uri.path().split('/').any(is_navigation) {
        add(-40, "navigation");
    }
    if known_site {
        add(5, "same_site");
    } else if !name_match && !carries_id {
        add(-30, "unrelated_site");
    }
    if uri.path() == page.path() && uri.host() == page.host() && uri.query() == page.query() {
        add(-100, "the_page_itself");
    }
    if hints.exclude.contains(&c.url) {
        add(-100, "excluded");
    }
    (s, why)
}

/// Distinctive tokens of `url`: path segments and query values of six to
/// 128 URL-safe characters with a digit in them (a key, an id), decoded. Not
/// the file name, and not a value that is a signature or a timestamp's worth
/// of digits alone.
pub fn identifiers(url: &str) -> Vec<String> {
    let Ok(uri) = url.parse::<Uri>() else { return Vec::new() };
    let mut out: Vec<String> = Vec::new();
    let signed = |k: &str| crate::source::classify::is_signature_key(k);
    let mut consider = |t: &str| {
        let t = percent_decode(t);
        let ok = (6..=128).contains(&t.len())
            && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            && t.bytes().any(|b| b.is_ascii_digit())
            && t.bytes().any(|b| b.is_ascii_alphabetic());
        if ok && !out.contains(&t) && out.len() < 8 {
            out.push(t);
        }
    };
    for seg in uri.path().split('/') {
        if extension(seg).is_none() {
            consider(seg);
        }
    }
    for pair in uri.query().unwrap_or("").split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        if !signed(k) {
            consider(v);
        }
    }
    out
}

/// The name a URL gives its file: the last path segment that has an
/// extension, decoded. A page's address often names the file in the middle
/// (`/file/<key>/<name>/file`).
pub fn file_name_in(url: &str) -> Option<String> {
    let uri: Uri = url.parse().ok()?;
    uri.path()
        .split('/')
        .rev()
        .map(percent_decode)
        .find(|s| extension(s).is_some_and(|e| !is_page_ext(&e)) && !s.contains(['/', '\\']))
}

fn last_segment(uri: &Uri) -> String {
    percent_decode(uri.path().rsplit('/').next().unwrap_or(""))
}

/// `name.ext` → `ext`, lowercased: one to ten alphanumerics after the last
/// dot of a name that has something before it.
pub fn extension(name: &str) -> Option<String> {
    let (stem, ext) = name.rsplit_once('.')?;
    (!stem.is_empty() && (1..=10).contains(&ext.len()) && ext.bytes().all(|b| b.is_ascii_alphanumeric())).then(|| ext.to_ascii_lowercase())
}

/// Extensions of pages: a link to one is a page, not a file.
pub fn is_page_ext(e: &str) -> bool {
    matches!(e, "html" | "htm" | "xhtml" | "php" | "asp" | "aspx" | "jsp" | "cgi" | "shtml" | "cfm")
}

fn is_web_asset(e: &str) -> bool {
    matches!(e, "css" | "js" | "mjs" | "map" | "png" | "gif" | "jpg" | "jpeg" | "svg" | "ico" | "webp" | "woff" | "woff2" | "ttf" | "eot")
}

/// An extension of a program: a link serving one where another kind of file
/// is expected is an installer standing in for it.
pub(crate) fn is_program(e: &str) -> bool {
    matches!(e, "exe" | "msi" | "apk" | "dmg" | "pkg" | "scr" | "bat" | "cmd" | "com" | "vbs" | "jar")
}

/// An extension that says what kind of file is wanted. A placeholder a
/// download is saved under before its name is known (`.bin`, `.tmp`, a
/// browser's partial file) or a page's own (`uc.html`, named after what
/// answered first) says nothing of the kind, so a link that names another
/// is not held to it.
pub(crate) fn names_a_kind(e: &str) -> bool {
    !is_page_ext(e) && !matches!(e, "bin" | "dat" | "tmp" | "temp" | "part" | "partial" | "download" | "crdownload" | "unknown")
}

/// A path segment that names a site's own navigation, not a file.
fn is_navigation(seg: &str) -> bool {
    matches!(
        seg.to_ascii_lowercase().as_str(),
        "login" | "signin" | "sign-in" | "signup" | "sign-up" | "register" | "logout" | "account" | "help" | "faq" | "terms" | "privacy" | "contact"
            | "about" | "pricing" | "premium" | "upgrade" | "support" | "blog" | "legal" | "tos" | "dmca" | "abuse" | "report"
    )
}

/// The registrable part of a host, near enough for scoring: its last two
/// labels, or three under a two-letter country code with a short second
/// level (`example.co.uk`). An IP address is its own site.
pub fn site_of(host: &str) -> String {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if host.parse::<std::net::IpAddr>().is_ok() || host.starts_with('[') {
        return host;
    }
    let labels: Vec<&str> = host.split('.').collect();
    let n = labels.len();
    if n <= 2 {
        return host;
    }
    let take = if labels[n - 1].len() == 2 && labels[n - 2].len() <= 3 { 3 } else { 2 };
    labels[n.saturating_sub(take)..].join(".")
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hex = std::str::from_utf8(&b[i + 1..i + 3]).ok().and_then(|h| u8::from_str_radix(h, 16).ok());
            if let Some(v) = hex {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_offers_the_media_it_plays() {
        let base: Uri = "https://video.example/watch/abc123".parse().unwrap();
        let html = r#"<html><head><meta property="og:video" content="https://cdn.example/v/abc123.mp4"></head>
            <body><video controls><source src="/media/abc123-720.mp4" type="video/mp4"></video>
            <audio src="https://cdn.example/a/abc123.m4a"></audio></body></html>"#;
        let facts = scan(html, &base);
        let media: Vec<&str> = facts.candidates.iter().filter(|c| c.found == Found::Media).map(|c| c.url.as_str()).collect();
        assert_eq!(media, ["https://cdn.example/v/abc123.mp4", "https://video.example/media/abc123-720.mp4", "https://cdn.example/a/abc123.m4a"]);
    }

    #[test]
    fn a_json_answer_offers_its_links_and_names_them() {
        let base: Uri = "https://api.example/v1/files/k7x9q2/report.pdf".parse().unwrap();
        let json = r#"{"file":{"name":"report.pdf","size":1024,"download_url":"https://cdn.example/s/k7x9q2/report.pdf?sig=1"},
            "links":{"self":"https://api.example/v1/files/k7x9q2","thumbnail":"/thumbs/k7x9q2.png"},
            "note":"see https://help.example/ for help", "rel_href": "/get/k7x9q2"}"#;
        let facts = scan_json(json, &base);
        let urls: Vec<&str> = facts.candidates.iter().map(|c| c.url.as_str()).collect();
        assert!(urls.contains(&"https://cdn.example/s/k7x9q2/report.pdf?sig=1"));
        assert!(urls.contains(&"https://api.example/get/k7x9q2"), "a relative link under a link key: {urls:?}");
        assert!(!urls.iter().any(|u| u.contains("help.example")), "prose is not a link: {urls:?}");
        assert!(!urls.iter().any(|u| u.contains("thumbs")), "a relative value under a key that names no link: {urls:?}");
        let dl = facts.candidates.iter().find(|c| c.url.contains("cdn.example")).unwrap();
        assert!(dl.download_attr && dl.label.contains("report.pdf"));
        let hints = Hints { file_name: Some("report.pdf".into()), identifiers: identifiers(&base.to_string()), ..Hints::default() };
        let mut ranked: Vec<(i32, &str)> = facts.candidates.iter().map(|c| (score(c, &hints, &base).0, c.url.as_str())).collect();
        ranked.sort();
        assert_eq!(ranked.last().unwrap().1, "https://cdn.example/s/k7x9q2/report.pdf?sig=1", "{ranked:?}");
    }

    #[test]
    fn a_hostile_json_answer_is_read_within_bounds() {
        let base: Uri = "https://api.example/f.zip".parse().unwrap();
        // Deeper than any API: the walk stops, it does not recurse forever.
        let deep = format!("{}\"https://x.example/f.zip\"{}", "[".repeat(100), "]".repeat(100));
        assert!(scan_json(&deep, &base).candidates.is_empty());
        // Ten thousand links: at most the scanner's bound is kept.
        let many = format!("[{}]", (0..10_000).map(|i| format!("\"https://x.example/{i}.zip\"")).collect::<Vec<_>>().join(","));
        let facts = scan_json(&many, &base);
        assert!(facts.candidates.len() <= MAX_CANDIDATES && facts.truncated);
        // Not JSON, or too large to read: nothing.
        assert!(scan_json("<html>", &base).candidates.is_empty());
        let huge = format!("[\"https://x.example/a.zip\",\"{}\"]", "a".repeat(MAX_PAGE));
        assert!(scan_json(&huge, &base).candidates.is_empty());
        // Unsafe schemes are never links.
        let schemes = r#"{"url":"file:///c:/windows/win.ini","href":"javascript:alert(1)","src":"ftp://x.example/a"}"#;
        assert!(scan_json(schemes, &base).candidates.is_empty());
    }

    fn page() -> Uri {
        "https://share.example/f/Ab12cd34/report-2026.zip".parse().unwrap()
    }

    fn hints() -> Hints {
        Hints {
            file_name: Some("report-2026.zip".into()),
            size: None,
            identifiers: identifiers("https://share.example/f/Ab12cd34/report-2026.zip"),
            sites: vec!["share.example".into()],
            exclude: vec![],
        }
    }

    fn best(html: &str, h: &Hints) -> Option<(String, i32)> {
        let p = page();
        let mut scored: Vec<(String, i32)> = scan(html, &p).candidates.iter().map(|c| (c.url.clone(), score(c, h, &p).0)).collect();
        scored.sort_by_key(|x| std::cmp::Reverse(x.1));
        scored.into_iter().next()
    }

    #[test]
    fn links_are_found_in_every_way_a_page_offers_them() {
        let html = r##"<!doctype html><html><head><base href="https://cdn.share.example/root/">
            <meta http-equiv="Refresh" content="3; URL='https://dl.share.example/x/1'">
            <!-- <a href="https://share.example/commented-out">no</a> -->
            <script>var u = "https:\/\/api.share.example\/v1\/file\/Ab12cd34";</script>
            <style>a{background:url("https://share.example/bg.png")}</style></head><body>
            <a href="rel/path.bin" download>Get it</a>
            <a href="javascript:alert(1)">bad</a><a href="data:text/html,x">bad</a><a href="file:///C:/Windows/win.ini">bad</a>
            <a href="#top">top</a><a href="mailto:a@b.example">mail</a>
            <div class="btn" data-scrambled-url="aHR0cHM6Ly9kbDIuc2hhcmUuZXhhbXBsZS9zL0FiMTJjZDM0L3JlcG9ydC0yMDI2LnppcA=="></div>
            <iframe src="/frame/start"></iframe>
            <form action="https://confirm.share.example/download?old=1" method="get"><input type="hidden" name="id" value="Ab12cd34"><input type="hidden" name="confirm" value="t&amp;x"><input type="submit" value="Download anyway"></form>
            <form action="/login" method="post"><input type="password" name="p"></form>
            </body></html>"##;
        let facts = scan(html, &page());
        let urls: Vec<&str> = facts.candidates.iter().map(|c| c.url.as_str()).collect();
        assert!(urls.contains(&"https://dl.share.example/x/1"), "{urls:?}");
        assert!(urls.contains(&"https://api.share.example/v1/file/Ab12cd34"), "{urls:?}");
        assert!(urls.contains(&"https://cdn.share.example/root/rel/path.bin"), "relative to <base>: {urls:?}");
        assert!(urls.contains(&"https://dl2.share.example/s/Ab12cd34/report-2026.zip"), "base64 data attribute: {urls:?}");
        assert!(urls.contains(&"https://cdn.share.example/frame/start"), "{urls:?}");
        assert!(urls.contains(&"https://confirm.share.example/download?id=Ab12cd34&confirm=t%26x"), "GET form, its query replaced: {urls:?}");
        assert!(!urls.iter().any(|u| u.contains("commented-out") || u.contains("bg.png") || u.contains("login")), "{urls:?}");
        assert!(!urls.iter().any(|u| !u.starts_with("http")), "only http(s): {urls:?}");
        assert!(facts.password_field);
        let dl = facts.candidates.iter().find(|c| c.url.ends_with("path.bin")).unwrap();
        assert!(dl.download_attr && dl.label.contains("get it"));
    }

    #[test]
    fn the_file_wins_over_an_advert_a_help_link_and_a_stylesheet() {
        let html = r#"<a href="https://share.example/help">Help</a>
            <a href="https://ads.example/DownloadNow.exe" class="download-btn big">Download Now</a>
            <a href="https://share.example/static/site.css">css</a>
            <a href="https://share.example/signup">Download faster with Premium</a>
            <a href="https://dl7.share.example/t0k3n/Ab12cd34/report-2026.zip" id="downloadButton">Download (12 MB)</a>"#;
        let (url, s) = best(html, &hints()).unwrap();
        assert_eq!(url, "https://dl7.share.example/t0k3n/Ab12cd34/report-2026.zip");
        assert!(s >= 80, "{s}");
        let p = page();
        let ad = scan(html, &p).candidates.into_iter().find(|c| c.url.contains("ads.example")).unwrap();
        let (ad_score, why) = score(&ad, &hints(), &p);
        assert!(ad_score < 0, "{ad_score} {why:?}");
        assert!(why.contains(&"unexpected_program") && why.contains(&"unrelated_site"), "{why:?}");
    }

    #[test]
    fn words_alone_do_not_make_a_link_the_file() {
        // No name, no identifier, no attribute: only a label in any language.
        let h = Hints { file_name: Some("report-2026.zip".into()), ..Hints::default() };
        for label in ["Download", "Скачать", "下载", "تحميل"] {
            let html = format!(r#"<a href="https://elsewhere.example/go?x=1">{label}</a>"#);
            let (_, s) = best(&html, &h).unwrap();
            assert!(s < 20, "{label}: {s}");
        }
    }

    #[test]
    fn hostile_markup_is_bounded_and_never_panics() {
        let p = page();
        for html in [
            "<a href=\"", "<a href='https://x.example/a", "<<<<<>>>>", "<a\u{0}href=x>", "<script>", "<!--", "<form><input type=hidden name=",
            "<a href=\"https://x.example/%zz%\">", "<a href=\"https://x.example/\u{202e}exe.zip\">", "&#xFFFFFFFF;&#99999999999;&amp",
            "<meta http-equiv=refresh content=\"0;url=javascript:alert(1)\">",
        ] {
            let _ = scan(html, &p);
        }
        let many: String = (0..5000).map(|i| format!("<a href=\"https://x.example/{i}.bin\">f</a>")).collect();
        let facts = scan(&many, &p);
        assert!(facts.candidates.len() <= MAX_CANDIDATES && facts.truncated);
        let huge = "x".repeat(MAX_PAGE + 1000);
        assert!(scan(&huge, &p).candidates.is_empty());
        // A link longer than any real one is not taken.
        let long = format!("<a href=\"https://x.example/{}\">f</a>", "a".repeat(MAX_URL));
        assert!(scan(&long, &p).candidates.is_empty());
    }

    #[test]
    fn a_form_that_posts_or_asks_for_input_is_never_a_candidate() {
        let p = page();
        for html in [
            r#"<form action="/dl" method="post"><input type="hidden" name="id" value="Ab12cd34"></form>"#,
            r#"<form action="/dl"><input type="text" name="captcha"><input type="hidden" name="id" value="Ab12cd34"></form>"#,
            r#"<form action="/dl"><input type="email" name="e"></form>"#,
        ] {
            assert!(scan(html, &p).candidates.is_empty(), "{html}");
        }
    }

    #[test]
    fn an_address_names_its_file_and_its_identifiers() {
        assert_eq!(file_name_in("https://h.example/file/d8nd1hr0dq6w/Topaz.zip/file").as_deref(), Some("Topaz.zip"));
        assert_eq!(file_name_in("https://h.example/a/b%20c.tar.gz?x=1").as_deref(), Some("b c.tar.gz"));
        assert_eq!(file_name_in("https://h.example/view.php?id=1"), None);
        assert_eq!(file_name_in("https://h.example/d/1AbC/view"), None);
        let ids = identifiers("https://h.example/file/d8nd1hr0dq6w/Topaz.zip/file?id=1AbCdEf9&expires=1700000000&signature=abc123def456");
        assert!(ids.contains(&"d8nd1hr0dq6w".to_string()) && ids.contains(&"1AbCdEf9".to_string()), "{ids:?}");
        assert!(!ids.iter().any(|i| i.starts_with("abc123")), "a signature is no identifier: {ids:?}");
        assert!(!ids.iter().any(|i| i == "1700000000"), "digits alone are no identifier: {ids:?}");
        assert_eq!(site_of("download2294.files.example.com"), "example.com");
        assert_eq!(site_of("dl.example.co.uk"), "example.co.uk");
        assert_eq!(site_of("127.0.0.1"), "127.0.0.1");
    }

    #[test]
    fn data_a_page_carries_for_its_scripts_is_read_for_its_file() {
        let p = page();
        let html = r#"<script type="application/ld+json">{"@type":"DataDownload","name":"report-2026.zip","contentUrl":"/dl/Ab12cd34/report-2026.zip","thumbnailUrl":"https://share.example/t/Ab12cd34.png"}</script>
            <script id="state" type="application/json">{"props":{"file":{"name":"report-2026.zip","links":{"download":"https://dl3.share.example/x/Ab12cd34/report-2026.zip"}}}}</script>
            <script>var cdn = "https://static.share.example/app.js";</script>"#;
        let facts = scan(html, &p);
        let ld = facts.candidates.iter().find(|c| c.url == "https://share.example/dl/Ab12cd34/report-2026.zip").expect("contentUrl, relative");
        assert!(ld.found == Found::Json && ld.download_attr && ld.label.contains("report-2026.zip"), "{ld:?}");
        let state = facts.candidates.iter().find(|c| c.url.starts_with("https://dl3.")).expect("a key named download");
        assert!(state.found == Found::Json && state.download_attr);
        let thumb = facts.candidates.iter().find(|c| c.url.ends_with(".png")).unwrap();
        assert!(!thumb.download_attr, "a thumbnail is not the file");
        let code = facts.candidates.iter().find(|c| c.url.ends_with("app.js")).unwrap();
        assert_eq!(code.found, Found::Script, "an ordinary script is still read as one");
        // The structured file outranks every other candidate.
        let mut ranked: Vec<(i32, &str)> = facts.candidates.iter().map(|c| (score(c, &hints(), &p).0, c.url.as_str())).collect();
        ranked.sort();
        assert!(ranked.last().unwrap().1.contains("Ab12cd34/report-2026.zip"), "{ranked:?}");
        // Malformed data falls back to the plain script reading, bounded.
        let broken = r#"<script type="application/json">{"url": "https://x.example/a.zip",</script>"#;
        assert_eq!(scan(broken, &p).candidates[0].found, Found::Script);
    }

    #[test]
    fn what_stands_between_a_page_and_its_file_is_named() {
        let p = page();
        let check = scan(r#"<form action="/verify" method="post"><div class="challenge" data-sitekey="6Lc-test"></div><button>Continue</button></form>"#, &p);
        assert!(check.human_check && check.candidates.is_empty());
        let post = scan(r#"<form id="download-form" action="/file/Ab12cd34" method="POST"><input type="hidden" name="op" value="download2"><input type="hidden" name="id" value="Ab12cd34"><button>Free download</button></form>"#, &p);
        assert!(post.post_download_form && !post.password_field && post.candidates.is_empty(), "a POST form is never a candidate");
        let newsletter = scan(r#"<form action="/subscribe" method="post"><input type="hidden" name="csrf" value="x"><button>Subscribe</button></form>"#, &p);
        assert!(!newsletter.post_download_form, "a form that does not present itself as the download");
        let js = scan(r#"<div id="app"></div><noscript>Please enable JavaScript to download this file.</noscript><script src="/app.js"></script>"#, &p);
        assert!(js.noscript && js.candidates.is_empty());
        let plain = scan(r#"<a href="/dl/Ab12cd34/report-2026.zip" download>get</a>"#, &p);
        assert!(!plain.human_check && !plain.post_download_form && !plain.noscript);
    }

    #[test]
    fn an_application_shell_is_scripts_and_almost_no_text() {
        let p = page();
        let shell = scan(r#"<!doctype html><html><head><title>Lumen Share</title><script src="/static/vendor.js"></script><script>window.boot()</script></head><body><div id="root"></div></body></html>"#, &p);
        assert!(shell.candidates.is_empty() && !shell.noscript && shell.scripts == 2 && shell.script_shell(), "{shell:?}");
        let removed = scan(r#"<html><head><script src="/a.js"></script></head><body><h1>Not found</h1><p>This file was removed by its owner, or the link you followed is wrong. Check the address and try again.</p></body></html>"#, &p);
        assert!(!removed.script_shell(), "a page that says what happened, with text: {removed:?}");
        let data_only = scan(r#"<script type="application/ld+json">{"name":"x"}</script>"#, &p);
        assert_eq!(data_only.scripts, 0, "data is not a script");
        let no_scripts = scan("<p>gone</p>", &p);
        assert!(!no_scripts.script_shell());
    }

    #[test]
    fn a_refresh_header_is_a_refresh() {
        let p = page();
        let mut facts = PageFacts::default();
        add_refresh_header(&mut facts, &p, "5; url=/dl/Ab12cd34/report-2026.zip");
        add_refresh_header(&mut facts, &p, "0;URL='javascript:alert(1)'");
        add_refresh_header(&mut facts, &p, "10");
        assert_eq!(facts.candidates.len(), 1, "{:?}", facts.candidates);
        assert_eq!(facts.candidates[0].url, "https://share.example/dl/Ab12cd34/report-2026.zip");
        assert_eq!(facts.candidates[0].found, Found::Refresh);
    }

    #[test]
    fn a_placeholder_or_a_page_names_no_kind_of_file() {
        for e in ["bin", "tmp", "crdownload", "html", "php"] {
            assert!(!names_a_kind(e), "{e}");
        }
        for e in ["zip", "pdf", "exe", "mp4", "iso"] {
            assert!(names_a_kind(e), "{e}");
        }
    }

    #[test]
    fn a_length_declared_beside_a_link_is_read_only_when_it_is_plain() {
        let base: Uri = "https://api.example/v1/files/k7x9q2".parse().unwrap();
        let json = r#"{"files":[
            {"name":"report.zip","size":1048576,"url":"https://cdn.example/a"},
            {"name":"notes.txt","fileSize":"2048","bytes":2048,"url":"https://cdn.example/b"},
            {"name":"clip.mp4","length":90,"duration":90,"url":"https://cdn.example/c"},
            {"name":"big.iso","contentSize":"12 MB","url":"https://cdn.example/d"},
            {"name":"odd.bin","size":10,"bytes":11,"url":"https://cdn.example/e"},
            {"name":"zero.bin","size":0,"url":"https://cdn.example/f"},
            {"name":"half.bin","size":1.5,"url":"https://cdn.example/g"},
            {"name":"twice","size":7,"url":"https://cdn.example/h"},{"name":"twice","size":8,"url":"https://cdn.example/h"}],
            "meta":{"size":99,"links":{"next":"https://api.example/v1/files?page=2"}}}"#;
        let (facts, declared) = read(json, &base, true);
        assert_eq!(facts.candidates.len(), 9, "the links are the same as scan_json's: {:?}", facts.candidates);
        assert_eq!(scan_json(json, &base).candidates, facts.candidates);
        assert_eq!(declared.size_of("https://cdn.example/a"), Some(1_048_576));
        assert_eq!(declared.size_of("https://cdn.example/b"), Some(2048), "keys that agree, a number or a string of digits");
        for none in ["c", "d", "e", "f", "g", "h"] {
            assert_eq!(declared.size_of(&format!("https://cdn.example/{none}")), None, "{none}: a time, words, disagreement, zero, a fraction, or two statements");
        }
        assert_eq!(declared.size_of("https://api.example/v1/files?page=2"), None, "a length is the object's own links', not a nested object's");
        // The data a page carries for its scripts is read the same way; the
        // page's own markup declares nothing.
        let html = r#"<script type="application/ld+json">{"@type":"DataDownload","name":"report-2026.zip","contentSize":"5000","contentUrl":"/dl/Ab12cd34/report-2026.zip"}</script>
            <a href="/dl/other.zip" data-size="5000">other</a>"#;
        let (facts, declared) = read(html, &page(), false);
        assert_eq!(facts.candidates.len(), 2);
        assert_eq!(declared.size_of("https://share.example/dl/Ab12cd34/report-2026.zip"), Some(5000));
        assert_eq!(declared.size_of("https://share.example/dl/other.zip"), None);
        assert!(read("<a href=/x.zip>x</a>", &page(), false).1.is_empty());
    }

    #[test]
    fn entities_and_percent_escapes_are_read_as_a_browser_reads_them() {
        assert_eq!(decode_entities("a&amp;b&#38;c&#x26;d&quot;&bogus;&"), "a&b&c&d\"&bogus;&");
        assert_eq!(percent_decode("a%20b%zz%4"), "a b%zz%4");
    }

    // Audit run 3 (RC2 c374b0d0): code-quality: decode_entities slices a str at byte 12. Written to fail on RC2 and pass once fixed.
    #[test]
    fn entity_decoding_survives_text_that_is_not_ascii() {
        // Byte 12 after the '&' falls inside a multi-byte character.
        assert_eq!(decode_entities("Q&Aよくある質問"), "Q&Aよくある質問");
        assert_eq!(decode_entities("&Привет мир"), "&Привет мир");
    }
}
