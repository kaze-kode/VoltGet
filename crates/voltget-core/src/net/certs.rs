// SPDX-License-Identifier: AGPL-3.0-only
//! Certificate verification: webpki, then Windows (ENG-051).
//!
//! Every server certificate is checked by webpki against the roots the
//! process trusts (the Windows store, as before), and by the Windows
//! certificate chain engine (`rustls-platform-verifier`). Windows adds what
//! webpki cannot do: it fetches a missing intermediate from the certificate's
//! AIA address, and it checks revocation (OCSP, CRL, a stapled response).
//!
//! # The rules
//!
//! * A certificate webpki rejects for anything but an unknown issuer
//!   (expired, wrong name, bad signature, wrong purpose) fails at once.
//! * Whatever Windows rejects fails: revoked, untrusted (a root in the
//!   Disallowed store), expired, wrong name. A certificate error is never
//!   retried ([`crate::Error::Certificate`]).
//! * Revocation that cannot be established (the responder is offline, the
//!   CRL cannot be fetched) is accepted: the owner's conditional soft-fail,
//!   which is what the Windows SSL policy flag
//!   `CERT_CHAIN_POLICY_IGNORE_ALL_REV_UNKNOWN_FLAGS` does.
//! * **No hidden stall.** Windows fetches synchronously, with up to 10 s per
//!   address. The check therefore runs on a thread of its own and the
//!   handshake waits for it at most [`REVOCATION_BUDGET`] when webpki has
//!   accepted the certificate. Past that, revocation is "not established in
//!   time" and the connection goes ahead; the check carries on, so Windows'
//!   cache is warm for the next connection, and its answer is remembered for
//!   [`VERDICT_TTL`]: a certificate found revoked meanwhile is refused from
//!   then on.
//! * When webpki does not know the issuer (a server that sends its leaf
//!   alone), the handshake waits up to [`AIA_BUDGET`] for Windows to fetch
//!   the intermediate: without it the connection would fail anyway.
//!
//! The same verifier serves HTTP/1.1, HTTP/2, HTTP/3 (QUIC takes this
//! `ClientConfig`) and FTPS.
//!
//! # Linux
//!
//! The code path is the same, and what it adds is not. The roots are the
//! system's (`rustls-native-certs`: `SSL_CERT_FILE`/`SSL_CERT_DIR` when
//! set, else the OpenSSL locations such as `/etc/ssl/certs`), and
//! `rustls-platform-verifier` on Linux is webpki again over those same
//! roots. So a certificate is checked for its chain to a system root, its
//! signatures, its validity period and its name, twice, and there is **no
//! revocation check (OCSP, CRL, stapled response) and no AIA completion**: a
//! revoked certificate that is otherwise valid is accepted, and a server that
//! leaves out its intermediate is refused (`UnknownIssuer`). The rules above
//! about Windows' answers do not arise; the "system certificate verifier" in
//! the error text and the logs is that second webpki.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, SignatureScheme};
use sha2::{Digest, Sha256};

use crate::{Error, Result};

/// The longest a handshake waits for Windows when webpki has accepted the
/// certificate. Sized to the owner's limit of 200 ms p95 on the first
/// connection's first byte: the wait can add no more than this.
pub const REVOCATION_BUDGET: Duration = Duration::from_millis(150);

/// The longest a handshake waits for Windows to find a missing intermediate.
pub const AIA_BUDGET: Duration = Duration::from_secs(5);

/// How long Windows' answer for one certificate and name is kept.
pub const VERDICT_TTL: Duration = Duration::from_secs(10 * 60);

/// Certificates whose answers are kept at once; the map starts over when full.
const MAX_VERDICTS: usize = 4096;

/// What the second verifier is called in error text and logs: Windows'
/// chain engine, or elsewhere the platform verifier (on Linux webpki over
/// the system roots; the module docs).
#[cfg(windows)]
const VERIFIER: &str = "Windows certificate verifier";
#[cfg(not(windows))]
const VERIFIER: &str = "system certificate verifier";
/// Who refused or could not judge, in the logs.
#[cfg(windows)]
const CHECKER: &str = "Windows";
#[cfg(not(windows))]
const CHECKER: &str = "the system certificate verifier";

/// webpki and Windows, as above.
#[derive(Debug)]
pub struct Checked {
    webpki: Arc<WebPkiServerVerifier>,
    windows: Arc<rustls_platform_verifier::Verifier>,
}

impl Checked {
    /// A verifier over `roots` (webpki) and the Windows engine, which also
    /// trusts the test-only anchors when the build has them.
    pub fn new(roots: rustls::RootCertStore) -> Result<Self> {
        let webpki = WebPkiServerVerifier::builder(Arc::new(roots))
            .build()
            .map_err(|e| Error::Tls(format!("certificate verifier: {e}")))?;
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        // Android's system verifier takes no extra anchors (rustls-platform-verifier has no
        // `new_with_extra_roots` there): a test build for Android trusts the system's roots only.
        #[cfg(all(feature = "test-trust-roots", not(target_os = "android")))]
        let windows = {
            let extra: Vec<CertificateDer<'static>> = crate::net::tls::test_roots::all().into_iter().map(CertificateDer::from).collect();
            if extra.is_empty() {
                rustls_platform_verifier::Verifier::new(provider)
            } else {
                rustls_platform_verifier::Verifier::new_with_extra_roots(extra, provider)
            }
        };
        #[cfg(not(all(feature = "test-trust-roots", not(target_os = "android"))))]
        let windows = rustls_platform_verifier::Verifier::new(provider);
        let windows = windows.map_err(|e| Error::Tls(format!("{VERIFIER}: {e}")))?;
        Ok(Self { webpki, windows: Arc::new(windows) })
    }
}

/// Windows' answer for one certificate and name.
type Verdict = std::result::Result<(), rustls::Error>;
type Key = ([u8; 32], String);

/// One Windows check, possibly still running: its answer, once there is one.
struct Slot {
    answer: Mutex<Option<Verdict>>,
    done: Condvar,
}

impl Slot {
    fn wait(&self, budget: Duration) -> Option<Verdict> {
        let guard = self.answer.lock().unwrap();
        let (guard, _) = self.done.wait_timeout_while(guard, budget, |a| a.is_none()).unwrap();
        guard.clone()
    }
}

#[derive(Default)]
struct Verdicts {
    done: HashMap<Key, (Verdict, Instant)>,
    running: HashMap<Key, Arc<Slot>>,
}

fn verdicts() -> &'static Mutex<Verdicts> {
    static V: OnceLock<Mutex<Verdicts>> = OnceLock::new();
    V.get_or_init(Default::default)
}

static WINDOWS_CHECKS: AtomicU64 = AtomicU64::new(0);
static NOT_IN_TIME: AtomicU64 = AtomicU64::new(0);

/// Windows checks started, and handshakes that went ahead before Windows had
/// answered (revocation not established in time), for this process. Tests
/// and diagnostics.
pub fn counters() -> (u64, u64) {
    (WINDOWS_CHECKS.load(Ordering::Relaxed), NOT_IN_TIME.load(Ordering::Relaxed))
}

/// Forget every kept answer (tests).
#[doc(hidden)]
pub fn forget_verdicts() {
    verdicts().lock().unwrap().done.clear();
}

/// Windows' answer for `key`, if it is kept and fresh, or the slot of the
/// check that will give it: a running one, or a new one started here.
fn answer_or_slot(key: &Key, start: impl FnOnce() -> Box<dyn FnOnce() -> Verdict + Send>) -> std::result::Result<Verdict, Arc<Slot>> {
    let mut v = verdicts().lock().unwrap();
    if let Some((verdict, at)) = v.done.get(key) {
        if at.elapsed() < VERDICT_TTL {
            return Ok(verdict.clone());
        }
    }
    if let Some(slot) = v.running.get(key) {
        return Err(slot.clone());
    }
    let slot = Arc::new(Slot { answer: Mutex::new(None), done: Condvar::new() });
    v.running.insert(key.clone(), slot.clone());
    drop(v);
    WINDOWS_CHECKS.fetch_add(1, Ordering::Relaxed);
    let (check, owned, s) = (start(), key.clone(), slot.clone());
    let spawned = std::thread::Builder::new().name("voltget-cert-check".into()).spawn(move || {
        let verdict = check();
        let mut v = verdicts().lock().unwrap();
        v.running.remove(&owned);
        if v.done.len() >= MAX_VERDICTS {
            v.done.clear();
        }
        v.done.insert(owned, (verdict.clone(), Instant::now()));
        drop(v);
        *s.answer.lock().unwrap() = Some(verdict);
        s.done.notify_all();
    });
    if spawned.is_err() {
        // No thread to be had: the check is not made, as for an answer that
        // did not come in time.
        verdicts().lock().unwrap().running.remove(key);
    }
    Err(slot)
}

/// Whether Windows' answer is one to act on: a verdict about the
/// certificate, not a failure of the machinery that gives verdicts.
fn about_the_certificate(e: &rustls::Error) -> bool {
    matches!(e, rustls::Error::InvalidCertificate(_))
}

impl ServerCertVerifier for Checked {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        let webpki = self.webpki.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now);
        let budget = match &webpki {
            Ok(_) => REVOCATION_BUDGET,
            Err(rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer)) => AIA_BUDGET,
            Err(e) => return Err(e.clone()),
        };
        let key: Key = (Sha256::digest(end_entity.as_ref()).into(), server_name.to_str().into_owned());
        let start = || {
            let windows = self.windows.clone();
            let (leaf, chain) = (end_entity.clone().into_owned(), intermediates.iter().map(|c| c.clone().into_owned()).collect::<Vec<_>>());
            let (name, ocsp) = (server_name.to_owned(), ocsp_response.to_vec());
            Box::new(move || windows.verify_server_cert(&leaf, &chain, &name, &ocsp, now).map(|_| ())) as Box<dyn FnOnce() -> Verdict + Send>
        };
        let answer = match answer_or_slot(&key, start) {
            Ok(kept) => Some(kept),
            Err(slot) => slot.wait(budget),
        };
        match answer {
            Some(Ok(())) => Ok(ServerCertVerified::assertion()),
            // Windows found no way to the issuer either: webpki's reason is
            // the clearer one.
            Some(Err(rustls::Error::InvalidCertificate(CertificateError::Other(_)))) if webpki.is_err() => webpki,
            Some(Err(e)) if about_the_certificate(&e) => {
                tracing::warn!(reason = %e, "the certificate was refused by {CHECKER}");
                Err(e)
            }
            // Windows could not judge (its engine failed): webpki's answer
            // stands.
            Some(Err(e)) => {
                tracing::info!(error = %e, "{CHECKER} could not check the certificate; webpki's verdict stands");
                webpki
            }
            None => {
                NOT_IN_TIME.fetch_add(1, Ordering::Relaxed);
                if webpki.is_ok() {
                    tracing::debug!(budget_ms = budget.as_millis() as u64, "revocation not established in time; going ahead, the check carries on");
                }
                webpki
            }
        }
    }

    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.webpki.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.webpki.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.webpki.supported_verify_schemes()
    }
}

/// The certificate failure inside a TLS handshake error, as the engine's
/// error: [`Error::Certificate`] (never retried) when the certificate was
/// refused, [`Error::Tls`] otherwise.
pub fn handshake_error(e: std::io::Error) -> Error {
    let refused = e.get_ref().and_then(|inner| inner.downcast_ref::<rustls::Error>()).and_then(|r| match r {
        rustls::Error::InvalidCertificate(c) => Some(describe(c)),
        _ => None,
    });
    match refused {
        Some(why) => Error::Certificate(why),
        None => Error::Tls(e.to_string()),
    }
}

/// A certificate failure in words a person can act on.
pub fn describe(e: &CertificateError) -> String {
    match e {
        CertificateError::Expired | CertificateError::ExpiredContext { .. } => "the server's certificate has expired".into(),
        CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => "the server's certificate is not valid yet".into(),
        CertificateError::Revoked => "the server's certificate has been revoked".into(),
        CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. } => {
            "the server's certificate is for another name".into()
        }
        CertificateError::UnknownIssuer => "the server's certificate is not issued by an authority this computer trusts".into(),
        CertificateError::BadSignature => "the server's certificate has a bad signature".into(),
        CertificateError::InvalidPurpose | CertificateError::InvalidPurposeContext { .. } => {
            "the server's certificate is not for a web server".into()
        }
        other => format!("the server's certificate was refused ({other:?})"),
    }
}
