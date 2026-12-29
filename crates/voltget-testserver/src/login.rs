// SPDX-License-Identifier: AGPL-3.0-only
//! An origin that asks for a login: Basic, or Digest (MD5 or SHA-256, with
//! `qop=auth`) whose nonce it can rotate, verified exactly as a server would.

use std::sync::atomic::{AtomicU64, Ordering};

use base64::Engine as _;
use md5::Md5;
use sha2::{Digest as _, Sha256};

/// Which challenge the origin sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginScheme {
    Basic,
    DigestMd5,
    DigestSha256,
}

/// A login the origin demands.
#[derive(Debug, Clone)]
pub struct TestLogin {
    pub user: String,
    pub pass: String,
    pub scheme: LoginScheme,
    /// Rotate the Digest nonce after this many accepted requests, answering
    /// the next one with `stale=true`.
    pub rotate_nonce_every: Option<u64>,
}

impl TestLogin {
    pub fn new(user: &str, pass: &str, scheme: LoginScheme) -> Self {
        TestLogin { user: user.into(), pass: pass.into(), scheme, rotate_nonce_every: None }
    }
}

/// What the origin saw of logins. Server-side evidence, independent of the
/// client's own account of what it sent.
#[derive(Debug, Default)]
pub struct LoginStats {
    /// `401` challenges sent.
    pub challenges: AtomicU64,
    /// Requests carrying `Authorization` before any challenge was sent: a
    /// client sending a password unasked.
    pub unsolicited: AtomicU64,
    /// Requests the login admitted.
    pub admitted: AtomicU64,
    nonce_generation: AtomicU64,
    on_this_nonce: AtomicU64,
}

pub(crate) enum Verdict {
    Admit,
    /// Send `401` with this `WWW-Authenticate` value.
    Challenge(String),
}

const REALM: &str = "voltget-test";

fn nonce(gen: u64) -> String {
    format!("n{gen:08x}deadbeef")
}

fn params(v: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = v;
    while let Some(eq) = rest.find('=') {
        let key = rest[..eq].trim().trim_start_matches(',').trim().to_string();
        let after = rest[eq + 1..].trim_start();
        let (val, next) = if let Some(q) = after.strip_prefix('"') {
            let end = q.find('"').unwrap_or(q.len());
            (q[..end].to_string(), &q[(end + 1).min(q.len())..])
        } else {
            let end = after.find(',').unwrap_or(after.len());
            (after[..end].trim().to_string(), &after[end..])
        };
        out.push((key, val));
        rest = next;
    }
    out
}

pub(crate) fn check(login: &TestLogin, stats: &LoginStats, authorization: Option<&str>, method: &str, path: &str) -> Verdict {
    if authorization.is_some() && stats.challenges.load(Ordering::Relaxed) == 0 {
        stats.unsolicited.fetch_add(1, Ordering::Relaxed);
    }
    let gen = stats.nonce_generation.load(Ordering::Relaxed);
    let challenge = |stale: bool| {
        stats.challenges.fetch_add(1, Ordering::Relaxed);
        match login.scheme {
            LoginScheme::Basic => format!("Basic realm=\"{REALM}\""),
            LoginScheme::DigestMd5 | LoginScheme::DigestSha256 => format!(
                "Digest realm=\"{REALM}\", qop=\"auth\", nonce=\"{}\", opaque=\"op4que\", algorithm={}{}",
                nonce(gen),
                if login.scheme == LoginScheme::DigestMd5 { "MD5" } else { "SHA-256" },
                if stale { ", stale=true" } else { "" }
            ),
        }
    };
    let Some(auth) = authorization else { return Verdict::Challenge(challenge(false)) };
    let ok = match login.scheme {
        LoginScheme::Basic => {
            let want = base64::engine::general_purpose::STANDARD.encode(format!("{}:{}", login.user, login.pass));
            auth == format!("Basic {want}")
        }
        LoginScheme::DigestMd5 | LoginScheme::DigestSha256 => {
            let Some(p) = auth.strip_prefix("Digest ") else { return Verdict::Challenge(challenge(false)) };
            let p = params(p);
            let get = |k: &str| p.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str()).unwrap_or("");
            if get("nonce") != nonce(gen) {
                // An old nonce with an otherwise right answer is stale.
                return Verdict::Challenge(challenge(true));
            }
            let h = |s: String| -> String {
                if login.scheme == LoginScheme::DigestMd5 {
                    hex::encode(Md5::digest(s.as_bytes()))
                } else {
                    hex::encode(Sha256::digest(s.as_bytes()))
                }
            };
            let ha1 = h(format!("{}:{REALM}:{}", login.user, login.pass));
            let ha2 = h(format!("{method}:{}", get("uri")));
            let want = h(format!("{ha1}:{}:{}:{}:auth:{ha2}", get("nonce"), get("nc"), get("cnonce")));
            get("username") == login.user && get("uri") == path && get("qop") == "auth" && get("opaque") == "op4que" && get("response") == want
        }
    };
    if !ok {
        return Verdict::Challenge(challenge(false));
    }
    stats.admitted.fetch_add(1, Ordering::Relaxed);
    if let Some(every) = login.rotate_nonce_every {
        if stats.on_this_nonce.fetch_add(1, Ordering::Relaxed) + 1 >= every {
            stats.on_this_nonce.store(0, Ordering::Relaxed);
            stats.nonce_generation.fetch_add(1, Ordering::Relaxed);
        }
    }
    Verdict::Admit
}
