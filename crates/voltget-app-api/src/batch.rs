// SPDX-License-Identifier: AGPL-3.0-only
//! Batch add: many URLs at once, each judged on its own.
//!
//! One bad line never fails the batch. Every non-empty line gets an outcome:
//! added, a duplicate (of an earlier line or of a download already in
//! VoltGet), or invalid with a reason the user can act on.
//!
//! The same addresses as a single Add, judged by the same rules: `http`,
//! `https`, `ftp`, `ftps`, `ftpes`, and the Windows Media schemes (`mms`,
//! `mmsh`, `mmst`). `javascript:`, `file:`, `data:` and anything else are
//! refused by name, never guessed at. A user name and password written into
//! a URL are accepted as a single Add accepts them: the Core moves them into
//! the sealed login for that origin (`credentials::lift_userinfo`), so neither
//! the stored URL, the duplicate check nor what this reports back ever shows
//! them.
//!
//! Limits keep a pasted megabyte of text from turning into work: at most
//! [`MAX_ITEMS`] URLs, [`MAX_TEXT_BYTES`] of input, [`MAX_URL_BYTES`] per URL.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::dto::DownloadId;

pub const MAX_ITEMS: usize = 1000;
pub const MAX_TEXT_BYTES: usize = 512 * 1024;
pub const MAX_URL_BYTES: usize = 8192;

/// Why a line was not added.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InvalidReason {
    NotAUrl,
    /// A scheme VoltGet does not download.
    UnsupportedScheme,
    /// `user:password@host`. No longer produced: such a login is moved into
    /// the sealed login store, as for a single Add. Kept so an older UI can
    /// still read a stored result.
    ContainsCredentials,
    TooLong,
    /// Beyond [`MAX_ITEMS`].
    TooMany,
    /// A pattern line standing for more than [`MAX_PATTERN_ITEMS`] URLs.
    /// Additive (ENG-072).
    PatternTooLarge,
    /// A range written so it cannot count (`[1-9:0]`). Additive (ENG-072).
    BadPattern,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum BatchOutcome {
    Added { id: DownloadId },
    /// The same URL appeared on an earlier line.
    DuplicateLine { line: u32 },
    /// The same URL is already a download.
    AlreadyAdded { id: DownloadId },
    Invalid { reason: InvalidReason },
    /// Valid, but creating the download failed (for example, the disk).
    Failed { message: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchItem {
    /// 1-based line in the submitted text.
    pub line: u32,
    /// 1-based position in its line's pattern expansion (ENG-072); `None`
    /// for a line without one. Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index: Option<u32>,
    /// The URL as understood, for display. Never includes a fragment.
    pub url: String,
    #[serde(flatten)]
    pub outcome: BatchOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchResult {
    pub items: Vec<BatchItem>,
}

impl BatchResult {
    pub fn added(&self) -> usize {
        self.items.iter().filter(|i| matches!(i.outcome, BatchOutcome::Added { .. })).count()
    }
}

/// What to do with the text.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatchRequest {
    pub text: String,
    /// Empty: the default folder (and category folders, if on).
    #[serde(default)]
    pub destination_dir: String,
    #[serde(default)]
    pub queue: Option<crate::queues::QueueId>,
    /// A category chosen for every item; `None` detects per item.
    #[serde(default)]
    pub category: Option<String>,
    /// Start as the queue allows, or add without starting.
    pub start: bool,
    /// Line numbers (as [`BatchItem::line`] counts them) the caller
    /// recognised as HLS/DASH manifests. Those lines are created as stream
    /// downloads, at the best quality, as the Add window and the browser
    /// extension create a single one. Additive to contract 3.
    #[serde(default)]
    pub stream_lines: Vec<u32>,
    /// Expand `[1-20]`, `[01-99]`, `[a-z]` and `[0-100:5]` ranges in each
    /// line (ENG-072). Off unless asked, so text with literal brackets
    /// means what it says to a caller that does not know patterns.
    /// Additive.
    #[serde(default)]
    pub patterns: bool,
    /// What the browser sent with each link, when the batch came from it
    /// ("Download all links", ENG-085): applied to the line with exactly that
    /// address, as a single link from the browser is in Add Download. At
    /// most [`MAX_BROWSER_LINKS`]. Additive.
    #[serde(default)]
    pub browser: Vec<BatchBrowserLink>,
    /// The limits every item gets, as a single add's own (F04): a rate cap,
    /// "not on metered networks". `None`: the defaults. Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<crate::DownloadPolicy>,
}

/// The most browser links one batch carries context for (the review's own cap).
pub const MAX_BROWSER_LINKS: usize = 1000;

/// What a browser sent with one link: its cookie (sealed and scoped to the
/// link's origin once it is a download's), the page it was on, its user
/// agent. `Debug` never shows the cookie.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchBrowserLink {
    pub url: String,
    #[serde(default)]
    pub referrer: Option<String>,
    #[serde(default)]
    pub cookie: Option<String>,
    #[serde(default)]
    pub user_agent: Option<String>,
    /// Display name of the browser that sent it, e.g. `Brave`.
    #[serde(default)]
    pub browser: Option<String>,
    /// Sent from a private/incognito window.
    #[serde(default)]
    pub private: bool,
}

impl std::fmt::Debug for BatchBrowserLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BatchBrowserLink")
            .field("url", &"<redacted>")
            .field("cookie", &self.cookie.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

/// A line that passed validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub line: u32,
    pub index: Option<u32>,
    pub url: String,
    pub key: String,
}

/// Split text into per-line judgements. Valid, not-yet-seen URLs come back
/// as candidates for the caller to create; everything else already has its
/// outcome. `existing` maps [`dedupe_key`]s of downloads already present.
pub fn parse(text: &str, existing: &HashMap<String, DownloadId>) -> (Vec<Candidate>, Vec<BatchItem>) {
    parse_with(text, existing, false)
}

/// [`parse`], with `patterns`: a line with `[1-20]`, `[01-99]`, `[a-z]` or
/// `[0-100:5]` ranges stands for every URL they make (ENG-072). Each one is
/// judged as a line of its own would be (scheme, length, duplicates,
/// logins), and is reported with its line and its 1-based `index` in that
/// line's expansion. A line that stands for more than
/// [`MAX_PATTERN_ITEMS`] is refused whole; the batch as a whole still adds
/// at most [`MAX_ITEMS`].
pub fn parse_with(text: &str, existing: &HashMap<String, DownloadId>, patterns: bool) -> (Vec<Candidate>, Vec<BatchItem>) {
    let mut candidates = Vec::new();
    let mut judged = Vec::new();
    let mut seen: HashMap<String, u32> = HashMap::new();
    if text.len() > MAX_TEXT_BYTES {
        judged.push(BatchItem {
            line: 1,
            index: None,
            url: String::new(),
            outcome: BatchOutcome::Invalid { reason: InvalidReason::TooLong },
        });
        return (candidates, judged);
    }
    let mut count = 0usize;
    for (i, raw) in text.lines().enumerate() {
        let line = (i + 1) as u32;
        let s = raw.trim().trim_matches(|c: char| c == '"' || c == '\'' || c == '<' || c == '>');
        if s.is_empty() || s.starts_with('#') {
            continue;
        }
        let expanded = if patterns && s.len() <= MAX_URL_BYTES {
            if count >= MAX_ITEMS && pattern_count(s).is_ok_and(|n| n > 1) {
                // Past the batch's limit: one answer for the whole line, and
                // nothing expanded to give it.
                count += 1;
                judged.push(BatchItem { line, index: None, url: shown(s), outcome: BatchOutcome::Invalid { reason: InvalidReason::TooMany } });
                continue;
            }
            match expand(s) {
                Ok(e) => e,
                Err(reason) => {
                    count += 1;
                    judged.push(BatchItem { line, index: None, url: shown(s), outcome: BatchOutcome::Invalid { reason } });
                    continue;
                }
            }
        } else {
            None
        };
        match expanded {
            None => {
                count += 1;
                judge(s, line, None, count, existing, &mut seen, &mut candidates, &mut judged);
            }
            Some(urls) => {
                for (k, u) in urls.iter().enumerate() {
                    count += 1;
                    judge(u, line, Some(k as u32 + 1), count, existing, &mut seen, &mut candidates, &mut judged);
                }
            }
        }
    }
    (candidates, judged)
}

/// One URL of a batch, the `count`th: a candidate, or its outcome.
#[allow(clippy::too_many_arguments)]
fn judge(s: &str, line: u32, index: Option<u32>, count: usize, existing: &HashMap<String, DownloadId>, seen: &mut HashMap<String, u32>, candidates: &mut Vec<Candidate>, judged: &mut Vec<BatchItem>) {
    let display = shown(s);
    let invalid = |reason| BatchItem { line, index, url: display.clone(), outcome: BatchOutcome::Invalid { reason } };
    if count > MAX_ITEMS {
        judged.push(invalid(InvalidReason::TooMany));
        return;
    }
    if s.len() > MAX_URL_BYTES {
        judged.push(invalid(InvalidReason::TooLong));
        return;
    }
    match normalise(s) {
        Err(reason) => judged.push(invalid(reason)),
        Ok((url, key)) => {
            // What is reported back never carries a password.
            let shown = redacted(&url);
            if let Some(first) = seen.get(&key) {
                judged.push(BatchItem { line, index, url: shown, outcome: BatchOutcome::DuplicateLine { line: *first } });
            } else if let Some(id) = existing.get(&key) {
                seen.insert(key, line);
                judged.push(BatchItem { line, index, url: shown, outcome: BatchOutcome::AlreadyAdded { id: *id } });
            } else {
                seen.insert(key.clone(), line);
                candidates.push(Candidate { line, index, url, key });
            }
        }
    }
}

/// The URL to download (fragment removed) and its duplicate key.
fn normalise(s: &str) -> Result<(String, String), InvalidReason> {
    // "ftp://x" and "javascript:alert(1)" parse, and are refused by scheme
    // below; only text that is no URL at all fails here.
    let parsed = url::Url::parse(s).map_err(|_| InvalidReason::NotAUrl)?;
    if !SCHEMES.contains(&parsed.scheme()) {
        return Err(InvalidReason::UnsupportedScheme);
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(InvalidReason::NotAUrl);
    }
    let mut url = parsed;
    url.set_fragment(None);
    let text = url.to_string();
    // The engine parses with `http::Uri`; a URL it would refuse is refused
    // here, with the same reason the user would otherwise get later.
    if text.parse::<http::Uri>().is_err() {
        return Err(InvalidReason::NotAUrl);
    }
    Ok((text.clone(), dedupe_key(&text)))
}

/// The schemes a download may use: the same list a single Add accepts.
pub const SCHEMES: [&str; 8] = ["http", "https", "ftp", "ftps", "ftpes", "mms", "mmsh", "mmst"];

/// How two URLs are recognised as the same download: scheme and host are
/// case-insensitive (the `url` crate normalises them), default ports, the
/// fragment and any login are dropped. Path and query stay exact.
pub fn dedupe_key(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut u) => {
            u.set_fragment(None);
            let _ = u.set_username("");
            let _ = u.set_password(None);
            u.to_string()
        }
        Err(_) => url.to_string(),
    }
}

/// A line for reporting back however it was judged: no fragment, no login
/// written into it (a refused line too: `tp://u:p@…`, a slip of `ftp`, is
/// refused for its scheme and used to come back whole), at most 300
/// characters. As typed unless it carried a login.
fn shown(s: &str) -> String {
    let mut cur = s.split('#').next().unwrap_or(s).to_string();
    // Until nothing changes: cutting one login out can leave text that reads
    // as a URL with another (`ftp:@//u:p@h` without its empty one is
    // `ftp://u:p@h`). Each pass only shortens it or ends; 8 is far more than
    // any text needs, and the last result is cut again if it still had one.
    for _ in 0..8 {
        let next = match url::Url::parse(&cur) {
            // A login as the URL parser reads it, however loosely it was
            // written (`ftp:/>u:p@h` has one): shown as parsed, without it.
            Ok(u) if !u.username().is_empty() || u.password().is_some() => redacted(&cur),
            Ok(_) => cur.clone(),
            Err(_) => without_text_login(&cur),
        };
        if next == cur {
            break;
        }
        cur = next;
    }
    cur.chars().take(300).collect()
}

/// The login cut out of text no URL parser accepts, read as loosely as a
/// parser reads a URL: after the scheme's `:`, any run of `/` or `\`, then
/// everything up to the last `@` before the path.
fn without_text_login(s: &str) -> String {
    let Some(colon) = s.find(':') else { return s.to_string() };
    let after = &s[colon + 1..];
    let start = colon + 1 + (after.len() - after.trim_start_matches(['/', '\\']).len());
    let rest = &s[start..];
    let authority = &rest[..rest.find(['/', '\\', '?']).unwrap_or(rest.len())];
    match authority.rfind('@') {
        Some(at) => format!("{}{}", &s[..start], &rest[at + 1..]),
        None => s.to_string(),
    }
}

/// `url` without a user name or password, for showing.
pub(crate) fn redacted(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut u) => {
            let _ = u.set_username("");
            let _ = u.set_password(None);
            u.to_string()
        }
        Err(_) => url.to_string(),
    }
}

// ── patterns (ENG-072) ───────────────────────────────────────────────────

/// The most URLs one pattern line may stand for. A line asking for more is
/// refused whole, before anything is expanded.
pub const MAX_PATTERN_ITEMS: usize = MAX_ITEMS;

/// One `[…]` range in a line.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Range {
    /// `[1-20]`, `[01-99]` (zero-padded to the first bound's width),
    /// `[100-0:10]` (counting down).
    Number { from: u64, to: u64, step: u64, width: usize },
    /// `[a-z]` or `[A-Z]`, one letter each.
    Letter { from: u8, to: u8, step: u64 },
}

impl Range {
    fn count(&self) -> u64 {
        let (a, b, step) = match *self {
            Range::Number { from, to, step, .. } => (from, to, step),
            Range::Letter { from, to, step } => (u64::from(from), u64::from(to), step),
        };
        a.abs_diff(b) / step + 1
    }

    /// The `n`th value, `n < count()`.
    fn nth(&self, n: u64) -> String {
        match *self {
            Range::Number { from, to, step, width } => {
                let v = if from <= to { from + n * step } else { from - n * step };
                format!("{v:0width$}")
            }
            Range::Letter { from, to, step } => {
                let v = if from <= to { u64::from(from) + n * step } else { u64::from(from) - n * step };
                char::from(v as u8).to_string()
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Piece {
    Text(String),
    Range(Range),
}

/// `[content]` as a range, if it is one. Anything else in brackets (an IPv6
/// host `[::1]`, a literal `[draft]`) is not a range and stays as it is.
/// `Err` for what is meant as a range but cannot be one (a step of 0).
fn range(content: &str) -> Result<Option<Range>, InvalidReason> {
    let (span, step) = match content.rsplit_once(':') {
        Some((span, step)) if !step.is_empty() && step.bytes().all(|b| b.is_ascii_digit()) && span.contains('-') => (span, Some(step)),
        _ => (content, None),
    };
    let Some((a, b)) = span.split_once('-') else { return Ok(None) };
    let step = match step {
        None => 1,
        Some(s) => match s.parse::<u64>() {
            Ok(0) | Err(_) => return Err(InvalidReason::BadPattern),
            Ok(n) => n,
        },
    };
    let digits = |s: &str| !s.is_empty() && s.len() <= 18 && s.bytes().all(|c| c.is_ascii_digit());
    if digits(a) && digits(b) {
        let width = if a.len() > 1 && a.starts_with('0') { a.len() } else { 0 };
        return Ok(Some(Range::Number { from: a.parse().unwrap_or(0), to: b.parse().unwrap_or(0), step, width }));
    }
    let letter = |s: &str| (s.len() == 1 && s.as_bytes()[0].is_ascii_alphabetic()).then(|| s.as_bytes()[0]);
    match (letter(a), letter(b)) {
        (Some(x), Some(y)) if x.is_ascii_lowercase() == y.is_ascii_lowercase() => Ok(Some(Range::Letter { from: x, to: y, step })),
        _ => Ok(None),
    }
}

fn pieces(line: &str) -> Result<Vec<Piece>, InvalidReason> {
    let mut out = Vec::new();
    let mut text = String::new();
    let mut rest = line;
    while let Some(open) = rest.find('[') {
        let Some(len) = rest[open + 1..].find(']') else { break };
        let content = &rest[open + 1..open + 1 + len];
        match range(content)? {
            Some(r) => {
                text.push_str(&rest[..open]);
                if !text.is_empty() {
                    out.push(Piece::Text(std::mem::take(&mut text)));
                }
                out.push(Piece::Range(r));
            }
            None => text.push_str(&rest[..open + 1 + len + 1]),
        }
        rest = &rest[open + 1 + len + 1..];
    }
    text.push_str(rest);
    if !text.is_empty() {
        out.push(Piece::Text(text));
    }
    Ok(out)
}

/// How many URLs `line` stands for: 1 without a range; the product of its
/// ranges' sizes otherwise (saturating, so a huge one is still "too many").
pub fn pattern_count(line: &str) -> Result<u64, InvalidReason> {
    Ok(pieces(line)?.iter().fold(1u64, |n, p| match p {
        Piece::Range(r) => n.saturating_mul(r.count()),
        Piece::Text(_) => n,
    }))
}

/// Every URL `line` stands for, the leftmost range changing slowest. `None`
/// when the line has no range. Refused whole, before anything is built,
/// when it stands for more than [`MAX_PATTERN_ITEMS`].
pub fn expand(line: &str) -> Result<Option<Vec<String>>, InvalidReason> {
    let pieces = pieces(line)?;
    let ranges: Vec<&Range> = pieces.iter().filter_map(|p| if let Piece::Range(r) = p { Some(r) } else { None }).collect();
    if ranges.is_empty() {
        return Ok(None);
    }
    let total = ranges.iter().fold(1u64, |n, r| n.saturating_mul(r.count()));
    if total > MAX_PATTERN_ITEMS as u64 {
        return Err(InvalidReason::PatternTooLarge);
    }
    let mut out = Vec::with_capacity(total as usize);
    let mut at = vec![0u64; ranges.len()];
    for _ in 0..total {
        let mut s = String::with_capacity(line.len() + 8);
        let mut k = 0;
        for p in &pieces {
            match p {
                Piece::Text(t) => s.push_str(t),
                Piece::Range(r) => {
                    s.push_str(&r.nth(at[k]));
                    k += 1;
                }
            }
        }
        out.push(s);
        // The odometer: the rightmost range turns fastest.
        for i in (0..ranges.len()).rev() {
            at[i] += 1;
            if at[i] < ranges[i].count() {
                break;
            }
            at[i] = 0;
        }
    }
    Ok(Some(out))
}

/// What a batch would do, before anything is created: the same judgement
/// `create_batch` makes, so a preview's count is the count that is added.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchPreview {
    /// URLs that would be added.
    pub new: usize,
    /// Repeats of an earlier line, or downloads already in VoltGet.
    pub duplicates: usize,
    pub invalid: usize,
    /// The first [`PREVIEW_ITEMS`] items: the URLs that would be added (as
    /// `Added` with id 0) and every other judgement, in line order.
    pub items: Vec<BatchItem>,
    /// More items than `items` holds.
    pub truncated: bool,
}

pub const PREVIEW_ITEMS: usize = 500;

/// The preview of `text`, judged as [`parse_with`] judges it.
pub fn preview(text: &str, existing: &HashMap<String, DownloadId>, patterns: bool) -> BatchPreview {
    let (candidates, judged) = parse_with(text, existing, patterns);
    let duplicates = judged.iter().filter(|j| matches!(j.outcome, BatchOutcome::DuplicateLine { .. } | BatchOutcome::AlreadyAdded { .. })).count();
    let invalid = judged.len() - duplicates;
    let mut items: Vec<BatchItem> = candidates
        .iter()
        .map(|c| BatchItem { line: c.line, index: c.index, url: redacted(&c.url), outcome: BatchOutcome::Added { id: DownloadId(0) } })
        .chain(judged)
        .collect();
    items.sort_by_key(|i| (i.line, i.index.unwrap_or(0)));
    let truncated = items.len() > PREVIEW_ITEMS;
    items.truncate(PREVIEW_ITEMS);
    BatchPreview { new: candidates.len(), duplicates, invalid, items, truncated }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcomes(text: &str, existing: &HashMap<String, DownloadId>) -> (Vec<Candidate>, Vec<(u32, BatchOutcome)>) {
        let (c, j) = parse(text, existing);
        (c, j.into_iter().map(|i| (i.line, i.outcome)).collect())
    }

    #[test]
    fn each_line_is_judged_on_its_own() {
        let mut existing = HashMap::new();
        existing.insert(dedupe_key("https://cdn.example/already.zip"), DownloadId(7));
        let text = "\
  https://cdn.example/a.zip  \n\
\n\
# a comment\n\
HTTPS://CDN.example:443/a.zip#part2\n\
javascript:alert(1)\n\
file:///C:/Windows/win.ini\n\
ftp://mirror.example/b.iso\n\
data:text/html,hi\n\
https://user:secret@cdn.example/c.zip\n\
not a url at all\n\
\"https://cdn.example/quoted.bin\"\n\
https://cdn.example/already.zip\n\
http://[::1]:8080/local.bin\n";
        let (cands, judged) = outcomes(text, &existing);
        let urls: Vec<(u32, &str)> = cands.iter().map(|c| (c.line, c.url.as_str())).collect();
        assert_eq!(
            urls,
            vec![
                (1, "https://cdn.example/a.zip"),
                (7, "ftp://mirror.example/b.iso"),
                // Accepted as a single Add accepts it; the Core lifts the
                // login out of the URL when it registers the download.
                (9, "https://user:secret@cdn.example/c.zip"),
                (11, "https://cdn.example/quoted.bin"),
                (13, "http://[::1]:8080/local.bin")
            ]
        );
        // The duplicate key never carries the login.
        assert_eq!(cands[2].key, "https://cdn.example/c.zip");
        assert_eq!(
            judged,
            vec![
                (4, BatchOutcome::DuplicateLine { line: 1 }),
                (5, BatchOutcome::Invalid { reason: InvalidReason::UnsupportedScheme }),
                (6, BatchOutcome::Invalid { reason: InvalidReason::UnsupportedScheme }),
                (8, BatchOutcome::Invalid { reason: InvalidReason::UnsupportedScheme }),
                (10, BatchOutcome::Invalid { reason: InvalidReason::NotAUrl }),
                (12, BatchOutcome::AlreadyAdded { id: DownloadId(7) }),
            ]
        );
        // A repeat of a line with a login is reported without it.
        let (_, j) = parse("https://u:pw@h.example/f\nhttps://u:pw@h.example/f\n", &HashMap::new());
        assert_eq!(j[0].url, "https://h.example/f");
    }

    /// A refused line is reported as typed, but never with the login written
    /// into it (found by the Final Proof Pack's batch fuzzer: `tp://u:p@…`, a
    /// one-letter slip of `ftp`, came back with its password).
    #[test]
    fn a_refused_line_is_reported_without_its_login() {
        // Written loosely (one slash, a stray `>`): the URL parser still reads a login there.
        let long = format!("ftp:/>u:longpw@h.example/{}", "a".repeat(MAX_URL_BYTES));
        // A host no parser accepts (a space), written loosely: the login is still cut out.
        let unparsable = "ftp:/>u:loosepw@c e.example/x";
        let text = format!("tp://user:secret@cdn.example/x#frag\ngopher://u:hunter2@h.example/f\n{long}\nhttp://u:pw@[not-an-address/x\n{unparsable}\n");
        let (cands, judged) = parse(&text, &HashMap::new());
        assert!(cands.is_empty());
        assert_eq!(judged.len(), 5);
        assert!(!judged[4].url.contains("loosepw"), "{:?}", judged[4]);
        for j in &judged {
            assert!(!j.url.contains("secret") && !j.url.contains("hunter2") && !j.url.contains("longpw") && !j.url.contains(":pw@"), "{j:?}");
        }
        assert_eq!(judged[3].url, "http://[not-an-address/x");
        assert_eq!(judged[0].url, "tp://cdn.example/x");
        assert_eq!(judged[1].url, "gopher://h.example/f");
        assert_eq!(judged[0].outcome, BatchOutcome::Invalid { reason: InvalidReason::UnsupportedScheme });
        assert_eq!(judged[2].outcome, BatchOutcome::Invalid { reason: InvalidReason::TooLong });
    }

    /// Found by the final gate's fuzzing (50,000 cases): cutting one loose
    /// login out (`ftp:@` has an empty one) left `ftp://u:p@…`, a URL with a
    /// login of its own, and that one was reported back whole.
    #[test]
    fn a_login_uncovered_by_cutting_another_is_cut_too() {
        let text = "ftp:@//u:hidden1@c.example/x#frag\nftp:@@//u:hidden2@c e.example/x\nhttps:@//u:hidden3@h.example/f\n";
        let (_, judged) = parse(text, &HashMap::new());
        assert_eq!(judged.len(), 3);
        for j in &judged {
            assert!(!j.url.contains("hidden"), "{j:?}");
            if let Ok(u) = url::Url::parse(&j.url) {
                assert!(u.password().is_none() && u.username().is_empty(), "{j:?}");
            }
        }
    }

    fn urls(line: &str) -> Vec<String> {
        expand(line).unwrap().unwrap()
    }

    /// ENG-072: the ranges IDM users write, zero padding and steps.
    #[test]
    fn ranges_expand_with_padding_steps_and_letters() {
        let v = urls("https://cdn.example/img[01-99].jpg");
        assert_eq!(v.len(), 99);
        assert_eq!((v[0].as_str(), v[8].as_str(), v[98].as_str()), ("https://cdn.example/img01.jpg", "https://cdn.example/img09.jpg", "https://cdn.example/img99.jpg"));
        let v = urls("https://cdn.example/part[1-10].bin");
        assert_eq!((v[0].as_str(), v[9].as_str()), ("https://cdn.example/part1.bin", "https://cdn.example/part10.bin"), "no padding unless the first bound has a leading zero");
        assert_eq!(urls("https://h.example/[001-100].ts")[99], "https://h.example/100.ts");
        assert_eq!(urls("https://h.example/f[0-100:25]"), ["https://h.example/f0", "https://h.example/f25", "https://h.example/f50", "https://h.example/f75", "https://h.example/f100"]);
        assert_eq!(urls("https://h.example/f[1-10:4]"), ["https://h.example/f1", "https://h.example/f5", "https://h.example/f9"], "a step that overshoots stops before the end");
        assert_eq!(urls("https://h.example/[a-e]"), ["https://h.example/a", "https://h.example/b", "https://h.example/c", "https://h.example/d", "https://h.example/e"]);
        assert_eq!(urls("https://h.example/[Z-X]"), ["https://h.example/Z", "https://h.example/Y", "https://h.example/X"], "counting down");
        assert_eq!(urls("https://h.example/[a-z:5]").len(), 6);
        assert_eq!(urls("https://h.example/v[3-1]"), ["https://h.example/v3", "https://h.example/v2", "https://h.example/v1"]);
        // Several ranges: the leftmost changes slowest.
        assert_eq!(urls("https://h.example/s[1-2]/e[01-03].mp4"), [
            "https://h.example/s1/e01.mp4",
            "https://h.example/s1/e02.mp4",
            "https://h.example/s1/e03.mp4",
            "https://h.example/s2/e01.mp4",
            "https://h.example/s2/e02.mp4",
            "https://h.example/s2/e03.mp4",
        ]);
    }

    #[test]
    fn brackets_that_are_not_ranges_stay_as_they_are() {
        assert_eq!(expand("http://[::1]:8080/local.bin").unwrap(), None, "an IPv6 host");
        assert_eq!(expand("http://[2001:db8::1]/x").unwrap(), None);
        assert_eq!(expand("https://h.example/[draft]/a-b.zip").unwrap(), None);
        assert_eq!(expand("https://h.example/[a-Z]").unwrap(), None, "mixed case is not a letter range");
        assert_eq!(expand("https://h.example/[1-b]").unwrap(), None);
        assert_eq!(expand("https://h.example/open[1-3").unwrap(), None, "unclosed");
        // An IPv6 host and a range in one line: only the range expands.
        assert_eq!(urls("http://[::1]:8080/p[1-2]"), ["http://[::1]:8080/p1", "http://[::1]:8080/p2"]);
        assert_eq!(expand("https://h.example/f[1-9:0]"), Err(InvalidReason::BadPattern));
    }

    #[test]
    fn a_pattern_too_large_is_refused_before_it_is_built() {
        assert_eq!(pattern_count("https://h.example/[1-999999999999999999]").unwrap(), 999_999_999_999_999_999);
        assert_eq!(expand("https://h.example/[1-999999999999999999]"), Err(InvalidReason::PatternTooLarge));
        // The product counts: 40 × 40 is over the line limit.
        assert_eq!(expand("https://h.example/[1-40]/[1-40]"), Err(InvalidReason::PatternTooLarge));
        assert_eq!(urls("https://h.example/[1-1000]").len(), MAX_PATTERN_ITEMS);
        let saturating = format!("https://h.example/{}", "[1-999999999999999999]".repeat(4));
        assert_eq!(pattern_count(&saturating).unwrap(), u64::MAX);
    }

    /// Each expanded URL is judged as a line of its own; the preview's count
    /// is what a batch adds.
    #[test]
    fn expanded_urls_are_judged_one_by_one_and_the_preview_counts_what_is_added() {
        let mut existing = HashMap::new();
        existing.insert(dedupe_key("https://h.example/f3.bin"), DownloadId(9));
        let text = "https://h.example/f[1-5].bin\nhttps://h.example/f2.bin\njavascript:[1-3]\nhttps://u:pw@h.example/g[1-2]\nhttp://[::1]:9/x\nhttps://h.example/f[1-9:0]\n";
        let (cands, judged) = parse_with(text, &existing, true);
        let got: Vec<(u32, Option<u32>, &str)> = cands.iter().map(|c| (c.line, c.index, c.url.as_str())).collect();
        assert_eq!(got, vec![
            (1, Some(1), "https://h.example/f1.bin"),
            (1, Some(2), "https://h.example/f2.bin"),
            (1, Some(4), "https://h.example/f4.bin"),
            (1, Some(5), "https://h.example/f5.bin"),
            (4, Some(1), "https://u:pw@h.example/g1"),
            (4, Some(2), "https://u:pw@h.example/g2"),
            (5, None, "http://[::1]:9/x"),
        ]);
        let j: Vec<(u32, Option<u32>, BatchOutcome)> = judged.iter().map(|i| (i.line, i.index, i.outcome.clone())).collect();
        assert_eq!(j, vec![
            (1, Some(3), BatchOutcome::AlreadyAdded { id: DownloadId(9) }),
            (2, None, BatchOutcome::DuplicateLine { line: 1 }),
            (3, Some(1), BatchOutcome::Invalid { reason: InvalidReason::UnsupportedScheme }),
            (3, Some(2), BatchOutcome::Invalid { reason: InvalidReason::UnsupportedScheme }),
            (3, Some(3), BatchOutcome::Invalid { reason: InvalidReason::UnsupportedScheme }),
            (6, None, BatchOutcome::Invalid { reason: InvalidReason::BadPattern }),
        ]);
        assert!(judged.iter().all(|i| !i.url.contains("pw@")));
        let p = preview(text, &existing, true);
        assert_eq!((p.new, p.duplicates, p.invalid), (cands.len(), 2, 4));
        assert_eq!(p.items.iter().filter(|i| matches!(i.outcome, BatchOutcome::Added { .. })).count(), p.new);
        assert!(p.items.iter().all(|i| !i.url.contains("pw@")), "a preview never shows a login");
        assert!(p.items.windows(2).all(|w| (w[0].line, w[0].index) <= (w[1].line, w[1].index)), "in line order");
        // Without `patterns`, brackets are the URL's own.
        let (c, _) = parse_with("https://h.example/f[1-5].bin\n", &HashMap::new(), false);
        assert_eq!(c.len(), 1);
    }

    #[test]
    fn a_batch_of_plain_links_takes_exactly_its_limit() {
        let lines = |n: usize| (0..n).map(|i| format!("https://h.example/f{i}.zip\n")).collect::<String>();
        let (cands, judged) = parse(&lines(MAX_ITEMS), &HashMap::new());
        assert_eq!((cands.len(), judged.len()), (MAX_ITEMS, 0), "exactly the limit: every link a candidate");
        let (cands, judged) = parse(&lines(MAX_ITEMS + 1), &HashMap::new());
        assert_eq!(cands.len(), MAX_ITEMS);
        assert_eq!(judged.len(), 1);
        assert_eq!((judged[0].line as usize, &judged[0].outcome), (MAX_ITEMS + 1, &BatchOutcome::Invalid { reason: InvalidReason::TooMany }));
    }

    #[test]
    fn expansions_stay_inside_the_batch_limit() {
        // Two lines of 1000: the first fills the batch; the second is one
        // "too many", not a thousand.
        let text = "https://a.example/[1-1000]\nhttps://b.example/[1-1000]\nhttps://c.example/x\n";
        let (cands, judged) = parse_with(text, &HashMap::new(), true);
        assert_eq!(cands.len(), MAX_ITEMS);
        assert_eq!(judged.len(), 2, "{judged:?}");
        assert!(judged.iter().all(|j| j.outcome == BatchOutcome::Invalid { reason: InvalidReason::TooMany } && j.index.is_none()));
        // A pattern crossing the limit: what fits is added, the rest is too many.
        let text = "https://a.example/[1-999]\nhttps://b.example/[1-5]\n";
        let (cands, judged) = parse_with(text, &HashMap::new(), true);
        assert_eq!((cands.len(), judged.len()), (MAX_ITEMS, 4));
        // Pasted text of many pattern lines stays bounded in work and output.
        let many: String = (0..2000).map(|i| format!("https://h{i}.example/[1-1000]\n")).collect();
        let (cands, judged) = parse_with(&many, &HashMap::new(), true);
        assert_eq!(cands.len(), MAX_ITEMS);
        assert_eq!(judged.len(), 1999);
    }

    #[test]
    fn pathological_input_is_bounded() {
        let many: String = (0..MAX_ITEMS + 5).map(|i| format!("https://h.example/{i}\n")).collect();
        let (cands, judged) = parse(&many, &HashMap::new());
        assert_eq!(cands.len(), MAX_ITEMS);
        assert_eq!(judged.len(), 5);
        assert!(judged.iter().all(|j| j.outcome == BatchOutcome::Invalid { reason: InvalidReason::TooMany }));

        let long = format!("https://h.example/{}", "a".repeat(MAX_URL_BYTES));
        let (cands, judged) = parse(&long, &HashMap::new());
        assert!(cands.is_empty());
        assert_eq!(judged[0].outcome, BatchOutcome::Invalid { reason: InvalidReason::TooLong });
        assert!(judged[0].url.chars().count() <= 300, "the echoed URL is bounded too");

        let huge = "x".repeat(MAX_TEXT_BYTES + 1);
        let (cands, judged) = parse(&huge, &HashMap::new());
        assert!(cands.is_empty() && judged.len() == 1);
    }
}
