// SPDX-License-Identifier: AGPL-3.0-only
//! The default download folder on the machine running the tests, resolved the
//! way the app resolves it (`voltget_desktop::folders`). An integration test
//! because Tauri's resolver needs the test manifest `build.rs` gives these
//! binaries.

use std::path::PathBuf;

use tauri::Manager;
use voltget_desktop::folders::default_download_dir;

#[test]
fn the_default_comes_from_this_users_downloads_known_folder() {
    let app = tauri::test::mock_app();
    let known = app.path().download_dir().ok();
    let profile = app.path().home_dir().ok();
    let answer = default_download_dir(known.clone(), profile.clone());

    // Windows answers for whoever runs the tests; the app takes that answer.
    assert_eq!(answer, known.clone().filter(|p| p.is_absolute()).or(profile.filter(|p| p.is_absolute())));
    let answer = answer.expect("Windows reports a Downloads or profile folder for the test user");
    assert!(answer.is_absolute(), "{}", answer.display());

    // Not derived from where this crate was built.
    let built_in = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    assert!(!answer.starts_with(&built_in), "the default sits in the source tree: {}", answer.display());
}
