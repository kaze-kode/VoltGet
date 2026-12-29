// SPDX-License-Identifier: AGPL-3.0-only
//! A diagnostics bundle the user can save and send with a problem report
//! (ENG-093): what VoltGet is, how it is set up, what its downloads are
//! doing, and the end of its log, with nothing in it that would let the
//! reader use anything of the user's.
//!
//! The bundle is one JSON document, built here and written where the user
//! chooses; VoltGet sends it nowhere. Every part goes through [`scrub`],
//! which does not trust any schema to have marked its secrets:
//!
//! * a field whose name says it holds a secret (a password, token, cookie,
//!   key, signature, sealed blob, session) keeps only whether it was set;
//! * a field naming a person (an account, a user name, an email) is masked;
//! * every URL anywhere in a string is cut to its scheme and host
//!   (`voltget_cloud::redact`), so no path token, signed query, login or
//!   session URL survives, and `Bearer`-style tokens in text are masked;
//! * the Windows user folder in a path becomes `%USERPROFILE%`; on Linux the
//!   home folder becomes `$HOME`.
//!
//! The job store, the cloud secrets file, the local API token and the
//! sealed upload sessions are never read for it.

use std::path::Path;

use serde_json::{json, Map, Value};

/// Field names, lower-cased, that hold a secret wherever they appear.
const SECRET_PARTS: &[&str] = &[
    "password", "passwd", "secret", "token", "cookie", "authorization", "credential", "sealed", "session", "signature", "passkey", "api_key", "apikey", "private_key", "bearer",
];
/// Field names, lower-cased, that name a person or an account.
const PERSON_NAMES: &[&str] = &["account", "user", "username", "user_name", "login", "email", "owner"];
/// The log lines kept, newest last.
pub const LOG_LINES: usize = 2000;
/// The downloads described, newest first.
pub const DOWNLOADS: usize = 500;

fn secret_name(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    // `token_*` counters and `*_tokens` budgets are numbers, and numbers are
    // kept (below); the name alone decides only for text.
    SECRET_PARTS.iter().any(|p| k.contains(p))
}

fn person_name(key: &str) -> bool {
    let k = key.to_ascii_lowercase();
    PERSON_NAMES.iter().any(|p| k == *p || k.ends_with(&format!("_{p}")))
}

/// The user's profile folder (`C:\Users\name`), to be replaced in paths.
/// Android has none: `HOME` there names nobody.
#[cfg(not(target_os = "linux"))]
fn homes() -> Vec<String> {
    std::env::var("USERPROFILE").ok().filter(|p| p.len() > 3).into_iter().collect()
}

/// Linux: the user's home folder (`/home/name`), to be replaced in paths.
/// `HOME`, or what the user database says when that is not set.
#[cfg(target_os = "linux")]
fn homes() -> Vec<String> {
    // Marked deprecated until Rust 1.87 for what it did on Windows only.
    #[allow(deprecated)]
    let home = std::env::home_dir();
    home.map(|h| homes_of(&h)).unwrap_or_default()
}

/// `home` as paths may name it: as it is given, and where it really is when
/// a link is on the way (`/home` is one to `/var/home` on some systems). The
/// longer first, since it may hold the other. None for `/` or no full path:
/// that names nobody, and replacing it would take every path apart.
#[cfg(target_os = "linux")]
fn homes_of(home: &Path) -> Vec<String> {
    if !home.is_absolute() {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    for path in std::iter::once(home.to_path_buf()).chain(std::fs::canonicalize(home).ok()) {
        let path = path.to_string_lossy().trim_end_matches('/').to_string();
        if !path.is_empty() && !out.contains(&path) {
            out.push(path);
        }
    }
    out.sort_by_key(|p| std::cmp::Reverse(p.len()));
    out
}

/// `text` with the folder `home` (`/home/ann`) written as `$HOME`, where it
/// is a whole path or the start of one: `/home/anna` is somebody else's.
fn without_linux_home(text: &str, home: &str) -> String {
    let part_of_name = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-');
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find(home) {
        let after = &rest[i + home.len()..];
        let mut next = after.chars();
        let longer_name = match next.next() {
            // `/home/ann.old`, not the full stop after `/home/ann`.
            Some('.') => next.next().is_some_and(part_of_name),
            Some(c) => part_of_name(c),
            None => false,
        };
        out.push_str(&rest[..i]);
        out.push_str(if longer_name { home } else { "$HOME" });
        rest = after;
    }
    out.push_str(rest);
    out
}

/// `text` with URLs cut to their host, token markers masked and the user's
/// own folder (each of `homes`) replaced.
pub fn scrub_text(text: &str, homes: &[String]) -> String {
    let mut s = voltget_cloud::redact(text);
    for home in homes {
        if home.starts_with('/') {
            s = without_linux_home(&s, home);
            continue;
        }
        for form in [home.to_string(), home.replace('\\', "/")] {
            let lower = s.to_ascii_lowercase();
            let want = form.to_ascii_lowercase();
            let mut out = String::with_capacity(s.len());
            let mut from = 0;
            while let Some(i) = lower[from..].find(&want) {
                out.push_str(&s[from..from + i]);
                out.push_str("%USERPROFILE%");
                from += i + want.len();
            }
            out.push_str(&s[from..]);
            s = out;
        }
    }
    s
}

/// Make `v` safe to hand to anyone (module doc).
pub fn scrub(v: &mut Value, homes: &[String]) {
    match v {
        Value::Object(map) => {
            for (k, val) in map.iter_mut() {
                let text_or_structure = !matches!(val, Value::Null | Value::Bool(_) | Value::Number(_));
                if secret_name(k) && text_or_structure {
                    *val = json!("<redacted>");
                } else if person_name(k) && text_or_structure {
                    *val = json!("<person>");
                } else {
                    scrub(val, homes);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|i| scrub(i, homes)),
        Value::String(s) => *s = scrub_text(s, homes),
        _ => {}
    }
}

/// The last `n` lines of VoltGet's log files in `dir`, oldest first, each
/// scrubbed: a JSON line field by field, anything else as text.
pub fn log_tail(dir: &Path, n: usize, homes: &[String]) -> Vec<Value> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().is_some_and(|f| f.to_string_lossy().starts_with("voltget-") && f.to_string_lossy().ends_with(".log")))
        .collect();
    // `voltget-YYYYMMDD.log`: by name is by date.
    files.sort();
    let mut lines: Vec<String> = Vec::new();
    for f in files.iter().rev() {
        let Ok(text) = std::fs::read_to_string(f) else { continue };
        let mut these: Vec<String> = text.lines().rev().take(n - lines.len()).map(str::to_string).collect();
        these.reverse();
        these.extend(lines);
        lines = these;
        if lines.len() >= n {
            break;
        }
    }
    lines
        .into_iter()
        .map(|l| match serde_json::from_str::<Value>(&l) {
            Ok(mut v) if v.is_object() => {
                scrub(&mut v, homes);
                v
            }
            _ => Value::String(scrub_text(&l, homes)),
        })
        .collect()
}

impl crate::CoreState {
    /// The diagnostics bundle (module doc). `log_dir` is where the shell
    /// writes VoltGet's log, if it does.
    pub async fn diagnostics_bundle(&self, log_dir: Option<&Path>) -> Value {
        let homes = homes();
        let (settings, mut downloads, counts) = {
            let inner = self.inner.lock().await;
            let settings = serde_json::to_value(&inner.settings).unwrap_or(Value::Null);
            let mut counts: Map<String, Value> = Map::new();
            for j in inner.jobs.values() {
                let k = serde_json::to_value(j.state).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
                let n = counts.get(&k).and_then(Value::as_u64).unwrap_or(0) + 1;
                counts.insert(k, json!(n));
            }
            (settings, Vec::new(), counts)
        };
        let mut all = self.list_downloads().await;
        all.sort_by_key(|d| std::cmp::Reverse(d.id.0));
        for d in all.into_iter().take(DOWNLOADS) {
            downloads.push(serde_json::to_value(d).unwrap_or(Value::Null));
        }
        let mut bundle = json!({
            "kind": "voltget-diagnostics",
            "format": 1,
            "voltget": env!("CARGO_PKG_VERSION"),
            "os": { "family": std::env::consts::OS, "arch": std::env::consts::ARCH },
            "created_unix": crate::unix_now(),
            "settings": settings,
            "download_counts": counts,
            "downloads": downloads,
            "scanner": serde_json::to_value(self.scan_settings().await).unwrap_or(Value::Null),
            "cloud_providers": serde_json::to_value(self.cloud_providers()).unwrap_or(Value::Null),
            "log": log_dir.map(|d| log_tail(d, LOG_LINES, &homes)).unwrap_or_default(),
        });
        scrub(&mut bundle, &homes);
        bundle
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_people_urls_and_the_profile_folder_do_not_survive() {
        let mut v = json!({
            "proxy": { "host": "proxy.corp.example", "password": "hunter2", "port": 8080 },
            "cloud": { "destinations": [{ "label": "Work", "account": "ana@example.org", "target": { "bucket": "b" } }] },
            "request": {
                "url": "https://cdn.example/f.zip?X-Amz-Signature=SIGSECRET&token=TOKSECRET",
                "referer": "https://user:pw@site.example/page?session=SESSSECRET",
                "headers": [["Authorization", "Bearer ya29.HDRSECRET"]],
                "cookie_header": "sid=COOKIESECRET",
            },
            "message": "GET https://api.example/v1?access_token=MSGSECRET failed; Authorization: Bearer ya29.MSGSECRET2",
            "path": "C:\\Users\\ana\\Downloads\\f.zip",
            "token_count": 5,
            "sealed_session": null,
        });
        scrub(&mut v, &["C:\\Users\\ana".to_string()]);
        let s = v.to_string();
        for leaked in ["hunter2", "ana@example.org", "SIGSECRET", "TOKSECRET", "SESSSECRET", "HDRSECRET", "COOKIESECRET", "MSGSECRET", "user:pw", "\\Users\\ana", "/f.zip?"] {
            assert!(!s.contains(leaked), "{leaked} survived: {s}");
        }
        // What helps a support reader stays.
        assert_eq!(v["proxy"]["host"], "proxy.corp.example");
        assert_eq!(v["proxy"]["port"], 8080);
        assert_eq!(v["proxy"]["password"], "<redacted>", "it was set; not what it was");
        assert!(v["request"]["url"].as_str().unwrap().starts_with("https://cdn.example"));
        assert_eq!(v["path"], "%USERPROFILE%\\Downloads\\f.zip");
        assert_eq!(v["token_count"], 5, "a number is kept");
        assert!(v["sealed_session"].is_null(), "unset stays unset");
        assert_eq!(v["cloud"]["destinations"][0]["account"], "<person>");
    }

    /// A-10: a Linux home folder goes wherever it stands in a text, and only
    /// where the whole of its name does.
    #[test]
    fn a_linux_home_folder_is_replaced_by_whole_names_only() {
        let homes = ["/home/ann".to_string()];
        let t = |s: &str| scrub_text(s, &homes);
        assert_eq!(t("/home/ann/Downloads/f.zip"), "$HOME/Downloads/f.zip");
        assert_eq!(t("/home/ann"), "$HOME");
        assert_eq!(t("moved /home/ann/a to /home/ann/b."), "moved $HOME/a to $HOME/b.");
        assert_eq!(t("cannot open \"/home/ann\": denied. It is in /home/ann."), "cannot open \"$HOME\": denied. It is in $HOME.");
        // A copy of it on another disk names the user just the same.
        assert_eq!(t("/media/disk/home/ann/f.zip"), "/media/disk$HOME/f.zip");
        for another in ["/home/anna/f.zip", "/home/ann-b/f.zip", "/home/ann_b", "/home/ann.old/f.zip", "/home/ann\u{e9}/f.zip", "/Home/Ann/f.zip", "/srv/ann/f.zip"] {
            assert_eq!(t(another), another);
        }
        let mut v = json!({ "destination": "/home/ann/f.zip", "roots": ["/home/ann", "/srv"] });
        scrub(&mut v, &homes);
        assert_eq!(v, json!({ "destination": "$HOME/f.zip", "roots": ["$HOME", "/srv"] }));
    }

    /// A-10: a home folder reached through a link is known by both its
    /// paths, a closing slash is not part of its name, and a `HOME` that
    /// names nobody replaces nothing.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_home_is_known_by_every_path_to_it_and_the_root_folder_is_none() {
        for nobody in ["", "/", "//", ".", "ann"] {
            assert!(homes_of(Path::new(nobody)).is_empty(), "{nobody:?}: {:?}", homes_of(Path::new(nobody)));
        }
        assert_eq!(homes_of(Path::new("/voltget-no-such-home/ann/")), ["/voltget-no-such-home/ann"]);

        let dir = std::env::temp_dir().join(format!("voltget-diag-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("var/home/ann")).unwrap();
        std::os::unix::fs::symlink(dir.join("var/home"), dir.join("home")).unwrap();
        let (given, real) = (dir.join("home/ann"), std::fs::canonicalize(dir.join("var/home/ann")).unwrap());
        let homes = homes_of(&given);
        assert_eq!(homes.len(), 2, "{homes:?}");
        for path in [given, real] {
            assert_eq!(scrub_text(&format!("saved {}/f.zip", path.display()), &homes), "saved $HOME/f.zip");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_log_tail_keeps_the_newest_lines_and_scrubs_each() {
        let dir = std::env::temp_dir().join(format!("voltget-diag-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let old: String = (0..10).map(|i| format!("{{\"n\":{i},\"url\":\"https://x.example/a?sig=OLDSECRET{i}\"}}\n")).collect();
        let new: String = (10..13).map(|i| format!("{{\"n\":{i},\"password\":\"PW{i}\"}}\n")).collect::<String>() + "plain line https://h.example/p?token=PLAINSECRET\n";
        std::fs::write(dir.join("voltget-20261015.log"), old).unwrap();
        std::fs::write(dir.join("voltget-20261016.log"), new).unwrap();
        std::fs::write(dir.join("other.txt"), "not a log").unwrap();
        let tail = log_tail(&dir, 6, &[]);
        assert_eq!(tail.len(), 6);
        assert_eq!(tail[0]["n"], 8, "oldest first, across files");
        assert_eq!(tail[2]["n"], 10);
        assert_eq!(tail[2]["password"], "<redacted>");
        let s = serde_json::to_string(&tail).unwrap();
        assert!(!s.contains("SECRET") && !s.contains("PW1") && !s.contains("not a log"), "{s}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
