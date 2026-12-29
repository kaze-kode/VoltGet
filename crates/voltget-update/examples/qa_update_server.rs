// SPDX-License-Identifier: AGPL-3.0-only
//! A local update server for QA of the running app. TEST ONLY.
//!
//! ```text
//! cargo run -p voltget-update --features test-support --example qa_update_server -- \
//!     --host 192.168.1.20 --port 47600 --installer target/debug/examples/qa_fake_installer.exe \
//!     --next 0.2.0 --current 0.1.0 --out qa-update.json
//! ```
//!
//! `--target` names another system's package: `windows` (the default), `deb`,
//! `tar.gz`, `android-arm64` or `android-x64`; `--build-number` the build
//! number the manifests state (Android's version code); `--key` a throwaway
//! key file made by `release_sign keygen --no-password`; `--as` the name the
//! client knows this PC by (10.0.2.2 in an emulator); `--only good,badsig`
//! serves these alone.
//!
//! One origin per scenario, each on its own port from `--port` up, each
//! publishing a signed manifest at `/latest.json`:
//!
//! | scenario    | what it publishes                                          |
//! |-------------|------------------------------------------------------------|
//! | good        | `--next`, correctly signed                                 |
//! | equal       | `--current`: VoltGet is up to date                         |
//! | older       | a version below `--current`: must be refused               |
//! | corrupt     | `--next`, signed, but the served bytes were changed        |
//! | badsig      | `--next`, signed with a different key                      |
//! | slow        | `--next`, padded to 6 MB and served at 400 KB/s            |
//! | interrupted | `--next`, every response dropped after 3 MB (resumes: done on the 2nd try) |
//! | malformed   | a manifest that is not JSON                                |
//! | nosig       | `--next` whose package has no signature                    |
//! | forged      | a manifest signed with a different key                     |
//! | mirror      | `--next`, whose first address refuses the connection       |
//!
//! Without `--key` the signing key is generated when the server starts and
//! never written down; its public half goes to `--out` with the scenarios' manifest URLs,
//! for a development build's `VOLTGET_DEV_UPDATE_PUBKEY`. The server is
//! plain HTTP — a development build accepts that from its dev seam only —
//! because a running VoltGet cannot use a loopback address or a certificate
//! nobody trusts. It runs until killed.

use std::net::SocketAddr;

use voltget_testserver::{Behaviour, Route, TestOrigin};
use voltget_update::testing::{package_name, ManifestSpec, TestSigner};
use voltget_update::Target;

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let host = arg(&args, "--host").expect("--host <LAN address>");
    let port: u16 = arg(&args, "--port").and_then(|p| p.parse().ok()).expect("--port <first port>");
    let installer = std::fs::read(arg(&args, "--installer").expect("--installer <exe>")).expect("the installer stand-in");
    let next = arg(&args, "--next").unwrap_or_else(|| "0.2.0".into());
    let current = arg(&args, "--current").unwrap_or_else(|| "0.1.0".into());
    let out = arg(&args, "--out").expect("--out <json file>");
    let target = match arg(&args, "--target").as_deref() {
        None | Some("windows") => Target::WINDOWS_X64,
        Some("deb") => Target::LINUX_X64_DEB,
        Some("tar.gz") => Target::LINUX_X64_TAR,
        Some("android-arm64") => Target::ANDROID_ARM64,
        Some("android-x64") => Target::ANDROID_X64,
        Some(other) => panic!("no such target: {other}"),
    };
    let build_number: Option<u64> = arg(&args, "--build-number").map(|n| n.parse().expect("--build-number <number>"));

    let key = arg(&args, "--key").map_or_else(TestSigner::generate, |f| TestSigner::load(f.as_ref()));
    let stranger = TestSigner::generate();
    // Trailing bytes after an executable's image are ignored by Windows, so
    // the padded package still runs and is still what was signed.
    let mut padded = installer.clone();
    if padded.len() < 6 * 1024 * 1024 {
        padded.resize(6 * 1024 * 1024, 0);
    }

    struct Scenario {
        name: &'static str,
        version: String,
        signed: Vec<u8>,
        served: Vec<u8>,
        signature: Option<String>,
        shape: fn(&mut Behaviour),
        manifest_override: Option<&'static str>,
    }
    let signed = |v: &str, bytes: &[u8], by: &TestSigner| by.sign_release(bytes, v);
    let mut corrupt = installer.clone();
    let mid = corrupt.len() / 2;
    corrupt[mid] ^= 0xA5;
    let older = "0.0.9".to_string();

    let scenarios = vec![
        Scenario { name: "good", version: next.clone(), signed: installer.clone(), served: installer.clone(), signature: Some(signed(&next, &installer, &key)), shape: |_| {}, manifest_override: None },
        Scenario { name: "equal", version: current.clone(), signed: installer.clone(), served: installer.clone(), signature: Some(signed(&current, &installer, &key)), shape: |_| {}, manifest_override: None },
        Scenario { name: "older", version: older.clone(), signed: installer.clone(), served: installer.clone(), signature: Some(signed(&older, &installer, &key)), shape: |_| {}, manifest_override: None },
        Scenario { name: "corrupt", version: next.clone(), signed: installer.clone(), served: corrupt, signature: Some(signed(&next, &installer, &key)), shape: |_| {}, manifest_override: None },
        Scenario { name: "badsig", version: next.clone(), signed: installer.clone(), served: installer.clone(), signature: Some(signed(&next, &installer, &stranger)), shape: |_| {}, manifest_override: None },
        Scenario { name: "slow", version: next.clone(), signed: padded.clone(), served: padded.clone(), signature: Some(signed(&next, &padded, &key)), shape: |b| b.throttle_bps = Some(400 * 1024), manifest_override: None },
        Scenario { name: "interrupted", version: next.clone(), signed: padded.clone(), served: padded.clone(), signature: Some(signed(&next, &padded, &key)), shape: |b| { b.throttle_bps = Some(1024 * 1024); b.fail_after_bytes = Some(3 * 1024 * 1024); b.honour_if_range = true }, manifest_override: None },
        Scenario { name: "malformed", version: next.clone(), signed: installer.clone(), served: installer.clone(), signature: None, shape: |_| {}, manifest_override: Some("<html><body>502 Bad Gateway</body></html>") },
        Scenario { name: "nosig", version: next.clone(), signed: installer.clone(), served: installer.clone(), signature: None, shape: |_| {}, manifest_override: None },
        Scenario { name: "forged", version: next.clone(), signed: installer.clone(), served: installer.clone(), signature: Some(signed(&next, &installer, &key)), shape: |_| {}, manifest_override: None },
        Scenario { name: "mirror", version: next.clone(), signed: installer.clone(), served: installer.clone(), signature: Some(signed(&next, &installer, &key)), shape: |_| {}, manifest_override: None },
    ];
    let only = arg(&args, "--only");
    let known_as = arg(&args, "--as");
    let public = |url: String| match &known_as {
        Some(name) => url.replacen(&host, name, 1),
        None => url,
    };

    let mut origins = Vec::new();
    let mut listing = serde_json::Map::new();
    for (i, s) in scenarios.into_iter().enumerate() {
        if only.as_ref().is_some_and(|o| !o.split(',').any(|n| n == s.name)) {
            continue;
        }
        let addr: SocketAddr = format!("{host}:{}", port + i as u16).parse().expect("host:port");
        let mut b = Behaviour::serving(s.served.clone());
        (s.shape)(&mut b);
        let origin = TestOrigin::start_on(addr, b).await.expect("bind");
        let asset = public(origin.url(&format!("/{}{}", package_name(&s.version).trim_end_matches(".exe"), target.suffix)));
        // Nothing listens on port 1.
        let dead = asset.replacen(&format!(":{}/", port + i as u16), ":1/", 1);
        let body = match s.manifest_override {
            Some(raw) => raw.to_string(),
            None => String::from_utf8(if s.name == "forged" { &stranger } else { &key }.manifest(&ManifestSpec {
                target,
                build_number,
                version: &s.version,
                url: if s.name == "mirror" { &dead } else { &asset },
                mirror_url: (s.name == "mirror").then_some(asset.as_str()),
                signature: s.signature.as_deref().unwrap_or(""),
                package: &s.signed,
                notes: "VoltGet QA release.\n\n- A signed test build for the updater.\n- <b>Markup</b> in notes stays text.",
                ..Default::default()
            }))
            .unwrap(),
        };
        origin.set(|b| b.routes.push(Route::new("/latest.json", "application/json", body.into_bytes())));
        let at = public(origin.url("/latest.json"));
        println!("{:<12} {at}", s.name);
        listing.insert(s.name.into(), at.into());
        origins.push(origin);
    }
    let summary = serde_json::json!({ "pubkey": key.public_b64(), "next": next, "current": current, "scenarios": listing });
    std::fs::write(&out, serde_json::to_vec_pretty(&summary).unwrap()).expect("--out");
    println!("TEST key and URLs written to {out}");

    // Until killed.
    std::future::pending::<()>().await;
    drop(origins);
}
