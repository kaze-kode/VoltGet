// SPDX-License-Identifier: AGPL-3.0-only
//! Final Proof Pack, phase C: the update manifest is unsigned hostile input,
//! fuzzed with `test-support/fuzz/mutate.rs`.
//!
//! Whatever `latest.json` says, a release that parses names its package only
//! under the source's policy (HTTPS, the allowed host, port 443, the path
//! prefix, no credentials), and its notes, signature and size stay bounded.

#[path = "../../../test-support/fuzz/mutate.rs"]
mod mutate;

use voltget_update::manifest::{self, Rules, Target, MAX_NOTES_CHARS, MAX_PACKAGE_BYTES, MAX_SIGNATURE_LEN};
use voltget_update::version::AppVersion;
use voltget_update::AssetPolicy;

const PREFIX: &str = "/voltget/voltget/releases/download/";

#[test]
fn a_parsed_release_always_obeys_the_source_policy() {
    let seeds: &[&[u8]] = &[
        br#"{"schema":1,"product":"VoltGet","channel":"stable","platform":"windows","arch":"x86_64","serial":3,"version":"1.2.3","build":"ab","released":"2026-10-01T12:00:00Z","notes":"What changed.","packages":[{"format":"nsis","url":"https://github.com/voltget/voltget/releases/download/v1.2.3/VoltGet_1.2.3_x64-setup.exe","mirror_url":"https://get.example.com/downloads/a.exe","size":12345678,"sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef","signature":"dW50cnVzdGVkIGNvbW1lbnQ="}]}"#,
    ];
    let dict: &[&[u8]] = &[
        b"http://", b"https://", b"github.com", b"github.com.evil.example", b"@", b":444", b":443", b"%2e%2e/", b"../", b"\\",
        b"\"size\":", b"18446744073709551615", b"\"version\":\"", b"-rc.1", b"+build", b"\"notes\":\"", b"\\u202e", b"windows", b"nsis", b"\"mirror_url\":",
    ];
    let policy = AssetPolicy::https(["github.com"], PREFIX);
    let mirror = AssetPolicy::https(["get.example.com"], "/downloads/");
    mutate::fuzz("update-manifest", seeds, dict, (manifest::MAX_MANIFEST_BYTES as usize) * 2, move |b| match manifest::parse(b, &Rules { target: Target::WINDOWS_X64, channel: "stable", primary: &policy, mirror: Some(&mirror) }) {
        Ok(release) => {
            let u = url::Url::parse(&release.asset.url).unwrap_or_else(|e| panic!("kept an address that does not parse: {e}"));
            assert_eq!(u.scheme(), "https", "{u}");
            assert_eq!(u.host_str(), Some("github.com"), "{u}");
            assert!(u.port().is_none(), "{u}");
            assert!(u.username().is_empty() && u.password().is_none(), "{u} carries credentials");
            assert!(u.path().starts_with(PREFIX), "{u} outside the release path");
            assert!(release.asset.signature.len() <= MAX_SIGNATURE_LEN, "signature {} bytes", release.asset.signature.len());
            assert!(release.notes.chars().count() <= MAX_NOTES_CHARS + 1, "notes {} chars", release.notes.chars().count());
            assert!((1..=MAX_PACKAGE_BYTES).contains(&release.asset.size), "size {}", release.asset.size);
            assert!(release.asset.mirror_url.is_none_or(|u| u.starts_with("https://get.example.com/downloads/")));
            assert!(release.asset.sha256.len() == 64);
            true
        }
        Err(_) => false,
    });
}

#[test]
fn versions_parse_or_refuse() {
    let seeds: &[&[u8]] = &[b"1.2.3", b"0.0.0", b"10.20.30", b"1.2.3-rc.1", b"v1.2.3", b"1.2", b"01.2.3"];
    mutate::fuzz("update-version", seeds, &[b".", b"-", b"+", b"18446744073709551616"], 256, |b| {
        let s = String::from_utf8_lossy(b);
        match AppVersion::parse(&s) {
            Ok(v) => {
                // What parses prints back to something that parses to the same version.
                let again = AppVersion::parse(&v.to_string()).expect("a parsed version prints as a version");
                assert_eq!(again, v);
                true
            }
            Err(_) => false,
        }
    });
}
