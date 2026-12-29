// SPDX-License-Identifier: AGPL-3.0-only
//! HTTP authentication a server asks for: Basic and Digest (RFC 7617, 7616).
//!
//! Credentials are only ever sent **in answer to a challenge** from the
//! origin they belong to: a `401` with `WWW-Authenticate` from that origin.
//! Nothing is sent pre-emptively, and never to a redirect target on another
//! origin — the same rule the cookie already follows (`RequestContext`). A
//! password therefore cannot leak to a host that never asked for it, nor in
//! clear text to one that only ever redirected.
//!
//! Digest is answered per request, as the RFC requires: the request's own
//! method and URI, a counter that goes up with every request on the nonce,
//! and a fresh client nonce. A server that says the nonce is stale gets a new
//! answer with the new nonce; a server that refuses the same credentials a
//! second time gets nothing more — the failure is the user's to fix.

use std::sync::{Arc, Mutex};

use base64::Engine as _;
use md5::Md5;
use sha2::{Digest as _, Sha256};

/// A user name and password for one origin. `Debug` never shows the password.
#[derive(Clone, PartialEq, Eq)]
pub struct Login {
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for Login {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Login").field("username", &self.username).field("password", &"<redacted>").finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Algorithm {
    Md5,
    Md5Sess,
    Sha256,
    Sha256Sess,
}

impl Algorithm {
    fn parse(s: Option<&str>) -> Option<Self> {
        match s.map(|s| s.to_ascii_uppercase()).as_deref() {
            None | Some("MD5") => Some(Algorithm::Md5),
            Some("MD5-SESS") => Some(Algorithm::Md5Sess),
            Some("SHA-256") => Some(Algorithm::Sha256),
            Some("SHA-256-SESS") => Some(Algorithm::Sha256Sess),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Algorithm::Md5 => "MD5",
            Algorithm::Md5Sess => "MD5-sess",
            Algorithm::Sha256 => "SHA-256",
            Algorithm::Sha256Sess => "SHA-256-sess",
        }
    }

    fn hash(self, data: &str) -> String {
        match self {
            Algorithm::Md5 | Algorithm::Md5Sess => hex::encode(Md5::digest(data.as_bytes())),
            Algorithm::Sha256 | Algorithm::Sha256Sess => hex::encode(Sha256::digest(data.as_bytes())),
        }
    }

    fn sess(self) -> bool {
        matches!(self, Algorithm::Md5Sess | Algorithm::Sha256Sess)
    }

    /// Preference when a server offers several: the stronger hash first.
    fn rank(self) -> u8 {
        match self {
            Algorithm::Sha256 | Algorithm::Sha256Sess => 2,
            Algorithm::Md5 | Algorithm::Md5Sess => 1,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DigestChallenge {
    realm: String,
    nonce: String,
    opaque: Option<String>,
    /// `auth` when the server offers it; `None` for the RFC 2069 form.
    qop_auth: bool,
    algorithm: Algorithm,
    userhash: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Challenge {
    Basic,
    Digest(DigestChallenge),
}

/// What an origin's `WWW-Authenticate` headers ask for, the strongest first.
fn parse_challenges<'a>(values: impl Iterator<Item = &'a str>) -> Option<(Challenge, bool)> {
    let mut best: Option<(Challenge, bool)> = None;
    for value in values {
        for (scheme, params) in split_challenges(value) {
            // Echoed into a header: never with a line break or NUL in it (no
            // server sends one; a proxy's `407` is parsed by hand).
            if params.iter().any(|(_, v)| v.contains(['\r', '\n', '\0'])) {
                continue;
            }
            if scheme.eq_ignore_ascii_case("basic") {
                if best.is_none() {
                    best = Some((Challenge::Basic, false));
                }
            } else if scheme.eq_ignore_ascii_case("digest") {
                let get = |k: &str| params.iter().find(|(n, _)| n.eq_ignore_ascii_case(k)).map(|(_, v)| v.clone());
                let Some(algorithm) = Algorithm::parse(get("algorithm").as_deref()) else { continue };
                let (Some(realm), Some(nonce)) = (get("realm"), get("nonce")) else { continue };
                let qop = get("qop");
                // Only `auth` is answered: `auth-int` hashes the request body,
                // and a download sends none, but a server that offers only it
                // is not one this client claims to satisfy.
                let qop_auth = qop.as_deref().is_some_and(|q| q.split(',').any(|x| x.trim().eq_ignore_ascii_case("auth")));
                if qop.is_some() && !qop_auth {
                    continue;
                }
                let stale = get("stale").is_some_and(|s| s.eq_ignore_ascii_case("true"));
                let userhash = get("userhash").is_some_and(|s| s.eq_ignore_ascii_case("true"));
                let d = DigestChallenge { realm, nonce, opaque: get("opaque"), qop_auth, algorithm, userhash };
                let better = match &best {
                    Some((Challenge::Digest(cur), _)) => d.algorithm.rank() > cur.algorithm.rank(),
                    _ => true,
                };
                if better {
                    best = Some((Challenge::Digest(d), stale));
                }
            }
        }
    }
    best
}

/// Split one header value into challenges: `scheme k=v, k="v", scheme2 ...`.
fn split_challenges(value: &str) -> Vec<(String, Vec<(String, String)>)> {
    let mut out: Vec<(String, Vec<(String, String)>)> = Vec::new();
    let mut rest = value.trim();
    while !rest.is_empty() {
        // A token followed by `=` is a parameter of the current challenge;
        // otherwise it starts a new one.
        let token_end = rest.find(|c: char| c == '=' || c == ',' || c.is_whitespace()).unwrap_or(rest.len());
        let token = &rest[..token_end];
        let after = rest[token_end..].trim_start();
        if after.starts_with('=') && !out.is_empty() {
            let mut v = after[1..].trim_start();
            let value = if let Some(q) = v.strip_prefix('"') {
                let mut s = String::new();
                let mut chars = q.char_indices();
                let mut end = q.len();
                while let Some((i, c)) = chars.next() {
                    match c {
                        '\\' => {
                            if let Some((_, n)) = chars.next() {
                                s.push(n);
                            }
                        }
                        '"' => {
                            end = i + 1;
                            break;
                        }
                        c => s.push(c),
                    }
                }
                v = &q[end.min(q.len())..];
                s
            } else {
                let e = v.find(',').unwrap_or(v.len());
                let s = v[..e].trim().to_string();
                v = &v[e..];
                s
            };
            if let Some(last) = out.last_mut() {
                last.1.push((token.to_string(), value));
            }
            rest = v.trim_start().trim_start_matches(',').trim_start();
        } else if token.is_empty() {
            // Starts with `,` or with a stray `=` (no challenge to give it
            // to): skip it. Always at least one character, or a value such
            // as `=x` would loop here forever (SEC-13).
            rest = after.trim_start_matches([',', '=']).trim_start();
        } else {
            out.push((token.to_string(), Vec::new()));
            rest = after.trim_start_matches(',').trim_start();
        }
    }
    out
}

/// The answers one download gives the challenges of its credential origin,
/// shared by every request the download makes.
#[derive(Clone, Default)]
pub struct AuthState {
    inner: Arc<Mutex<AuthInner>>,
}

#[derive(Default, Clone)]
struct AuthInner {
    challenge: Option<Challenge>,
    /// Requests made on the current Digest nonce.
    nc: u32,
    /// Challenges answered that the server then refused again, not stale.
    refused: u32,
}

impl std::fmt::Debug for AuthState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AuthState")
    }
}

/// What to do after a `401`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChallengeOutcome {
    /// A challenge this client can answer that it had not answered yet (or
    /// a fresh nonce): send the request again.
    Retry,
    /// Nothing to answer with, or the same credentials were refused: the
    /// `401` is the answer.
    GiveUp,
}

impl AuthState {
    /// A copy that goes its own way from here: what has been answered so far,
    /// but no longer shared. For requests racing each other before one is
    /// chosen (a probe on every adapter at once), whose first `401`s would
    /// otherwise look like a refused login to each other.
    pub fn detached(&self) -> Self {
        let inner = self.inner.lock().unwrap().clone();
        Self { inner: Arc::new(Mutex::new(inner)) }
    }

    /// Take in a `401`'s `WWW-Authenticate` headers.
    pub fn on_challenge<'a>(&self, headers: impl Iterator<Item = &'a str>) -> ChallengeOutcome {
        let Some((challenge, stale)) = parse_challenges(headers) else { return ChallengeOutcome::GiveUp };
        let mut g = self.inner.lock().unwrap();
        let answered_before = g.challenge.is_some();
        // A stale nonce is the server rotating it, not refusing the login.
        if answered_before && !stale {
            g.refused += 1;
        }
        if g.refused > 0 {
            return ChallengeOutcome::GiveUp;
        }
        g.challenge = Some(challenge);
        g.nc = 0;
        ChallengeOutcome::Retry
    }

    /// The `Authorization` value for a request, once a challenge has been
    /// answered. `path` is the request-target (path and query).
    pub fn authorization(&self, login: &Login, method: &str, path: &str) -> Option<String> {
        let mut g = self.inner.lock().unwrap();
        match g.challenge.clone()? {
            Challenge::Basic => {
                let raw = format!("{}:{}", login.username, login.password);
                Some(format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(raw)))
            }
            Challenge::Digest(d) => {
                g.nc += 1;
                let nc = format!("{:08x}", g.nc);
                let cnonce = hex::encode(rand::random::<[u8; 12]>());
                Some(digest_response(login, &d, method, path, &nc, &cnonce))
            }
        }
    }
}

fn digest_response(login: &Login, d: &DigestChallenge, method: &str, uri: &str, nc: &str, cnonce: &str) -> String {
    let alg = d.algorithm;
    let mut ha1 = alg.hash(&format!("{}:{}:{}", login.username, d.realm, login.password));
    if alg.sess() {
        ha1 = alg.hash(&format!("{ha1}:{}:{cnonce}", d.nonce));
    }
    let ha2 = alg.hash(&format!("{method}:{uri}"));
    let response = if d.qop_auth {
        alg.hash(&format!("{ha1}:{}:{nc}:{cnonce}:auth:{ha2}", d.nonce))
    } else {
        alg.hash(&format!("{ha1}:{}:{ha2}", d.nonce))
    };
    let quote = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let username = if d.userhash { alg.hash(&format!("{}:{}", login.username, d.realm)) } else { login.username.clone() };
    let mut h = format!(
        "Digest username=\"{}\", realm=\"{}\", nonce=\"{}\", uri=\"{}\", algorithm={}, response=\"{response}\"",
        quote(&username),
        quote(&d.realm),
        quote(&d.nonce),
        quote(uri),
        alg.name(),
    );
    if d.qop_auth {
        h.push_str(&format!(", qop=auth, nc={nc}, cnonce=\"{cnonce}\""));
    }
    if let Some(o) = &d.opaque {
        h.push_str(&format!(", opaque=\"{}\"", quote(o)));
    }
    if d.userhash {
        h.push_str(", userhash=true");
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SEC-13: a malformed challenge from the server ends; it never spins.
    #[test]
    fn a_stray_equals_sign_does_not_hang_the_parser() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for v in ["=x", ", =x", "=", "==, =Basic", " = realm=x"] {
                let _ = split_challenges(v);
                let _ = parse_challenges([v].into_iter());
            }
            let _ = tx.send(());
        });
        assert!(rx.recv_timeout(std::time::Duration::from_secs(5)).is_ok(), "the challenge parser did not finish");
    }

    fn login(u: &str, p: &str) -> Login {
        Login { username: u.into(), password: p.into() }
    }

    #[test]
    fn the_rfc_2617_example_digest_is_reproduced() {
        // RFC 2617 §3.5: Mufasa / "Circle Of Life".
        let d = DigestChallenge {
            realm: "testrealm@host.com".into(),
            nonce: "dcd98b7102dd2f0e8b11d0f600bfb0c093".into(),
            opaque: Some("5ccc069c403ebaf9f0171e9517f40e41".into()),
            qop_auth: true,
            algorithm: Algorithm::Md5,
            userhash: false,
        };
        let h = digest_response(&login("Mufasa", "Circle Of Life"), &d, "GET", "/dir/index.html", "00000001", "0a4f113b");
        assert!(h.contains("response=\"6629fae49393a05397450978507c4ef1\""), "{h}");
        assert!(h.contains("qop=auth, nc=00000001, cnonce=\"0a4f113b\""));
        assert!(h.contains("opaque=\"5ccc069c403ebaf9f0171e9517f40e41\""));
    }

    #[test]
    fn the_rfc_7616_sha_256_example_is_reproduced() {
        // RFC 7616 §3.9.1.
        let d = DigestChallenge {
            realm: "http-auth@example.org".into(),
            nonce: "7ypf/xlj9XXwfDPEoM4URrv/xwf94BcCAzFZH4GiTo0v".into(),
            opaque: Some("FQhe/qaU925kfnzjCev0ciny7QMkPqMAFRtzCUYo5tdS".into()),
            qop_auth: true,
            algorithm: Algorithm::Sha256,
            userhash: false,
        };
        let h = digest_response(
            &login("Mufasa", "Circle of Life"),
            &d,
            "GET",
            "/dir/index.html",
            "00000001",
            "f2/wE4q74E6zIJEtWaHKaf5wv/H5QzzpXusqGemxURZJ",
        );
        assert!(h.contains("response=\"753927fa0e85d155564e2e272a28d1802ca10daf4496794697cf8db5856cb6c1\""), "{h}");
    }

    #[test]
    fn challenges_are_parsed_and_the_strongest_is_chosen() {
        let (c, stale) = parse_challenges(
            [
                r#"Basic realm="files""#,
                r#"Digest realm="files", qop="auth,auth-int", nonce="n1", algorithm=MD5, opaque="o""#,
                r#"Digest realm="files", qop="auth", nonce="n2", algorithm=SHA-256, stale=TRUE"#,
            ]
            .into_iter(),
        )
        .unwrap();
        assert!(stale);
        match c {
            Challenge::Digest(d) => {
                assert_eq!((d.nonce.as_str(), d.algorithm), ("n2", Algorithm::Sha256));
                assert!(d.qop_auth);
            }
            other => panic!("{other:?}"),
        }
        // Several challenges in one header value, and a quoted comma.
        let (c, _) = parse_challenges([r#"Newauth realm="a, b", Basic realm="simple""#].into_iter()).unwrap();
        assert_eq!(c, Challenge::Basic);
        assert!(parse_challenges([r#"Bearer realm="api""#].into_iter()).is_none(), "nothing this client answers");
        assert!(parse_challenges([r#"Digest realm="x", nonce="n", qop="auth-int""#].into_iter()).is_none());
    }

    /// A `407` is read by hand from the proxy's answer, and its realm and nonce go back to it in a header written
    /// by hand: a bare CR or LF in them would end that header and start one of the proxy's choosing.
    #[test]
    fn a_challenge_with_a_line_break_in_it_is_never_answered() {
        for bad in ["Digest realm=\"x\rX-Added: 1\", nonce=\"n\", qop=\"auth\"", "Digest realm=\"x\", nonce=\"n\nX-Added: 1\"", "Digest realm=\"x\", nonce=\"n\", opaque=\"o\\\r\"", "Digest realm=\"x\0\", nonce=\"n\""] {
            assert!(parse_challenges([bad].into_iter()).is_none(), "{bad:?}");
        }
        let (c, _) = parse_challenges(["Digest realm=\"x\ry\", nonce=\"n\", Basic realm=\"ok\""].into_iter()).unwrap();
        assert_eq!(c, Challenge::Basic, "the one beside it still counts");
    }

    #[test]
    fn credentials_are_answered_once_then_a_second_refusal_gives_up_unless_the_nonce_was_stale() {
        let s = AuthState::default();
        let l = login("u", "p");
        assert_eq!(s.authorization(&l, "GET", "/"), None, "nothing is sent before a challenge");
        assert_eq!(s.on_challenge([r#"Basic realm="r""#].into_iter()), ChallengeOutcome::Retry);
        assert_eq!(s.authorization(&l, "GET", "/").as_deref(), Some("Basic dTpw"));
        assert_eq!(s.on_challenge([r#"Basic realm="r""#].into_iter()), ChallengeOutcome::GiveUp, "refused: the user's to fix");

        let d = AuthState::default();
        assert_eq!(d.on_challenge([r#"Digest realm="r", nonce="a", qop="auth""#].into_iter()), ChallengeOutcome::Retry);
        let first = d.authorization(&l, "GET", "/f").unwrap();
        let second = d.authorization(&l, "GET", "/f").unwrap();
        assert!(first.contains("nc=00000001") && second.contains("nc=00000002"), "a counter per request");
        assert_eq!(d.on_challenge([r#"Digest realm="r", nonce="b", qop="auth", stale=true"#].into_iter()), ChallengeOutcome::Retry);
        assert!(d.authorization(&l, "GET", "/f").unwrap().contains("nonce=\"b\""));
    }

    #[test]
    fn a_detached_state_does_not_see_the_others_challenges() {
        let shared = AuthState::default();
        let a = shared.detached();
        let b = shared.detached();
        // Both race their first request: each is challenged once, and
        // neither takes the other's challenge for a refusal.
        assert_eq!(a.on_challenge([r#"Basic realm="r""#].into_iter()), ChallengeOutcome::Retry);
        assert_eq!(b.on_challenge([r#"Basic realm="r""#].into_iter()), ChallengeOutcome::Retry);
        assert_eq!(shared.authorization(&login("u", "p"), "GET", "/"), None, "the original is untouched");
    }

    #[test]
    fn the_password_never_reaches_debug_output() {
        assert!(!format!("{:?}", login("user", "hunter2")).contains("hunter2"));
    }
}
