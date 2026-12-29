// SPDX-License-Identifier: AGPL-3.0-only
//! Final Proof Pack, phase C: the app's own readers of untrusted text, fuzzed
//! with `test-support/fuzz/mutate.rs`: RSS/Atom feeds, pasted batch lists and
//! the media-components manifest.
//!
//! * a feed is read or refused (no DOCTYPE, no entity expansion), never a panic;
//! * a batch never yields a candidate outside the download schemes, more than
//!   its item limit, a URL over its size limit, a fragment or a password;
//! * a components manifest is checked or refused.

#[path = "../../../test-support/fuzz/mutate.rs"]
mod mutate;

use std::collections::HashMap;

use voltget_app_api::{batch, media_components, rss};

#[test]
fn feeds_are_read_or_refused() {
    let seeds: &[&[u8]] = &[
        br#"<?xml version="1.0"?><rss version="2.0"><channel><title>t</title><item><title>Ubuntu 26.04</title><guid>g1</guid><link>magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&amp;dn=x</link><enclosure url="https://t.example/a.torrent" type="application/x-bittorrent"/></item></channel></rss>"#,
        br#"<?xml version="1.0" encoding="utf-8"?><feed xmlns="http://www.w3.org/2005/Atom"><title>a</title><entry><title>e</title><id>urn:1</id><link rel="enclosure" href="https://t.example/b.torrent"/><link href="https://t.example/page"/></entry></feed>"#,
    ];
    let dict: &[&[u8]] = &[b"<item>", b"</item>", b"<entry>", b"<![CDATA[", b"]]>", b"<!DOCTYPE r [<!ENTITY e \"x\">]>", b"&e;", b"&amp;", b"&#x0;", b"magnet:?xt=urn:btih:", b"<enclosure url=\"", b"passkey="];
    mutate::fuzz("rss", seeds, dict, 1 << 18, |b| rss::parse_feed(&String::from_utf8_lossy(b)).is_ok());
}

#[test]
fn a_batch_never_yields_a_candidate_it_should_have_refused() {
    let seeds: &[&[u8]] = &[
        b"https://a.example/f.zip\nhttp://b.example/g.iso#frag\nftp://u:p@c.example/x\n\njavascript:alert(1)\nfile:///C:/Windows/win.ini\n",
        b"mms://media.example/live\nhttps://a.example/f.zip\nhttps://A.EXAMPLE/f.zip\n  data:text/plain,hi  \n",
    ];
    let dict: &[&[u8]] = &[b"\n", b"\r\n", b"https://", b"ftpes://", b"mmsh://", b"javascript:", b"file:", b"data:", b"#", b"@", b"user:pass@", b"%00", b"\t", b"\xef\xbb\xbf"];
    mutate::fuzz("batch", seeds, dict, 1 << 17, |b| {
        let text = String::from_utf8_lossy(b);
        let (candidates, items) = batch::parse(&text, &HashMap::new());
        assert!(candidates.len() <= batch::MAX_ITEMS, "{} candidates", candidates.len());
        for c in &candidates {
            let u = url::Url::parse(&c.url).unwrap_or_else(|e| panic!("candidate {:?} does not parse: {e}", c.url));
            assert!(batch::SCHEMES.contains(&u.scheme()), "candidate scheme {}", u.scheme());
            // The limit is on the line as typed; parsing percent-encodes what
            // it must (a non-ASCII byte becomes `%XX`), at most three times as long.
            assert!(c.url.len() <= 3 * batch::MAX_URL_BYTES, "candidate of {} bytes", c.url.len());
            assert!(u.fragment().is_none(), "candidate keeps a fragment: {}", c.url);
            // A candidate may carry a login: the Core lifts it into the sealed store.
        }
        // What is reported back, for any line, accepted or not: no fragment, no password.
        for item in &items {
            assert!(!item.url.contains('#'), "line {} reported with a fragment", item.line);
            if let Ok(u) = url::Url::parse(&item.url) {
                assert!(u.password().is_none(), "line {} reported back with its password: {:?}", item.line, item.outcome);
            }
        }
        !candidates.is_empty()
    });
}

#[test]
fn a_components_manifest_is_checked_or_refused() {
    let seed = |os: &str, arch: &str| format!(r#"{{"schema":1,"component":"yt-dlp","platform":"{os}","arch":"{arch}","version":"2026.09.01","min_app":"1.0.0","archive":{{"url":"https://github.com/voltget/voltget/releases/download/media-tools/y.zip","mirror_url":"https://get.example.com/media-tools/y.zip","size":18000000,"sha256":"e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855","upstream":"https://github.com/yt-dlp/yt-dlp"}},"files":[{{"name":"{}","size":1,"sha256":"00000000000000000000000000000000000000000000000000000000000000ff"}},{{"name":"_internal/a/b.pyd","size":2,"sha256":"11111111111111111111111111111111111111111111111111111111111111aa"}}]}}"#, voltget_helpers::HelperKind::YtDlp.file().1);
    let here = seed(std::env::consts::OS, std::env::consts::ARCH);
    let seeds: &[&[u8]] = &[here.as_bytes()];
    let dict: &[&[u8]] = &[b"\"sha256\":\"", b"\"url\":\"http://", b"https://u:p@", b"\"size\":", b"\"files\":[", b"null", b"..", b".", b"\"../", b"18446744073709551615", b"\"ffmpeg\""];
    mutate::fuzz("media-components", seeds, dict, 1 << 16, |b| match media_components::parse(b) {
        Ok(m) => {
            // The version and each file name become folder and file names under the components folder.
            for v in [&m.version, &m.min_app] {
                assert!(v != "." && v != ".." && !v.ends_with('.'), "version {v:?} is a path step or loses its trailing dot");
            }
            for f in &m.files {
                let steps = f.name.split('/').all(|p| !p.is_empty() && !p.starts_with('.') && !p.ends_with('.'));
                assert!(steps && !f.name.contains(['\\', ':']), "file name {:?}", f.name);
            }
            for u in [Some(&m.archive.url), m.archive.mirror_url.as_ref()].into_iter().flatten() {
                let u = url::Url::parse(u).unwrap();
                assert!(u.scheme() == "https" && u.username().is_empty() && u.password().is_none(), "{u}");
            }
            true
        }
        Err(_) => false,
    });
}
