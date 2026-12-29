// SPDX-License-Identifier: AGPL-3.0-only
//! Internet Download Manager's download list (`.ef2`, from IDM's
//! Tasks › Export), imported as downloads that wait to be started (ENG-076).
//!
//! The format is plain text: one block per download, `<` on a line of its
//! own, the address on the next, then `name: value` lines, `>` to close.
//!
//! ```text
//! <
//! https://cdn.example/file.zip
//! referer: https://site.example/page
//! User-Agent: Mozilla/5.0 …
//! filename: file.zip
//! cookie: sid=…
//! username: ana
//! password: …
//! >
//! ```
//!
//! IDM writes it in the PC's ANSI code page, or UTF-16 with a byte-order mark;
//! both are read. Every address goes through the same checks as a pasted
//! batch (`batch`): the schemes a download may use, a host, a length limit,
//! duplicates in the file and with downloads already here. A referer is kept
//! only when it is an `http(s)` address. Cookies and logins are secrets: they
//! are imported only when the user asks (`with_credentials`), and then sealed
//! like every other download's (`Debug` never shows them).

use std::collections::{BTreeSet, HashMap};

use serde::{Deserialize, Serialize};

use crate::batch;

/// The largest `.ef2` read (IDM's own lists are a few MB at most).
pub const MAX_BYTES: usize = 32 * 1024 * 1024;
/// The most downloads one import adds.
pub const MAX_ITEMS: usize = 20_000;
const MAX_VALUE: usize = 8192;
const MAX_USER_AGENT: usize = 512;

/// One block of an `.ef2`.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Ef2Item {
    pub url: String,
    pub referer: Option<String>,
    pub file_name: Option<String>,
    pub user_agent: Option<String>,
    pub cookie: Option<String>,
    pub username: Option<String>,
    pub password: Option<String>,
}

impl std::fmt::Debug for Ef2Item {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ef2Item")
            .field("url", &voltget_core::redact::urls(&self.url))
            .field("referer", &self.referer.as_deref().map(voltget_core::redact::urls))
            .field("file_name", &self.file_name)
            .field("cookie", &self.cookie.as_ref().map(|_| "<redacted>"))
            .field("login", &self.username.as_ref().map(|_| "<redacted>"))
            .finish_non_exhaustive()
    }
}

/// The text of an `.ef2`: UTF-16 (LE or BE) or UTF-8 by its byte-order
/// mark; otherwise UTF-8 if it is valid, else the ANSI code page IDM writes
/// (Windows-1252: each byte its own character).
pub fn decode(bytes: &[u8]) -> String {
    let utf16 = |b: &[u8], le: bool| {
        let units: Vec<u16> = b.chunks_exact(2).map(|c| if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) }).collect();
        String::from_utf16_lossy(&units)
    };
    match bytes {
        [0xFF, 0xFE, rest @ ..] => utf16(rest, true),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, false),
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        _ => match std::str::from_utf8(bytes) {
            Ok(s) => s.to_string(),
            Err(_) => bytes.iter().map(|&b| windows_1252(b)).collect(),
        },
    }
}

/// One Windows-1252 byte as a character (0x80–0x9F are not Latin-1).
fn windows_1252(b: u8) -> char {
    const HIGH: [char; 32] = [
        '€', '\u{81}', '‚', 'ƒ', '„', '…', '†', '‡', 'ˆ', '‰', 'Š', '‹', 'Œ', '\u{8D}', 'Ž', '\u{8F}', '\u{90}', '‘', '’', '“', '”', '•', '–', '—', '˜', '™', 'š', '›', 'œ', '\u{9D}', 'ž', 'Ÿ',
    ];
    match b {
        0x80..=0x9F => HIGH[usize::from(b - 0x80)],
        _ => char::from(b),
    }
}

/// Every block of an `.ef2`, as written. `Err` when the file is too large or
/// holds no block at all (it is not an IDM list).
pub fn parse(bytes: &[u8]) -> Result<Vec<Ef2Item>, String> {
    if bytes.len() > MAX_BYTES {
        return Err("the file is larger than an IDM download list can be".into());
    }
    let text = decode(bytes);
    let mut items = Vec::new();
    let mut open: Option<Ef2Item> = None;
    let mut blocks = 0usize;
    for line in text.lines() {
        let line = line.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
        match (line, open.as_mut()) {
            ("<", _) => {
                blocks += 1;
                open = Some(Ef2Item::default());
            }
            (">", Some(_)) => {
                if let Some(item) = open.take().filter(|i| !i.url.is_empty()) {
                    items.push(item);
                }
            }
            ("", _) | (_, None) => {}
            (l, Some(item)) if item.url.is_empty() => item.url = l.chars().take(batch::MAX_URL_BYTES + 1).collect(),
            (l, Some(item)) => {
                let Some((key, value)) = l.split_once(':') else { continue };
                let value = value.trim();
                if value.is_empty() || value.len() > MAX_VALUE {
                    continue;
                }
                let value = Some(value.to_string());
                match key.trim().to_ascii_lowercase().as_str() {
                    "referer" | "referrer" => item.referer = value,
                    "filename" => item.file_name = value,
                    "user-agent" => item.user_agent = value,
                    "cookie" => item.cookie = value,
                    "username" => item.username = value,
                    "password" => item.password = value,
                    _ => {}
                }
            }
        }
    }
    if blocks == 0 {
        return Err("this is not an IDM download list (.ef2)".into());
    }
    Ok(items)
}

/// What importing an `.ef2` would add, before anything is added.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ef2Plan {
    /// The downloads that would be added, in file order; at most
    /// [`PREVIEW`] of them (`total_new` says how many in all).
    pub new: Vec<Ef2Preview>,
    pub total_new: usize,
    /// Already a download here, or earlier in the file.
    pub already_here: usize,
    /// Not an address VoltGet downloads (a scheme, no host, too long).
    pub invalid: usize,
    /// Beyond [`MAX_ITEMS`].
    pub over_limit: usize,
    /// How many of the new ones carry a saved login or cookies, imported
    /// only when asked.
    pub with_credentials: usize,
}

/// One download of a plan, as the user is shown it: no login, no cookie,
/// no signed query value.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ef2Preview {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub referer: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
}

pub const PREVIEW: usize = 500;

/// A referer worth sending: an `http(s)` address with a host. Its login, if
/// one was written into it, is dropped.
pub fn usable_referer(r: &str) -> Option<String> {
    let u = url::Url::parse(r.trim()).ok()?;
    (matches!(u.scheme(), "http" | "https") && u.host_str().is_some_and(|h| !h.is_empty()) && r.len() <= MAX_VALUE).then(|| batch::redacted(u.as_str()))
}

/// A User-Agent worth sending: printable, one line, bounded.
fn usable_user_agent(ua: &str) -> Option<String> {
    let ua = ua.trim();
    (!ua.is_empty() && ua.len() <= MAX_USER_AGENT && ua.chars().all(|c| !c.is_control())).then(|| ua.to_string())
}

/// The downloads an import adds, in file order, and the plan that says so.
/// `existing` holds the addresses of downloads already here.
pub fn plan(items: &[Ef2Item], existing: &[String]) -> (Vec<Ef2Item>, Ef2Plan) {
    let have: BTreeSet<String> = existing.iter().map(|u| batch::dedupe_key(u)).collect();
    let mut seen: HashMap<String, ()> = HashMap::new();
    let mut plan = Ef2Plan::default();
    let mut out = Vec::new();
    for item in items {
        let url = item.url.trim();
        let ok = url.len() <= batch::MAX_URL_BYTES && url::Url::parse(url).is_ok_and(|u| batch::SCHEMES.contains(&u.scheme()) && u.host_str().is_some_and(|h| !h.is_empty())) && url.parse::<http::Uri>().is_ok();
        if !ok {
            plan.invalid += 1;
            continue;
        }
        let key = batch::dedupe_key(url);
        if have.contains(&key) || seen.insert(key, ()).is_some() {
            plan.already_here += 1;
            continue;
        }
        if out.len() >= MAX_ITEMS {
            plan.over_limit += 1;
            continue;
        }
        let cleaned = Ef2Item {
            url: url.to_string(),
            referer: item.referer.as_deref().and_then(usable_referer),
            file_name: item.file_name.clone().filter(|n| !n.trim().is_empty()),
            user_agent: item.user_agent.as_deref().and_then(usable_user_agent),
            cookie: item.cookie.clone(),
            username: item.username.clone(),
            password: item.password.clone(),
        };
        if cleaned.cookie.is_some() || cleaned.username.is_some() || batch::redacted(url) != url {
            plan.with_credentials += 1;
        }
        if plan.new.len() < PREVIEW {
            plan.new.push(Ef2Preview {
                url: voltget_core::redact::signed_query(&batch::redacted(url)),
                referer: cleaned.referer.as_deref().map(voltget_core::redact::signed_query),
                file_name: cleaned.file_name.clone(),
            });
        }
        out.push(cleaned);
    }
    plan.total_new = out.len();
    (out, plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "<\r\nhttps://cdn.example/files/setup.exe\r\nreferer: https://www.example/downloads\r\nUser-Agent: Mozilla/5.0 (Windows NT 10.0; Win64; x64)\r\nfilename: setup.exe\r\n>\r\n<\r\nhttps://cdn.example/files/video.mp4?token=SIGNEDSECRET&id=2\r\ncookie: sid=COOKIESECRET\r\nusername: ana\r\npassword: PWSECRET\r\n>\r\n<\r\nftp://mirror.example/pub/os.iso\r\n>\r\n<\r\njavascript:alert(1)\r\n>\r\n<\r\nhttps://cdn.example/files/setup.exe\r\n>\r\n<\r\nhttps://cdn.example/new.bin\r\nreferer: file:///C:/secret.txt\r\n>\r\n";

    #[test]
    fn an_idm_list_imports_every_address_with_its_referer() {
        let items = parse(SAMPLE.as_bytes()).unwrap();
        assert_eq!(items.len(), 6, "{items:?}");
        assert_eq!(items[0].referer.as_deref(), Some("https://www.example/downloads"));
        assert_eq!(items[0].file_name.as_deref(), Some("setup.exe"));
        assert_eq!(items[1].username.as_deref(), Some("ana"));
        let (adds, plan) = plan(&items, &["https://cdn.example/already.zip".into()]);
        assert_eq!(plan.total_new, 4, "{plan:?}");
        assert_eq!((plan.already_here, plan.invalid, plan.with_credentials), (1, 1, 1));
        assert_eq!(adds[0].referer.as_deref(), Some("https://www.example/downloads"));
        assert_eq!(adds[0].user_agent.as_deref(), Some("Mozilla/5.0 (Windows NT 10.0; Win64; x64)"));
        assert_eq!(adds[2].url, "ftp://mirror.example/pub/os.iso");
        assert_eq!(adds[3].referer, None, "a file: referer is not sent");
        // What the user is shown holds no secret.
        let shown = serde_json::to_string(&plan).unwrap();
        for secret in ["SIGNEDSECRET", "COOKIESECRET", "PWSECRET"] {
            assert!(!shown.contains(secret), "{shown}");
            assert!(!format!("{adds:?}").contains(secret), "Debug shows {secret}");
        }
    }

    #[test]
    fn utf16_and_ansi_lists_are_read() {
        let mut utf16 = vec![0xFF, 0xFE];
        for u in "<\r\nhttps://h.example/Résumé.pdf\r\nfilename: Résumé – 日本.pdf\r\n>\r\n".encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        let items = parse(&utf16).unwrap();
        assert_eq!(items[0].file_name.as_deref(), Some("Résumé – 日本.pdf"));
        // ANSI: 0xE9 is é, 0x96 is an en dash in Windows-1252.
        let ansi = b"<\r\nhttps://h.example/a\r\nfilename: r\xE9sum\xE9 \x96 1.pdf\r\n>\r\n";
        assert_eq!(parse(ansi).unwrap()[0].file_name.as_deref(), Some("résumé – 1.pdf"));
    }

    #[test]
    fn what_is_not_an_idm_list_is_refused_and_a_huge_one_is_bounded() {
        assert!(parse(b"just some text\nhttps://h.example/a\n").is_err());
        assert!(parse(&vec![b'a'; MAX_BYTES + 1]).is_err());
        // An unclosed last block is not half-imported.
        assert!(parse(b"<\nhttps://h.example/a\n>\n<\nhttps://h.example/b\n").unwrap().len() == 1);
        let many: String = (0..MAX_ITEMS + 3).map(|i| format!("<\nhttps://h.example/{i}\n>\n")).collect();
        let (adds, plan) = plan(&parse(many.as_bytes()).unwrap(), &[]);
        assert_eq!((adds.len(), plan.over_limit, plan.new.len()), (MAX_ITEMS, 3, PREVIEW));
    }
}
