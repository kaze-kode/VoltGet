// SPDX-License-Identifier: AGPL-3.0-only
//! Interoperability with the official Tauri release tooling.
//!
//! `fixtures/tauri-signer` was produced by the real `tauri signer` CLI
//! (2.11): a throwaway key pair was generated, a small file named
//! `VoltGet_9.9.9_x64-setup.exe` was signed, and the **private key was
//! deleted**. Only the public key (`key.pub`), the signature (`package.sig`)
//! and the signed bytes (`package.bin`) are kept. The key is TEST ONLY and
//! is not, and never was, a VoltGet release key.

use voltget_update::verify::{signed_version, verify_bytes, verify_file};
use voltget_update::{AppVersion, FaultCode, TrustedKey};

const KEY: &str = include_str!("fixtures/tauri-signer/key.pub");
const SIG: &str = include_str!("fixtures/tauri-signer/package.sig");
const PACKAGE: &[u8] = include_bytes!("fixtures/tauri-signer/package.bin");

fn v(s: &str) -> AppVersion {
    AppVersion::parse(s).unwrap()
}

#[test]
fn a_package_signed_by_the_tauri_cli_verifies() {
    let key = TrustedKey::from_tauri(KEY).expect("the CLI's public key format");
    verify_bytes(PACKAGE, SIG, &key, &v("9.9.9")).expect("the CLI's signature format");

    let path = std::env::temp_dir().join(format!("voltget-tauri-signer-{}.bin", std::process::id()));
    std::fs::write(&path, PACKAGE).unwrap();
    let mut f = std::fs::File::open(&path).unwrap();
    verify_file(&mut f, SIG, &key, &v("9.9.9"), b"MZ").expect("streamed, too");
    drop(f);
    let _ = std::fs::remove_file(path);
}

#[test]
fn the_cli_signed_file_name_carries_the_version() {
    use base64::Engine;
    let text = String::from_utf8(base64::engine::general_purpose::STANDARD.decode(SIG.trim()).unwrap()).unwrap();
    let comment = text.lines().find_map(|l| l.strip_prefix("trusted comment: ")).unwrap();
    assert!(comment.contains("file:VoltGet_9.9.9_x64-setup.exe"), "{comment}");
    assert_eq!(signed_version(comment), Some(v("9.9.9")));
}

#[test]
fn the_cli_signature_binds_version_bytes_and_key() {
    let key = TrustedKey::from_tauri(KEY).unwrap();
    // Announced as another version.
    assert_eq!(verify_bytes(PACKAGE, SIG, &key, &v("10.0.0")).unwrap_err().code, FaultCode::VersionMismatch);
    // One byte changed.
    let mut changed = PACKAGE.to_vec();
    changed[10] ^= 1;
    assert_eq!(verify_bytes(&changed, SIG, &key, &v("9.9.9")).unwrap_err().code, FaultCode::SignatureInvalid);
    // Another key.
    let other = voltget_update::testing::TestSigner::generate().key();
    assert_eq!(verify_bytes(PACKAGE, SIG, &other, &v("9.9.9")).unwrap_err().code, FaultCode::SignatureInvalid);
}
