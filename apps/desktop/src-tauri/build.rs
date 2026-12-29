// SPDX-License-Identifier: AGPL-3.0-only
fn main() {
    // Test binaries get no application manifest, so Windows resolves
    // comctl32.dll to the v5 side-by-side assembly. tao imports
    // SetWindowSubclass, DefSubclassProc, RemoveWindowSubclass and
    // TaskDialogIndirect, which only exist in v6 — without this the test
    // executable fails to load with STATUS_ENTRYPOINT_NOT_FOUND before a
    // single test runs, and the failure looks nothing like its cause.
    //
    // The app binary is unaffected: tauri_build embeds a manifest that already
    // declares this dependency.
    #[cfg(windows)]
    println!(
        "cargo:rustc-link-arg-tests=/MANIFESTDEPENDENCY:type='win32' \
         name='Microsoft.Windows.Common-Controls' version='6.0.0.0' \
         processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"
    );

    // The updater's release source and public key are build inputs
    // (src/updater.rs): a change to either must rebuild the app.
    println!("cargo:rerun-if-changed=updater.json");
    for var in ["VOLTGET_UPDATER_GITHUB", "VOLTGET_UPDATER_MANIFEST", "VOLTGET_UPDATER_PUBKEY"] {
        println!("cargo:rerun-if-env-changed={var}");
    }

    oauth_registrations();

    tauri_build::build()
}

/// The Cloud Export OAuth app registrations (`cloud_apps` in src/lib.rs,
/// GUI-096). A desktop app's client id is not a secret (RFC 8252), but it is
/// the owner's registration, so it stays out of the repository: it comes from
/// the environment, or from a `KEY=value` file named by `VOLTGET_OAUTH_FILE`
/// (outside the repository; the environment wins). A build with
/// `VOLTGET_REQUIRE_OAUTH=1` (the release pipeline) fails rather than ship
/// a provider that cannot sign in. Without either, the providers say "not
/// available in this build", as before.
fn oauth_registrations() {
    const KEYS: [&str; 9] = [
        "VOLTGET_GOOGLE_CLIENT_ID",
        "VOLTGET_GOOGLE_CLIENT_SECRET",
        "VOLTGET_MICROSOFT_CLIENT_ID",
        "VOLTGET_DROPBOX_APP_KEY",
        "VOLTGET_BOX_CLIENT_ID",
        "VOLTGET_PCLOUD_CLIENT_ID",
        "VOLTGET_MEDIAFIRE_APP_ID",
        // Box's and pCloud's token services: `https://` addresses of a
        // service that holds those apps' client secrets (never built in).
        "VOLTGET_BOX_TOKEN_SERVICE",
        "VOLTGET_PCLOUD_TOKEN_SERVICE",
    ];
    const REQUIRED: [&str; 3] = ["VOLTGET_GOOGLE_CLIENT_ID", "VOLTGET_MICROSOFT_CLIENT_ID", "VOLTGET_DROPBOX_APP_KEY"];
    // `option_env!` is read at compile time: a changed value must rebuild.
    for key in KEYS.iter().chain(["VOLTGET_OAUTH_FILE", "VOLTGET_REQUIRE_OAUTH"].iter()) {
        println!("cargo:rerun-if-env-changed={key}");
    }
    let id_usable = |v: &str| !v.is_empty() && v.len() <= 256 && v.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.~".contains(&b));
    let url_usable = |v: &str| v.starts_with("https://") && v.len() <= 512 && v.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.~:/".contains(&b));
    let usable = |key: &str, v: &str| if key.ends_with("_TOKEN_SERVICE") { url_usable(v) } else { id_usable(v) };
    let mut set: Vec<&str> = KEYS.iter().copied().filter(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty())).collect();
    if let Ok(path) = std::env::var("VOLTGET_OAUTH_FILE") {
        println!("cargo:rerun-if-changed={path}");
        let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("VOLTGET_OAUTH_FILE names {path}, which cannot be read: {e}"));
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else { panic!("{path}:{}: not KEY=value", n + 1) };
            let (key, value) = (key.trim(), value.trim().trim_matches('"'));
            let Some(key) = KEYS.iter().copied().find(|k| *k == key) else { panic!("{path}:{}: {key} is not an OAuth registration key", n + 1) };
            assert!(usable(key, value), "{path}:{}: the value of {key} is not a client id or an https:// token service", n + 1);
            if !set.contains(&key) {
                println!("cargo:rustc-env={key}={value}");
                set.push(key);
            }
        }
    }
    if std::env::var("VOLTGET_REQUIRE_OAUTH").is_ok_and(|v| v == "1") {
        let missing: Vec<&str> = REQUIRED.iter().copied().filter(|k| !set.contains(k)).collect();
        assert!(missing.is_empty(), "VOLTGET_REQUIRE_OAUTH=1 but these OAuth registrations are not set: {missing:?}");
    }
}
