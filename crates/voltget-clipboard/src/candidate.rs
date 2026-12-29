// SPDX-License-Identifier: AGPL-3.0-only
//! What a piece of copied text turns out to be worth offering, if anything.
//!
//! This is the whole of the decision, and it is deliberately pure: text in,
//! links out, no Win32 and no idea what a download is. Everything about it is
//! testable on any platform, which matters because the interesting cases are
//! the hostile ones and none of them need a clipboard to exercise.
//!
//! Two rules shape it.
//!
//! **A link must say what it is.** Only an explicit `http://`, `https://` or
//! `magnet:?` prefix counts. Bare `example.com` does not, however much it
//! looks like a host: the user copies prose all day, and a monitor that
//! guesses is a monitor people turn off. VoltGet's engine accepts `http` and
//! `https` and nothing else (`net::client` refuses the rest), so recognising
//! more here would only produce candidates the Add window would reject.
//!
//! **A link that reads as something it is not is not a candidate.** The text
//! goes in front of the user in a prompt, so a bidirectional override in a
//! host would show them one name and hand VoltGet another. That is the same
//! rule file names go through, and it is [`voltget_core::paths::is_deceptive`]
//! rather than a second copy of the character list, because two copies drift.
//!
//! **A link must name a file** (Owner Override 05). People copy web pages,
//! videos' pages, search results and articles all day; none of those is an
//! interruption worth making. A direct link is offered only when the link
//! itself shows it is a file download: its last path segment names a type of
//! file people download ([`FILE_TYPES`]), or it carries the answer its server
//! will give — a signed storage link's `response-content-disposition` (S3,
//! Google Cloud) or `rscd` (Azure) saying `attachment` or naming such a file,
//! or a `filename=` naming one. A word like "download" in a link proves
//! nothing. Nothing here contacts the link's server: the clipboard never
//! leaves the machine to be classified, and an uncertain link is left for the
//! user to add, never offered. A magnet is a download by definition.

use std::collections::BTreeSet;

use serde::Serialize;

/// One link found in copied text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Link {
    pub url: String,
    pub kind: Kind,
}

/// Which of VoltGet's two add flows a link belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// `http`/`https`: the Add Download window.
    Direct,
    /// `magnet:?`: the Add Torrent window.
    Magnet,
}

/// What a clipboard change turned out to hold. Never empty.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Candidate {
    pub links: Vec<Link>,
}

impl Candidate {
    /// The single link, when there is exactly one.
    pub fn only(&self) -> Option<&Link> {
        match self.links.as_slice() {
            [one] => Some(one),
            _ => None,
        }
    }
}

/// The limits and exclusions a scan runs under.
#[derive(Debug, Clone)]
pub struct Policy {
    /// Characters of clipboard text to look at. Copying a whole document
    /// should cost a bounded scan, not a proportional one.
    pub max_text: usize,
    /// Links to offer from one copy. Past this the copy is a document, not a
    /// download list, and offering forty is offering none.
    pub max_links: usize,
    /// Domains and hosts the user asked not to be prompted about. A plain
    /// entry is a domain: `example.com` covers it and `cdn.example.com`. An
    /// entry starting with `=` is one exact host: `=files.example.com`.
    pub excluded_hosts: Vec<String>,
    /// File extensions that should never prompt, without the dot.
    pub excluded_extensions: Vec<String>,
    /// Patterns over the whole link, case-insensitive, where `*` matches any
    /// run of characters: `*/login*`, `https://intranet.*`.
    pub excluded_patterns: Vec<String>,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            // A long email with a link at the end still gets scanned; a
            // copied novel does not get scanned twice over.
            max_text: 64 * 1024,
            max_links: 64,
            excluded_hosts: Vec::new(),
            excluded_extensions: Vec::new(),
            excluded_patterns: Vec::new(),
        }
    }
}

/// Characters that wrap a link in ordinary writing, at either end.
const WRAPPERS: &[char] = &['(', ')', '[', ']', '{', '}', '<', '>', '"', '\'', '`', '\u{201c}', '\u{201d}', '\u{2018}', '\u{2019}'];
/// Punctuation that ends a sentence rather than a URL.
const TRAILING: &[char] = &['.', ',', ';', ':', '!', '?'];

/// Find the links in `text`, or `None` if it holds none worth offering.
pub fn scan(text: &str, policy: &Policy) -> Option<Candidate> {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut links: Vec<Link> = Vec::new();

    // `char_indices` rather than a byte slice: cutting a long paste in the
    // middle of a character would panic, and the cap is about work done, not
    // about bytes exactly.
    let end = text.char_indices().nth(policy.max_text).map_or(text.len(), |(i, _)| i);
    for token in text[..end].split_whitespace() {
        let Some(raw) = trim_token(token) else { continue };
        let Some(kind) = scheme_of(raw) else { continue };
        if !acceptable(raw, kind, policy) {
            continue;
        }
        // A page, a video's page, a search: silent. Only a file is offered.
        if kind == Kind::Direct && !names_a_file(raw) {
            continue;
        }
        // Copying the same link twice in one paste is one offer.
        if seen.insert(raw) {
            links.push(Link { url: raw.to_string(), kind });
            if links.len() >= policy.max_links {
                break;
            }
        }
    }

    (!links.is_empty()).then_some(Candidate { links })
}

/// Strip what surrounds a link in prose: brackets, quotes, sentence
/// punctuation, and the invisible marks RTL text puts around a Latin run.
///
/// Returns `None` for a token that is nothing but punctuation.
fn trim_token(token: &str) -> Option<&str> {
    let strip = |c: char| WRAPPERS.contains(&c) || voltget_core::paths::is_deceptive(c);
    let token = token.trim_matches(strip);
    // Only the end loses sentence punctuation: a leading dot is not a thing a
    // URL survives anyway, and stripping it would invent one.
    let token = token.trim_end_matches(|c| TRAILING.contains(&c) || strip(c));
    (!token.is_empty()).then_some(token)
}

/// The schemes the Add window takes as a direct download: the same list as
/// `voltget_app_api::batch::SCHEMES`. Offering one it refuses would produce a
/// candidate that could only fail; leaving out one it takes would ignore a
/// link VoltGet can download.
const DIRECT: [&str; 8] = ["http://", "https://", "ftp://", "ftps://", "ftpes://", "mms://", "mmsh://", "mmst://"];

/// The flow a token belongs to, if its scheme names one.
fn scheme_of(token: &str) -> Option<Kind> {
    let lower = token.to_ascii_lowercase();
    if DIRECT.iter().any(|s| lower.starts_with(s)) {
        // A scheme and nothing after it is not a link.
        let rest = &token[token.find("//").map_or(token.len(), |i| i + 2)..];
        return (!rest.is_empty()).then_some(Kind::Direct);
    }
    // `magnet:?xt=…`. The `?` is required: `magnet:` alone carries nothing.
    lower.starts_with("magnet:?").then_some(Kind::Magnet)
}

/// Whether this link may be offered at all.
fn acceptable(url: &str, kind: Kind, policy: &Policy) -> bool {
    // A link that reads as something it is not never reaches the user: the
    // prompt would show one thing and add another.
    if url.chars().any(voltget_core::paths::is_deceptive) {
        return false;
    }
    if url.chars().any(|c| (c as u32) < 0x20) {
        return false;
    }
    if policy.excluded_patterns.iter().any(|p| pattern_matches(p, url)) {
        return false;
    }
    if kind == Kind::Magnet {
        // A magnet has no host and no file name to exclude on.
        return true;
    }
    let Some(host) = host_of(url) else { return false };
    if host.is_empty() {
        return false;
    }
    if policy.excluded_hosts.iter().any(|x| host_matches(&host, x)) {
        return false;
    }
    if let Some(ext) = extension_of(url) {
        if policy.excluded_extensions.iter().any(|x| x.eq_ignore_ascii_case(&ext)) {
            return false;
        }
    }
    true
}

/// The host of an `http(s)` URL, lowercased, without credentials or port.
pub fn host_of(url: &str) -> Option<String> {
    let after = url.split_once("//")?.1;
    let authority = after.split(['/', '?', '#']).next()?;
    // `user:pass@host` — the host is what follows the last `@`.
    let authority = authority.rsplit('@').next()?;
    // `[::1]:8080` keeps its brackets; anything else splits on the port.
    let host = if let Some(rest) = authority.strip_prefix('[') {
        rest.split(']').next()?
    } else {
        authority.split(':').next()?
    };
    Some(host.to_ascii_lowercase())
}

/// Whether `host` is `pattern` or a subdomain of it; with a leading `=`,
/// whether it is exactly that host.
fn host_matches(host: &str, pattern: &str) -> bool {
    let pattern = pattern.trim().to_ascii_lowercase();
    if let Some(exact) = pattern.strip_prefix('=') {
        return !exact.is_empty() && host == exact.trim();
    }
    let pattern = pattern.trim_start_matches('.');
    if pattern.is_empty() {
        return false;
    }
    host == pattern || host.ends_with(&format!(".{pattern}"))
}

/// `*` matches any run of characters; nothing else is special. Case-insensitive.
fn pattern_matches(pattern: &str, text: &str) -> bool {
    let pattern = pattern.trim().to_lowercase();
    if pattern.is_empty() {
        return false;
    }
    let text = text.to_lowercase();
    let parts: Vec<&str> = pattern.split('*').collect();
    let mut rest = text.as_str();
    for (i, part) in parts.iter().enumerate() {
        if i == 0 {
            match rest.strip_prefix(part) {
                Some(r) => rest = r,
                None => return false,
            }
        } else if i == parts.len() - 1 {
            return part.is_empty() || rest.ends_with(part);
        } else {
            match rest.find(part) {
                Some(at) => rest = &rest[at + part.len()..],
                None => return false,
            }
        }
    }
    rest.is_empty()
}

/// The extension of the last path segment, lowercased, without the dot. The
/// host is not a path segment: `https://example.com` has no extension.
fn extension_of(url: &str) -> Option<String> {
    let last = last_segment(url)?;
    let (_, ext) = last.rsplit_once('.')?;
    (!ext.is_empty() && ext.len() <= 8 && ext.chars().all(|c| c.is_ascii_alphanumeric()))
        .then(|| ext.to_ascii_lowercase())
}

/// The last segment of a URL's path (after the host, before `?` and `#`);
/// `None` when it has no path.
fn last_segment(url: &str) -> Option<&str> {
    let rest = url.split_once("//")?.1;
    let rest = rest.split(['?', '#']).next()?;
    let path = &rest[rest.find('/')?..];
    path.rsplit('/').next()
}

/// The types of file VoltGet offers to download when one is copied: archives,
/// disk images, installers and packages, documents, video and audio, and
/// torrents — what its categories hold (`voltget-app-api` categories), less
/// what a link usually *shows* rather than downloads: web pages and their
/// assets, images, plain text and markup, source code, scripts.
pub const FILE_TYPES: &[&str] = &[
    // Archives.
    "zip", "rar", "7z", "tar", "gz", "tgz", "bz2", "tbz2", "xz", "txz", "zst", "lz", "lzma", "cab",
    // Disk images.
    "iso", "img", "vhd", "vhdx", "dmg",
    // Installers and packages.
    "exe", "msi", "msix", "msixbundle", "appx", "appxbundle", "msu", "apk", "xapk", "deb", "rpm", "appimage", "pkg",
    // Documents.
    "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp", "rtf", "epub", "mobi", "djvu", "xps",
    // Video.
    "mp4", "mkv", "webm", "avi", "mov", "wmv", "flv", "m4v", "mpg", "mpeg", "3gp",
    // Audio.
    "mp3", "m4a", "aac", "flac", "wav", "ogg", "opus", "wma", "aiff",
    // Torrents.
    "torrent",
];

/// Extensions that name a page: a `filename=` on one of these is the page's
/// own parameter, not what it answers with.
const PAGE_TYPES: &[&str] = &["html", "htm", "xhtml", "php", "asp", "aspx", "jsp", "cgi", "shtml", "cfm"];

/// Whether `name` (a path segment or a file name) is a file of a type in
/// [`FILE_TYPES`]: `setup.exe`, `Backup.TAR.GZ`. A bare `.zip` is not a name.
fn is_file_name(name: &str) -> bool {
    let name = name.rsplit(['/', '\\']).next().unwrap_or(name).trim();
    match name.rsplit_once('.') {
        Some((stem, ext)) => !stem.is_empty() && FILE_TYPES.iter().any(|t| t.eq_ignore_ascii_case(ext)),
        None => false,
    }
}

/// Whether a direct link clearly names a file to download (the module's
/// third rule): by its path, or by what it says its server will answer.
pub fn names_a_file(url: &str) -> bool {
    if last_segment(url).is_some_and(|s| is_file_name(&decode(s))) {
        return true;
    }
    let Some(query) = url.split('#').next().and_then(|u| u.split_once('?')).map(|(_, q)| q) else { return false };
    let page = extension_of(url).is_some_and(|e| PAGE_TYPES.contains(&e.as_str()));
    query.split('&').any(|pair| {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        match decode(key).to_ascii_lowercase().as_str() {
            // What a signed storage link tells its server to answer with.
            "response-content-disposition" | "rscd" => disposition_names_a_file(&decode(value)),
            "filename" => !page && is_file_name(&decode(value)),
            _ => false,
        }
    })
}

/// A Content-Disposition that makes the answer a download: `attachment`, or
/// a `filename` naming a file of a type in [`FILE_TYPES`].
fn disposition_names_a_file(value: &str) -> bool {
    let lower = value.trim().to_ascii_lowercase();
    if lower.starts_with("attachment") {
        return true;
    }
    lower.split(';').any(|part| {
        let part = part.trim();
        let name = part.strip_prefix("filename*=").map(|v| v.rsplit("''").next().unwrap_or(v)).or_else(|| part.strip_prefix("filename="));
        name.is_some_and(|n| is_file_name(&decode(n.trim_matches('"'))))
    })
}

/// Percent-decoding of a query part (`+` is a space there), lossy on a byte
/// sequence that is not UTF-8. Only to read the link; the link itself is
/// passed on exactly as copied.
fn decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(b: u8) -> Option<u8> {
    (b as char).to_digit(16).map(|d| d as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan1(text: &str) -> Option<Candidate> {
        scan(text, &Policy::default())
    }

    fn urls(text: &str) -> Vec<String> {
        scan1(text).map(|c| c.links.into_iter().map(|l| l.url).collect()).unwrap_or_default()
    }

    #[test]
    fn a_bare_link_is_a_candidate_and_prose_is_not() {
        assert_eq!(urls("https://example.com/file.zip"), ["https://example.com/file.zip"]);
        assert_eq!(urls("http://example.com/a.iso"), ["http://example.com/a.iso"]);
        // A scheme is required. Guessing at prose is how a monitor earns
        // being switched off.
        assert!(scan1("example.com/file.zip").is_none());
        assert!(scan1("just some copied words").is_none());
        assert!(scan1("").is_none());
        assert!(scan1("   \n\t ").is_none());
        // A scheme with nothing after it is not a link.
        assert!(scan1("https://").is_none());
    }

    #[test]
    fn a_link_inside_a_sentence_comes_out_without_the_sentence() {
        assert_eq!(urls("Download here: https://example.com/file.zip"), ["https://example.com/file.zip"]);
        assert_eq!(urls("see https://example.com/a.zip."), ["https://example.com/a.zip"]);
        assert_eq!(urls("(https://example.com/a.zip)"), ["https://example.com/a.zip"]);
        assert_eq!(urls("<https://example.com/a.zip>"), ["https://example.com/a.zip"]);
        assert_eq!(urls("\"https://example.com/a.zip\","), ["https://example.com/a.zip"]);
        // A query string keeps its punctuation; only the outside is trimmed.
        assert_eq!(urls("https://example.com/a.zip?x=1&y=2!"), ["https://example.com/a.zip?x=1&y=2"]);
    }

    #[test]
    fn a_magnet_goes_to_the_torrent_flow_and_nothing_else_does() {
        let hash = "a".repeat(40);
        let magnet = format!("magnet:?xt=urn:btih:{hash}&dn=Thing");
        let c = scan1(&magnet).expect("a candidate");
        assert_eq!(c.links[0].kind, Kind::Magnet);
        assert_eq!(c.links[0].url, magnet);
        // `magnet:` with no query carries nothing to add.
        assert!(scan1("magnet:").is_none());
        // What the Add window takes is offered as a download; FTP was once
        // left out, from before the Core downloaded it.
        for url in ["ftp://example.com/file.zip", "ftpes://example.com/f.iso", "ftps://example.com/f.iso", "mms://media.example/clip.wmv"] {
            assert_eq!(scan1(url).expect(url).links[0].kind, Kind::Direct, "{url}");
        }
        assert!(scan1("ftp://").is_none(), "a scheme alone is not a link");
        // Schemes it refuses are not.
        assert!(scan1("sftp://example.com/file.zip").is_none());
        assert!(scan1("file:///C:/Windows/win.ini").is_none());
        assert!(scan1("javascript:alert(1)").is_none());
    }

    #[test]
    fn several_links_come_back_in_order_and_once_each() {
        let text = "https://a.example/1.zip and https://b.example/2.zip\nhttps://a.example/1.zip";
        assert_eq!(urls(text), ["https://a.example/1.zip", "https://b.example/2.zip"]);
    }

    #[test]
    fn a_link_that_reads_as_something_else_is_not_offered() {
        // The prompt shows the user this text. A direction override would
        // show them one host and hand VoltGet another.
        let deceptive = format!("https://example.com/invoice{}fdp.exe", '\u{202e}');
        assert!(scan1(&deceptive).is_none(), "a bidi override must not reach the prompt");
        assert!(scan1("https://exa\u{200b}mple.com/a.zip").is_none(), "a zero-width space hides a different host");
        assert!(scan1("https://example.com/\u{2066}a.zip").is_none());
        // But the marks RTL text *wraps* a link in are stripped, not fatal:
        // the link itself is clean once they are off.
        let wrapped = format!("{}https://example.com/a.zip{}", '\u{2066}', '\u{2069}');
        assert_eq!(urls(&wrapped), ["https://example.com/a.zip"]);
    }

    #[test]
    fn arabic_text_around_a_link_leaves_the_link_alone() {
        let text = "\u{062d}\u{0645}\u{0644} \u{0645}\u{0646} \u{0647}\u{0646}\u{0627}: https://example.com/\u{0645}\u{0644}\u{0641}.zip";
        assert_eq!(urls(text), ["https://example.com/\u{0645}\u{0644}\u{0641}.zip"]);
    }

    #[test]
    fn a_percent_encoded_link_is_passed_through_exactly() {
        // Decoding is the Add pipeline's job and happens once, there. The
        // monitor must not "helpfully" decode and hand on a different URL.
        let url = "https://example.com/Season%201.zip";
        assert_eq!(urls(url), [url]);
    }

    /// The one that matters most, and the spec's own example.
    ///
    /// A clipboard holds whatever was around the link — a password, a token,
    /// the rest of the email. The scan's result is the links and only the
    /// links, and this checks the serialised form as well as the debug one,
    /// because the serialised form is what crosses to the renderer.
    #[test]
    fn the_text_a_link_was_found_in_does_not_travel_with_it() {
        let text = "password=SECRET https://example.com/file.zip token=ABC";
        let c = scan1(text).expect("the link is found");
        assert_eq!(urls(text), ["https://example.com/file.zip"]);

        let wire = serde_json::to_string(&c).expect("serialises");
        let debug = format!("{c:?}");
        for leak in ["SECRET", "ABC", "password", "token="] {
            assert!(!wire.contains(leak), "{leak} reached the renderer: {wire}");
            assert!(!debug.contains(leak), "{leak} could reach a log: {debug}");
        }
    }

    /// A long link is offered whole. Where the limit on a URL belongs is the
    /// Core, which has one and reports it; truncating here would hand the
    /// user a link that looks right and downloads nothing.
    #[test]
    fn a_very_long_link_arrives_intact_rather_than_cut() {
        let url = format!("https://example.com/file.zip?token={}", "a".repeat(2000));
        let got = urls(&format!("here you go: {url} thanks"));
        assert_eq!(got, [url]);
    }

    #[test]
    fn exact_hosts_and_patterns_are_skipped_too() {
        let policy = Policy {
            excluded_hosts: vec!["=files.example.com".into()],
            excluded_patterns: vec!["*/login*".into(), "https://intranet.*".into()],
            ..Policy::default()
        };
        let none = |t: &str| scan(t, &policy).is_none();
        assert!(none("https://files.example.com/a.zip"), "the exact host");
        assert!(scan("https://cdn.files.example.com/b.zip", &policy).is_some(), "an exact host covers only itself");
        assert!(none("https://site.test/login?next=/x.zip"), "a pattern anywhere in the link");
        assert!(none("https://intranet.corp/c.iso"));
        assert!(scan("https://ok.test/d.iso", &policy).is_some());
        // A pattern covers magnets as well.
        let policy = Policy { excluded_patterns: vec!["magnet:*".into()], ..Policy::default() };
        assert!(scan(&format!("magnet:?xt=urn:btih:{}", "c".repeat(40)), &policy).is_none());
        assert!(!pattern_matches("", "x"));
        assert!(pattern_matches("*.ISO", "https://a.test/x.iso"));
    }

    #[test]
    fn excluded_hosts_and_extensions_are_skipped() {
        let policy = Policy {
            excluded_hosts: vec!["example.com".into(), ".ads.test".into()],
            excluded_extensions: vec!["html".into()],
            ..Policy::default()
        };
        let none = |t: &str| scan(t, &policy).is_none();
        assert!(none("https://example.com/a.zip"), "the host itself");
        assert!(none("https://cdn.example.com/a.zip"), "and its subdomains");
        assert!(none("https://x.ads.test/a.zip"));
        assert!(none("https://other.test/page.html"), "by extension");
        // A near miss is not a match.
        assert!(scan("https://notexample.com/a.zip", &policy).is_some());
        assert!(scan("https://other.test/a.zip", &policy).is_some());
        // A magnet has no host to exclude on and is unaffected.
        assert!(scan(&format!("magnet:?xt=urn:btih:{}", "b".repeat(40)), &policy).is_some());
    }

    #[test]
    fn the_scan_is_bounded_in_both_directions() {
        // A very long URL is still one link, and is not truncated.
        let long = format!("https://example.com/{}.zip", "a".repeat(4000));
        assert_eq!(urls(&long), [long.as_str()]);

        // A document's worth of links stops at the cap rather than becoming
        // a prompt about forty things.
        let many: String = (0..200).map(|i| format!("https://example.com/{i}.zip\n")).collect();
        let c = scan1(&many).expect("candidates");
        assert_eq!(c.links.len(), Policy::default().max_links);

        // And text past the cap is not scanned at all.
        let policy = Policy { max_text: 20, ..Policy::default() };
        assert!(scan(&format!("{} https://example.com/a.zip", "x".repeat(100)), &policy).is_none());
        // The cap counts characters, so a multi-byte paste cannot split one.
        let arabic = "\u{0639}".repeat(50);
        assert!(scan(&format!("{arabic} https://example.com/a.zip"), &policy).is_none());
    }

    #[test]
    fn only_reports_the_single_link_and_nothing_else() {
        assert!(scan1("https://a.example/1.zip").unwrap().only().is_some());
        assert!(scan1("https://a.example/1.zip https://b.example/2.zip").unwrap().only().is_none());
    }

    #[test]
    fn hosts_are_read_the_way_a_browser_reads_them() {
        assert_eq!(host_of("https://Example.COM/a").as_deref(), Some("example.com"));
        assert_eq!(host_of("https://user:pw@example.com:8443/a").as_deref(), Some("example.com"));
        assert_eq!(host_of("http://[::1]:8080/a").as_deref(), Some("::1"));
        assert_eq!(host_of("https://example.com").as_deref(), Some("example.com"));
        assert_eq!(host_of("not a url"), None);
        // An empty authority is not a host, so it cannot match an exclusion.
        assert!(scan1("https:///a.zip").is_none());
    }

    #[test]
    fn control_characters_never_reach_a_prompt() {
        assert!(scan1("https://example.com/a\u{0007}.zip").is_none());
    }

    // ── Owner Override 05: only a link that names a file interrupts ──

    #[test]
    fn plain_text_and_ordinary_web_links_are_silent() {
        for text in [
            "Meeting moved to 3 pm, see you there",
            "https://example.com",
            "https://example.com/",
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ",
            "https://www.google.com/search?q=voltget+download+manager",
            "https://www.bing.com/search?q=7zip",
            "https://en.wikipedia.org/wiki/Download_manager",
            "https://news.example.com/2026/10/article-about-zip-files",
            "https://twitter.com/someone/status/1234567890",
            "https://www.facebook.com/groups/123/posts/456",
            "https://www.reddit.com/r/windows/comments/abc/which_iso/",
            "https://github.com/voltget/voltget",
            "https://example.com/page.html",
            "https://example.com/index.php?id=7",
            "https://example.com/images/logo.png",
            "https://example.com/app.js",
            "https://example.com/README.md",
        ] {
            assert!(scan1(text).is_none(), "{text} must not interrupt");
        }
    }

    #[test]
    fn a_direct_file_link_is_offered() {
        for url in [
            "https://example.com/files/archive.zip",
            "https://example.com/a.RAR",
            "https://example.com/b.7z",
            "https://dl.example.com/setup.exe",
            "https://example.com/tool-1.2.msi",
            "https://releases.ubuntu.com/26.04/ubuntu-26.04-desktop-amd64.iso",
            "https://example.com/manual.pdf",
            "https://cdn.example.com/video/clip.mp4?expires=1700000000&sig=abc",
            "https://example.com/backup.tar.gz",
            "https://example.com/album/track.flac#t=10",
            "https://example.com/linux.torrent",
            "https://example.com/My%20Report%202026.docx",
        ] {
            let c = scan1(url).unwrap_or_else(|| panic!("{url} is a file"));
            assert_eq!(c.links[0].kind, Kind::Direct, "{url}");
            // Passed on exactly as copied.
            assert_eq!(c.links[0].url, url);
        }
    }

    #[test]
    fn the_word_download_proves_nothing() {
        for url in [
            "https://example.com/download",
            "https://example.com/downloads/",
            "https://download.example.com/",
            "https://example.com/download.html",
            "https://example.com/download.php?id=42",
            "https://example.com/get?download=1",
            "https://example.com/software/download-now",
            "https://sourceforge.net/projects/thing/files/latest/download",
            "https://example.com/zip",
            "https://example.com/files.zip.html",
        ] {
            assert!(scan1(url).is_none(), "{url} only says download; it is not shown to be a file");
        }
    }

    #[test]
    fn an_extensionless_link_that_carries_its_files_answer_is_offered() {
        // S3 / Google Cloud signed links: the disposition the server will send.
        assert!(scan1("https://bucket.s3.amazonaws.com/abc123?X-Amz-Signature=f00&response-content-disposition=attachment%3B%20filename%3D%22setup.exe%22").is_some());
        assert!(scan1("https://storage.googleapis.com/b/o?response-content-disposition=attachment").is_some());
        // RFC 5987 form, and an inline one naming a file.
        assert!(scan1("https://cdn.example.com/obj/9f8e?response-content-disposition=inline%3B%20filename%2A%3DUTF-8%27%27report%2520final.pdf").is_some());
        // Azure SAS: `rscd`.
        assert!(scan1("https://acct.blob.core.windows.net/c/blob?sv=2024&rscd=attachment%3Bfilename%3Ddata.7z").is_some());
        // A filename parameter naming a file.
        assert!(scan1("https://files.example.com/get/8c1d?filename=Season%201.mkv").is_some());
        // But not one naming a page or nothing, and not on a page.
        assert!(scan1("https://example.com/get/8c1d?filename=index.html").is_none());
        assert!(scan1("https://example.com/view.php?filename=a.zip").is_none(), "a page's own parameter");
        assert!(scan1("https://example.com/get/8c1d?response-content-disposition=inline").is_none());
        assert!(scan1("https://example.com/get/8c1d?file=a.zip").is_none(), "an unknown parameter is not evidence");
        // An extensionless link with no such evidence: left for the user.
        assert!(scan1("https://example.com/files/8c1d2e3f").is_none());
    }

    #[test]
    fn of_several_links_only_the_files_are_offered() {
        let text = "Article: https://news.example.com/story and the file https://example.com/a.zip plus https://youtu.be/x";
        assert_eq!(urls(text), ["https://example.com/a.zip"]);
    }

    #[test]
    fn a_file_is_known_by_its_name_not_by_its_host() {
        assert!(names_a_file("https://example.com/a.zip"));
        assert!(!names_a_file("https://archive.zip"), "a host is not a file name");
        assert!(!names_a_file("https://example.com/.zip"), "a dot file is not a name");
        assert_eq!(extension_of("https://example.com"), None);
        assert_eq!(extension_of("https://example.com/a.ZIP?x=1"), Some("zip".to_string()));
        assert_eq!(decode("a%20b+c%2"), "a b c%2");
    }

    #[test]
    fn a_magnet_is_still_a_download_by_definition() {
        let magnet = format!("magnet:?xt=urn:btih:{}", "d".repeat(40));
        assert_eq!(scan1(&magnet).expect("a magnet").links[0].kind, Kind::Magnet);
    }
}
