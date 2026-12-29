// SPDX-License-Identifier: AGPL-3.0-only
//! A key kept in a file signs what the app then accepts: the owner's, with a
//! password, and a trial's, without one.
#![cfg(feature = "test-support")]

use voltget_update::testing::TestSigner;

fn file(password: &str) -> String {
    let pair = minisign::KeyPair::generate_encrypted_keypair(Some(password.into())).unwrap();
    pair.sk.to_box(Some("a test key")).unwrap().into_string()
}

#[test]
fn a_trial_key_is_read_back_from_its_file() {
    let dir = std::env::temp_dir().join(format!("voltget-key-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("voltget-update.key");
    std::fs::write(&path, file("")).unwrap();
    let signer = TestSigner::load(&path);
    std::fs::remove_dir_all(&dir).unwrap();
    signer.key();
}

#[test]
fn a_key_with_a_password_needs_it() {
    let text = file("correct horse");
    let open = |p: &str| minisign::SecretKeyBox::from_string(&text).unwrap().into_secret_key(Some(p.into()));
    assert!(open("").is_err());
    assert!(open("wrong").is_err());
    let sk = open("correct horse").unwrap();
    let pk = minisign::PublicKey::from_secret_key(&sk).unwrap();
    let signed = minisign::sign(Some(&pk), &sk, &b"package"[..], Some("file:x"), None).unwrap();
    minisign::verify(&pk, &signed, std::io::Cursor::new(b"package"), true, false, false).unwrap();
}
