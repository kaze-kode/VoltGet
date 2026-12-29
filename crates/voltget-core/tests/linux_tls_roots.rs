// SPDX-License-Identifier: AGPL-3.0-only
//! On Linux the TLS configuration trusts the system's roots and nothing
//! else: with one system root it builds, with none it refuses to build
//! rather than trust nothing or a list of its own.
//!
//! One test, in a file of its own: it sets this process's environment
//! (`SSL_CERT_FILE`, `SSL_CERT_DIR`), which `rustls-native-certs` reads, and
//! no other test may run beside it in the same process.
#![cfg(target_os = "linux")]

use base64::Engine;
use voltget_core::net::tls::client_config;
use voltget_core::Error;

#[test]
fn the_config_builds_from_the_system_roots_and_fails_closed_without_them() {
    // The machine's own roots, read before anything is changed.
    let system = rustls_native_certs::load_native_certs().certs;

    let dir = std::env::temp_dir().join(format!("voltget-tls-roots-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("certs")).unwrap();

    // No roots at all: an error, never a configuration. (A build with the
    // test-only anchors, as a whole-workspace test run unifies features,
    // always has those, so there is nothing to refuse.)
    let empty = dir.join("empty.pem");
    std::fs::write(&empty, b"").unwrap();
    std::env::set_var("SSL_CERT_FILE", &empty);
    std::env::set_var("SSL_CERT_DIR", dir.join("certs"));
    if cfg!(feature = "test-trust-roots") {
        eprintln!("built with the test anchors: the refusal with no system roots is not checked here");
    } else {
        match client_config() {
            Err(Error::Tls(why)) => assert!(why.contains("root"), "{why}"),
            Err(other) => panic!("no roots gave an unexpected error: {other:?}"),
            Ok(_) => panic!("a TLS configuration was built with no trusted roots"),
        }
    }

    // One of the system's own roots, and only it: it builds, offering both
    // protocols as always.
    match system.first() {
        Some(root) => {
            let b64 = base64::engine::general_purpose::STANDARD.encode(root.as_ref());
            let lines: Vec<&str> = b64.as_bytes().chunks(64).map(|c| std::str::from_utf8(c).unwrap()).collect();
            let pem = format!("-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n", lines.join("\n"));
            let one = dir.join("one.pem");
            std::fs::write(&one, pem).unwrap();
            std::env::set_var("SSL_CERT_FILE", &one);
            let cfg = client_config().expect("a configuration over one system root");
            assert_eq!(cfg.alpn_protocols, vec![b"h2".to_vec(), b"http/1.1".to_vec()]);
        }
        None => eprintln!("this machine has no system roots: only the refusal was checked"),
    }

    std::env::remove_var("SSL_CERT_FILE");
    std::env::remove_var("SSL_CERT_DIR");
    let _ = std::fs::remove_dir_all(&dir);
}
