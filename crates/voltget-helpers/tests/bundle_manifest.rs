// SPDX-License-Identifier: AGPL-3.0-only
//! What the installer ships (`scripts/media-bundle.json`) is exactly what the
//! app accepts (`resolve::APPROVED`): every shipped file pinned on both sides
//! with the same hash, in the folder layout `resolve::Bundled` looks in. A
//! bundle the app would refuse, or an approval for a file not shipped, fails
//! here rather than on a user's machine. The helpers approved for development
//! and tests only (`scripts/media-dev-helpers.json`, which
//! `scripts/fetch-helpers.mjs` fetches for CI) are held to the same pins.
//! Each system's files are checked against that system's own list
//! (`HelperTarget`), whichever system the test runs on.

use std::collections::BTreeSet;

use voltget_helpers::resolve::{ApprovedBuild, LINUX_APPROVED, WINDOWS_APPROVED};
use voltget_helpers::{HelperKind, HelperTarget};

#[test]
fn the_shipped_bundle_is_exactly_what_the_app_accepts() {
    pinned_as_approved(concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/media-bundle.json"), HelperTarget::Windows);
}

/// TEST-H1: what CI fetches for the real-helper tests is approved too, so a
/// pin there cannot drift from the app's.
#[test]
fn the_development_helpers_ci_fetches_are_exactly_what_the_app_accepts() {
    pinned_as_approved(concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/media-dev-helpers.json"), HelperTarget::Windows);
}

/// The Linux packages' helpers are what the Linux build accepts, and the
/// Linux list approves nothing else: every Linux pin is shipped.
#[test]
fn the_linux_bundle_is_exactly_the_linux_approved_list() {
    let shipped = pinned_as_approved(concat!(env!("CARGO_MANIFEST_DIR"), "/../../scripts/media-bundle.linux.json"), HelperTarget::Linux);
    let approved: BTreeSet<String> = LINUX_APPROVED.iter().map(|b| b.sha256.to_string()).collect();
    assert_eq!(shipped, approved, "every Linux pin is shipped, and only those");
    assert!(LINUX_APPROVED.iter().all(|b| b.companions.is_empty()), "the Linux builds load no files of their own beside them");
}

/// Checks `path` against `target`'s approved list and returns the SHA-256 of
/// every executable it ships.
fn pinned_as_approved(path: &str, target: HelperTarget) -> BTreeSet<String> {
    let approved: &[ApprovedBuild] = match target {
        HelperTarget::Windows => WINDOWS_APPROVED,
        HelperTarget::Linux => LINUX_APPROVED,
    };
    let mut executables = BTreeSet::new();
    let bundle: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(path).expect(path)).unwrap();
    if target == HelperTarget::Linux {
        assert_eq!(bundle["platform"].as_str(), Some("linux"), "{path} is the Linux bundle");
    }
    let tools = bundle["tools"].as_array().unwrap();
    assert!(!tools.is_empty());
    for tool in tools {
        let id = tool["id"].as_str().unwrap();
        let files: Vec<(String, String)> = tool["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| (f["name"].as_str().unwrap().to_string(), f["sha256"].as_str().unwrap().to_string()))
            .collect();
        let kinds: Vec<HelperKind> = match id {
            "ffmpeg" => vec![HelperKind::Ffmpeg, HelperKind::Ffprobe],
            "yt-dlp" => vec![HelperKind::YtDlp],
            "quickjs" => vec![HelperKind::QuickJs],
            "deno" => vec![HelperKind::Deno],
            other => panic!("unknown tool {other}"),
        };
        let mut covered = BTreeSet::new();
        for kind in kinds {
            let (dir, exe) = kind.file_for(target);
            assert_eq!(dir, id, "the Bundled layout puts {kind:?} in {dir}/");
            let (_, hash) = files.iter().find(|(n, _)| n == exe).unwrap_or_else(|| panic!("{id} ships no {exe}"));
            executables.insert(hash.clone());
            let build = approved
                .iter()
                .find(|b| b.kind == kind && b.sha256 == hash)
                .unwrap_or_else(|| panic!("{exe} {hash} is not an approved build"));
            assert_eq!(build.version, tool["version"].as_str().unwrap(), "{exe}: the bundle and the pin name the same version");
            assert_eq!(format!("{dir}/{}", build.dev_folder), tool["dev_folder"].as_str().unwrap());
            covered.insert(exe.to_string());
            // Its companions: shipped, with the same hashes, and nothing else shipped beside it unpinned.
            for c in build.companions {
                let shipped = files.iter().find(|(n, _)| n == c.name).unwrap_or_else(|| panic!("{} is pinned but not shipped", c.name));
                assert_eq!(shipped.1, c.sha256, "{}", c.name);
                covered.insert(c.name.to_string());
            }
        }
        let shipped: BTreeSet<String> = files.iter().map(|(n, _)| n.clone()).collect();
        assert_eq!(shipped, covered, "{id}: every shipped file is pinned, and every pin is shipped");
    }
    executables
}
