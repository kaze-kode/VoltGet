// SPDX-License-Identifier: AGPL-3.0-only
//! What the root lock builds the shipped `voltget-cli.exe` and
//! `voltget-nm-host.exe` from.

/// The versions of `name` in a `Cargo.lock`.
fn versions(lock: &str, name: &str) -> Vec<(u64, u64, u64)> {
    let mut out = Vec::new();
    let mut lines = lock.lines().map(str::trim);
    while let Some(l) = lines.next() {
        if l == format!("name = \"{name}\"") {
            let v = lines.next().and_then(|v| v.strip_prefix("version = \"")).and_then(|v| v.strip_suffix('"')).expect("a version after the name");
            let mut n = v.split(['.', '-', '+']).map(|p| p.parse::<u64>().unwrap_or(0));
            out.push((n.next().unwrap_or(0), n.next().unwrap_or(0), n.next().unwrap_or(0)));
        }
    }
    out
}

/// Audit run 3, F1: the CLI was built with `rustls-webpki` 0.103.15
/// (RUSTSEC-2026-0382: certificate paths through the distrusted emSign
/// intermediates could be accepted), while the GUI's lock already had
/// 0.103.16. The root lock carries no version below the fixed one.
#[test]
fn the_root_lock_has_no_rustls_webpki_below_the_fixed_release() {
    let lock = include_str!("../../../Cargo.lock");
    let found = versions(lock, "rustls-webpki");
    assert!(!found.is_empty(), "rustls-webpki is in the root lock");
    for v in found {
        assert!(v.0 > 0 || v.1 > 103 || (v.1 == 103 && v.2 >= 16), "rustls-webpki {}.{}.{} is in the root lock", v.0, v.1, v.2);
    }
}

/// RC3: the app, the command line and the setup are built from three lock
/// files, and a fix in one is easily missed in another (the root lock still
/// had `rustls` 0.23.45 and `quinn-proto` 0.11.18 when the app's had the
/// fixed ones). None of them carries a version below the one an advisory was
/// fixed in, for the crates that read what a server sends:
/// `rustls` RUSTSEC-2026-0346..0349, `quinn-proto` RUSTSEC-2026-0523/0524,
/// `quinn-udp` RUSTSEC-2026-0538, `rustls-webpki` RUSTSEC-2026-0382,
/// `webpki-root-certs` RUSTSEC-2026-0383, `url` RUSTSEC-2026-0592,
/// `serde_json` RUSTSEC-2026-0649/0650/0659, and the setup's `zstd`
/// RUSTSEC-2026-0391 and `zstd-safe` RUSTSEC-2026-0395..0406.
#[test]
fn no_shipped_lock_file_is_below_a_fixed_release() {
    let locks = [
        ("Cargo.lock", include_str!("../../../Cargo.lock")),
        ("apps/slint-native/Cargo.lock", include_str!("../../../apps/slint-native/Cargo.lock")),
        ("apps/installer/Cargo.lock", include_str!("../../../apps/installer/Cargo.lock")),
    ];
    let fixed = [
        ("rustls", (0, 23, 46)),
        ("rustls-webpki", (0, 103, 16)),
        ("webpki-root-certs", (1, 0, 10)),
        ("quinn-proto", (0, 11, 19)),
        ("quinn-udp", (0, 5, 16)),
        ("url", (2, 5, 9)),
        ("serde_json", (1, 0, 157)),
        ("zstd", (0, 13, 4)),
        ("zstd-safe", (7, 4, 0)),
    ];
    let mut old = Vec::new();
    for (name, least) in fixed {
        let mut seen = 0;
        for (file, lock) in locks {
            for v in versions(lock, name) {
                seen += 1;
                if v < least {
                    old.push(format!("{file}: {name} {}.{}.{} is below {}.{}.{}", v.0, v.1, v.2, least.0, least.1, least.2));
                }
            }
        }
        assert!(seen > 0, "{name} is in none of the lock files: this list is out of date");
    }
    assert!(old.is_empty(), "{}", old.join("\n"));
}
