// SPDX-License-Identifier: AGPL-3.0-only
//! Pairing: which browser profiles may hand work to VoltGet.
//!
//! ```text
//! extension: pair_request ─► VoltGet shows "Brave wants to connect · K7Q-2MX"
//! popup:     shows the same code, polls pair_poll
//! user:      approves in VoltGet ─► next pair_poll delivers the token, once
//! ```
//!
//! * A token is 256 bits from the OS RNG, hex-encoded. VoltGet stores only its
//!   SHA-256 and compares digests in constant time.
//! * A token is bound to the install id *and* the browser-asserted origin. A
//!   token copied into another extension (different origin) does not work.
//! * Pending requests expire, are limited per origin and globally, and each
//!   delivers its token exactly once.
//! * Clients are listed with browser, version and last use, and can be revoked
//!   from VoltGet or unpaired from the extension.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use voltget_browser::origin::CallerOrigin;
use voltget_browser::protocol::{BrowserKind, ClientInfo};
use ring::rand::SecureRandom;
use serde::{Deserialize, Serialize};

/// How long a pairing request waits for the user.
pub const PAIRING_TTL: Duration = Duration::from_secs(120);
/// Outstanding requests allowed from one extension origin.
const MAX_PENDING_PER_ORIGIN: usize = 2;
/// Outstanding requests allowed overall.
const MAX_PENDING_TOTAL: usize = 8;
/// Code alphabet without look-alikes (no 0/O, 1/I/L).
const CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

#[derive(Debug, thiserror::Error)]
pub enum PairingError {
    #[error("too many pairing requests are waiting; approve or deny them in VoltGet first")]
    TooManyPending,
    #[error("the pairing store could not be written: {0}")]
    Store(String),
    #[error("randomness unavailable")]
    Random,
}

/// A paired browser profile, as persisted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedClient {
    pub install_id: String,
    pub origin: CallerOrigin,
    pub browser: BrowserKind,
    pub browser_version: String,
    pub extension_version: String,
    /// Hex SHA-256 of the token. The token itself is never stored.
    pub token_sha256: String,
    pub paired_at_unix: u64,
    pub last_seen_unix: u64,
    /// What the extension last said it may do in its profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<voltget_browser::protocol::ClientState>,
}

/// What the UI shows for a pending request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingPairing {
    pub pairing_id: String,
    pub code: String,
    pub browser: BrowserKind,
    pub browser_version: String,
    pub extension_id: String,
    pub expires_in_secs: u64,
}

/// Result of polling a pairing request.
#[derive(Clone, PartialEq, Eq)]
pub enum PollOutcome {
    Pending { code: String, expires_in_secs: u64 },
    /// Approved; the token, delivered this one time.
    Approved { token: String },
    Denied,
    /// Expired, already delivered, or never existed.
    Expired,
}

impl std::fmt::Debug for PollOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PollOutcome::Pending { code, expires_in_secs } => f
                .debug_struct("Pending")
                .field("code", code)
                .field("expires_in_secs", expires_in_secs)
                .finish(),
            PollOutcome::Approved { .. } => f.write_str("Approved { token: <redacted> }"),
            PollOutcome::Denied => f.write_str("Denied"),
            PollOutcome::Expired => f.write_str("Expired"),
        }
    }
}

enum PendingState {
    Waiting,
    Approved,
    Denied,
}

struct Pending {
    install_id: String,
    origin: CallerOrigin,
    client: ClientInfo,
    code: String,
    created: Instant,
    state: PendingState,
}

#[derive(Default, Serialize, Deserialize)]
struct StoreFile {
    clients: Vec<PairedClient>,
}

pub struct Pairing {
    path: PathBuf,
    clients: BTreeMap<String, PairedClient>,
    pending: BTreeMap<String, Pending>,
    ttl: Duration,
    rng: ring::rand::SystemRandom,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Compare two digests without an early exit, so the time taken does not
/// reveal how many leading bytes matched.
fn digests_equal(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn sha256_hex(s: &str) -> String {
    hex::encode(ring::digest::digest(&ring::digest::SHA256, s.as_bytes()))
}

impl Pairing {
    /// Load the store in `dir`. A missing file is an empty store; an unreadable
    /// one is an error rather than silently forgetting every paired browser.
    pub fn open(dir: &Path) -> Result<Self, PairingError> {
        Self::open_with_ttl(dir, PAIRING_TTL)
    }

    pub fn open_with_ttl(dir: &Path, ttl: Duration) -> Result<Self, PairingError> {
        let path = dir.join("browser-clients.json");
        let clients = match std::fs::read(&path) {
            // An unreadable list fails safe: nothing is paired, and every
            // browser asks to pair again. The file is kept beside it first.
            // Refusing to open instead switched browser integration off for
            // good until someone deleted the file by hand.
            Ok(bytes) => match serde_json::from_slice::<StoreFile>(&bytes) {
                Ok(store) => store.clients.into_iter().map(|c| (c.install_id.clone(), c)).collect(),
                Err(e) => {
                    let copy = path.with_extension("json.unreadable.bak");
                    let _ = std::fs::write(&copy, &bytes);
                    tracing::warn!(error = %e, kept = %copy.display(), "browser pairings unreadable; every browser pairs again");
                    BTreeMap::new()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(PairingError::Store(e.to_string())),
        };
        Ok(Self {
            path,
            clients,
            pending: BTreeMap::new(),
            ttl,
            rng: ring::rand::SystemRandom::new(),
        })
    }

    fn random_bytes<const N: usize>(&self) -> Result<[u8; N], PairingError> {
        let mut b = [0u8; N];
        self.rng.fill(&mut b).map_err(|_| PairingError::Random)?;
        Ok(b)
    }

    fn expire(&mut self) {
        let ttl = self.ttl;
        self.pending.retain(|_, p| p.created.elapsed() < ttl);
    }

    /// Start a pairing request. Re-requesting from the same install replaces
    /// its earlier request rather than stacking another.
    pub fn request(&mut self, origin: CallerOrigin, client: ClientInfo) -> Result<PendingPairing, PairingError> {
        self.expire();
        self.pending
            .retain(|_, p| !(p.install_id == client.install_id && p.origin == origin));
        let from_origin = self.pending.values().filter(|p| p.origin == origin).count();
        if from_origin >= MAX_PENDING_PER_ORIGIN || self.pending.len() >= MAX_PENDING_TOTAL {
            return Err(PairingError::TooManyPending);
        }

        let pairing_id = hex::encode(self.random_bytes::<16>()?);
        let raw = self.random_bytes::<6>()?;
        let code: String = raw
            .iter()
            .map(|b| CODE_ALPHABET[*b as usize % CODE_ALPHABET.len()] as char)
            .collect();
        let code = format!("{}-{}", &code[..3], &code[3..]);

        let view = PendingPairing {
            pairing_id: pairing_id.clone(),
            code: code.clone(),
            browser: client.browser,
            browser_version: client.browser_version.clone(),
            extension_id: origin.extension_id().to_string(),
            expires_in_secs: self.ttl.as_secs(),
        };
        self.pending.insert(
            pairing_id,
            Pending {
                install_id: client.install_id.clone(),
                origin,
                client,
                code,
                created: Instant::now(),
                state: PendingState::Waiting,
            },
        );
        Ok(view)
    }

    /// Requests still waiting for the user.
    pub fn pending(&mut self) -> Vec<PendingPairing> {
        self.expire();
        self.pending
            .iter()
            .filter(|(_, p)| matches!(p.state, PendingState::Waiting))
            .map(|(id, p)| PendingPairing {
                pairing_id: id.clone(),
                code: p.code.clone(),
                browser: p.client.browser,
                browser_version: p.client.browser_version.clone(),
                extension_id: p.origin.extension_id().to_string(),
                expires_in_secs: self.ttl.saturating_sub(p.created.elapsed()).as_secs(),
            })
            .collect()
    }

    /// The user approved or denied a request in VoltGet.
    pub fn resolve(&mut self, pairing_id: &str, approve: bool) -> bool {
        self.expire();
        match self.pending.get_mut(pairing_id) {
            Some(p) if matches!(p.state, PendingState::Waiting) => {
                p.state = if approve { PendingState::Approved } else { PendingState::Denied };
                true
            }
            _ => false,
        }
    }

    /// The extension polls. Only the install and origin that made the request
    /// may collect its outcome, and an approval's token is minted and handed
    /// over exactly once.
    pub fn poll(&mut self, origin: &CallerOrigin, install_id: &str, pairing_id: &str) -> Result<PollOutcome, PairingError> {
        self.expire();
        let Some(p) = self.pending.get(pairing_id) else {
            return Ok(PollOutcome::Expired);
        };
        if &p.origin != origin || p.install_id != install_id {
            // Someone else's pairing id: indistinguishable from a missing one.
            return Ok(PollOutcome::Expired);
        }
        match p.state {
            PendingState::Waiting => Ok(PollOutcome::Pending {
                code: p.code.clone(),
                expires_in_secs: self.ttl.saturating_sub(p.created.elapsed()).as_secs(),
            }),
            PendingState::Denied => {
                self.pending.remove(pairing_id);
                Ok(PollOutcome::Denied)
            }
            PendingState::Approved => {
                let p = self.pending.remove(pairing_id).expect("present");
                let token = hex::encode(self.random_bytes::<32>()?);
                let now = unix_now();
                let client = PairedClient {
                    install_id: p.install_id.clone(),
                    origin: p.origin,
                    browser: p.client.browser,
                    browser_version: p.client.browser_version,
                    extension_version: p.client.extension_version,
                    token_sha256: sha256_hex(&token),
                    paired_at_unix: now,
                    last_seen_unix: now,
                    state: None,
                };
                let previous = self.clients.insert(p.install_id.clone(), client);
                if let Err(e) = self.save() {
                    // Not persisted means not paired: restore and report.
                    match previous {
                        Some(prev) => self.clients.insert(p.install_id, prev),
                        None => self.clients.remove(&p.install_id),
                    };
                    return Err(e);
                }
                Ok(PollOutcome::Approved { token })
            }
        }
    }

    /// Check a request's credentials. Returns the paired client on success.
    pub fn authenticate(&mut self, origin: &CallerOrigin, install_id: &str, token: &str) -> Option<&PairedClient> {
        let digest = ring::digest::digest(&ring::digest::SHA256, token.as_bytes());
        let client = self.clients.get_mut(install_id)?;
        let stored = hex::decode(&client.token_sha256).ok()?;
        let token_ok = digests_equal(&stored, digest.as_ref());
        if !token_ok || &client.origin != origin {
            return None;
        }
        client.last_seen_unix = unix_now();
        Some(client)
    }

    pub fn clients(&self) -> Vec<PairedClient> {
        self.clients.values().cloned().collect()
    }

    /// Record what a client says it may do. Saved only when it changed.
    pub fn set_state(&mut self, install_id: &str, state: voltget_browser::protocol::ClientState) -> Result<bool, PairingError> {
        let Some(client) = self.clients.get_mut(install_id) else {
            return Ok(false);
        };
        if client.state == Some(state) {
            return Ok(false);
        }
        let before = client.state.replace(state);
        if let Err(e) = self.save() {
            if let Some(c) = self.clients.get_mut(install_id) {
                c.state = before;
            }
            return Err(e);
        }
        Ok(true)
    }

    /// Forget a client. Its token stops working immediately.
    pub fn revoke(&mut self, install_id: &str) -> Result<bool, PairingError> {
        let Some(removed) = self.clients.remove(install_id) else {
            return Ok(false);
        };
        if let Err(e) = self.save() {
            self.clients.insert(install_id.to_string(), removed);
            return Err(e);
        }
        Ok(true)
    }

    fn save(&self) -> Result<(), PairingError> {
        let file = StoreFile {
            clients: self.clients.values().cloned().collect(),
        };
        let json = serde_json::to_vec_pretty(&file).map_err(|e| PairingError::Store(e.to_string()))?;
        let dir = self.path.parent().unwrap_or(Path::new("."));
        let write = || -> std::io::Result<()> {
            use std::io::Write;
            std::fs::create_dir_all(dir)?;
            let tmp = self.path.with_extension(format!("json.{}.tmp", std::process::id()));
            let result = (|| {
                let mut f = std::fs::File::create(&tmp)?;
                f.write_all(&json)?;
                f.sync_all()?;
                drop(f);
                std::fs::rename(&tmp, &self.path)
            })();
            if result.is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
            result
        };
        write().map_err(|e| PairingError::Store(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store directory the test owns: it goes away when the test ends,
    /// whether it passed or panicked. Bind it — a temporary would be
    /// removed while the `Pairing` under test still wrote to it.
    struct Scratch(PathBuf);

    impl std::ops::Deref for Scratch {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn dir() -> Scratch {
        // The clock alone collides between parallel tests (100 ns ticks).
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!(
            "voltget-pairing-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&d).unwrap();
        Scratch(d)
    }

    fn client(install: &str) -> ClientInfo {
        ClientInfo {
            browser: BrowserKind::Brave,
            browser_version: "153".into(),
            extension_version: "3.0.0".into(),
            install_id: install.into(),
        }
    }

    const A: &str = "11111111-2222-4333-8444-555555555555";
    const B: &str = "66666666-7777-4888-9999-aaaaaaaaaaaa";

    fn origin() -> CallerOrigin {
        CallerOrigin::Chromium(voltget_browser::origin::CHROMIUM_EXTENSION_ID.into())
    }

    #[test]
    fn an_unreadable_pairing_list_is_kept_aside_and_every_browser_pairs_again() {
        let d = dir();
        std::fs::write(d.0.join("browser-clients.json"), b"{ not json").unwrap();
        let mut p = Pairing::open(&d).expect("opens rather than switching integration off");
        assert!(p.authenticate(&origin(), A, &"0".repeat(64)).is_none(), "nothing is paired");
        assert_eq!(std::fs::read(d.0.join("browser-clients.json.unreadable.bak")).unwrap(), b"{ not json");
        // And pairing works again.
        let req = p.request(origin(), client(A)).unwrap();
        assert!(p.resolve(&req.pairing_id, true));
    }

    #[test]
    fn approval_delivers_a_token_once_and_it_authenticates() {
        let d = dir();
        let mut p = Pairing::open(&d).unwrap();
        let req = p.request(origin(), client(A)).unwrap();
        assert_eq!(req.code.len(), 7);
        assert!(req.code.chars().all(|c| c == '-' || CODE_ALPHABET.contains(&(c as u8))));

        assert!(matches!(p.poll(&origin(), A, &req.pairing_id).unwrap(), PollOutcome::Pending { .. }));
        assert!(p.resolve(&req.pairing_id, true));
        let PollOutcome::Approved { token } = p.poll(&origin(), A, &req.pairing_id).unwrap() else {
            panic!("expected approval");
        };
        assert_eq!(token.len(), 64);
        assert_eq!(p.poll(&origin(), A, &req.pairing_id).unwrap(), PollOutcome::Expired, "delivered once");

        assert!(p.authenticate(&origin(), A, &token).is_some());
        // The store holds the digest, never the token.
        let stored = std::fs::read_to_string(d.join("browser-clients.json")).unwrap();
        assert!(!stored.contains(&token));
        // And it survives a reload.
        let mut reloaded = Pairing::open(&d).unwrap();
        assert!(reloaded.authenticate(&origin(), A, &token).is_some());
    }

    #[test]
    fn a_token_is_useless_with_another_install_origin_or_value() {
        let d = dir();
        let mut p = Pairing::open(&d).unwrap();
        let req = p.request(origin(), client(A)).unwrap();
        p.resolve(&req.pairing_id, true);
        let PollOutcome::Approved { token } = p.poll(&origin(), A, &req.pairing_id).unwrap() else {
            panic!()
        };
        assert!(p.authenticate(&origin(), B, &token).is_none());
        assert!(p.authenticate(&CallerOrigin::Firefox("voltget@voltget.app".into()), A, &token).is_none());
        let mut wrong = token.clone().into_bytes();
        wrong[0] = if wrong[0] == b'a' { b'b' } else { b'a' };
        assert!(p.authenticate(&origin(), A, std::str::from_utf8(&wrong).unwrap()).is_none());
    }

    #[test]
    fn only_the_requester_can_collect_and_denial_is_final() {
        let d = dir();
        let mut p = Pairing::open(&d).unwrap();
        let req = p.request(origin(), client(A)).unwrap();
        p.resolve(&req.pairing_id, true);
        // Another install guessing the id gets nothing, and does not consume it.
        assert_eq!(p.poll(&origin(), B, &req.pairing_id).unwrap(), PollOutcome::Expired);
        assert!(matches!(p.poll(&origin(), A, &req.pairing_id).unwrap(), PollOutcome::Approved { .. }));

        let req = p.request(origin(), client(B)).unwrap();
        assert!(p.resolve(&req.pairing_id, false));
        assert!(!p.resolve(&req.pairing_id, true), "a denial cannot be flipped");
        assert_eq!(p.poll(&origin(), B, &req.pairing_id).unwrap(), PollOutcome::Denied);
    }

    #[test]
    fn requests_expire_and_are_limited() {
        let short = dir();
        let mut p = Pairing::open_with_ttl(&short, Duration::from_millis(50)).unwrap();
        let req = p.request(origin(), client(A)).unwrap();
        std::thread::sleep(Duration::from_millis(80));
        assert!(!p.resolve(&req.pairing_id, true), "an expired request cannot be approved");
        assert_eq!(p.poll(&origin(), A, &req.pairing_id).unwrap(), PollOutcome::Expired);

        let many = dir();
        let mut p = Pairing::open(&many).unwrap();
        p.request(origin(), client(A)).unwrap();
        p.request(origin(), client(B)).unwrap();
        assert!(matches!(
            p.request(origin(), client("99999999-7777-4888-9999-aaaaaaaaaaaa")),
            Err(PairingError::TooManyPending)
        ));
        // Re-requesting from the same install replaces, it does not stack.
        p.request(origin(), client(A)).unwrap();
        assert_eq!(p.pending().len(), 2);
    }

    #[test]
    fn revoking_stops_the_token_immediately_and_durably() {
        let d = dir();
        let mut p = Pairing::open(&d).unwrap();
        let req = p.request(origin(), client(A)).unwrap();
        p.resolve(&req.pairing_id, true);
        let PollOutcome::Approved { token } = p.poll(&origin(), A, &req.pairing_id).unwrap() else {
            panic!()
        };
        assert!(p.revoke(A).unwrap());
        assert!(p.authenticate(&origin(), A, &token).is_none());
        assert!(Pairing::open(&d).unwrap().authenticate(&origin(), A, &token).is_none());
        assert!(!format!("{:?}", PollOutcome::Approved { token: token.clone() }).contains(&token));
    }
}
