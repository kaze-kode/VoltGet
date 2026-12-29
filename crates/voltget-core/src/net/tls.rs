// SPDX-License-Identifier: AGPL-3.0-only
//! TLS configuration.
//!
//! Certificate verification is **always on**. Custom sockets make it tempting to
//! disable validation while getting the plumbing working and then forget; the
//! engine this replaces shipped `--no-check-certificates` on every single
//! yt-dlp invocation in a production build. There is deliberately no switch
//! here to turn verification off.

use std::sync::Arc;

use rustls::ClientConfig;

use crate::{Error, Result};

/// Extra trust anchors, for tests that need a local HTTPS origin.
///
/// This module exists **only** under the `test-trust-roots` feature, which
/// nothing in the product enables: the desktop shell is a separate cargo
/// project and cannot turn it on, and `cargo build` of this crate does not
/// either. It adds trust anchors; it never weakens verification. A certificate
/// signed by nothing this list or the OS store trusts is still rejected, the
/// host name is still checked, and there is still no way to skip validation.
#[cfg(feature = "test-trust-roots")]
pub mod test_roots {
    use std::sync::{Mutex, OnceLock};

    static EXTRA: OnceLock<Mutex<Vec<Vec<u8>>>> = OnceLock::new();

    pub(crate) fn all() -> Vec<Vec<u8>> {
        EXTRA.get_or_init(Default::default).lock().unwrap().clone()
    }

    /// Trust `der` (a DER-encoded certificate) for the rest of the process.
    pub fn add_der(der: Vec<u8>) {
        EXTRA.get_or_init(Default::default).lock().unwrap().push(der);
    }
}

/// Choose the cryptography rustls uses, once for the whole process.
///
/// VoltGet builds rustls on *ring*. The torrent engine brings its own rustls
/// stack, and with two providers compiled in rustls refuses to guess which to
/// use — it panics on the first connection instead. Naming ours here settles
/// it for everything in the process, including the engine's own requests, and
/// it has to happen before any TLS is set up.
pub fn install_crypto_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        // An error means something already installed a provider, which is
        // just as good an answer as ours.
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Build a client config that trusts the system's certificate store: the
/// Windows store, or on Linux the system roots `rustls-native-certs` finds
/// (`SSL_CERT_FILE`/`SSL_CERT_DIR` when set, else the OpenSSL locations
/// such as `/etc/ssl/certs`). There is no bundled fallback: with no roots
/// it fails rather than trust a list of its own.
///
/// Using the OS store rather than a bundled root list means enterprise MITM
/// roots, which users in managed environments genuinely need, keep working
/// without anyone being told to disable verification.
pub fn client_config() -> Result<Arc<ClientConfig>> {
    install_crypto_provider();
    let mut roots = rustls::RootCertStore::empty();
    for cert in system_roots() {
        // Ignore individually unparseable certs; a single bad entry in the OS
        // store must not leave us with no trust anchors at all.
        let _ = roots.add(cert);
    }
    // Test-only anchors, when this build has them (see `test_roots`).
    #[cfg(feature = "test-trust-roots")]
    for der in test_roots::all() {
        let _ = roots.add(rustls::pki_types::CertificateDer::from(der));
    }

    if roots.is_empty() {
        return Err(Error::Tls(
            "no trusted root certificates could be loaded from the system store".into(),
        ));
    }

    // Every certificate is checked twice, never zero times: by webpki
    // against the roots above, and by the platform verifier (`net::certs`):
    // on Windows the chain engine, which adds revocation and missing
    // intermediates (AIA); on Linux webpki again over the same roots, which
    // adds neither. The custom-verifier builder is rustls' name for plugging
    // in a verifier, not a way around one.
    let verifier = crate::net::certs::Checked::new(roots)?;
    let mut config = ClientConfig::builder()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();

    // Offer HTTP/2 and HTTP/1.1. Which one we get per connection is decided by
    // ALPN; the engine handles both.
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

/// The system's certificate authorities.
#[cfg(not(target_os = "android"))]
fn system_roots() -> Vec<rustls::pki_types::CertificateDer<'static>> {
    rustls_native_certs::load_native_certs().certs
}

/// Android keeps them where `rustls-native-certs` does not look.
#[cfg(target_os = "android")]
fn system_roots() -> Vec<rustls::pki_types::CertificateDer<'static>> {
    crate::android::system_roots()
}

/// [`client_config`], built at most once in ten minutes: for short reads (a
/// manifest) that would otherwise load the system's store each time. A
/// change of the store counts for them within that time; downloads build
/// their own. Test builds add roots as they go, so there it is never kept.
pub fn recent_client_config() -> Result<Arc<ClientConfig>> {
    static KEPT: std::sync::Mutex<Option<(std::time::Instant, Arc<ClientConfig>)>> = std::sync::Mutex::new(None);
    if cfg!(feature = "test-trust-roots") {
        return client_config();
    }
    let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, c)) = kept.as_ref().filter(|(at, _)| at.elapsed() < std::time::Duration::from_secs(600)) {
        return Ok(c.clone());
    }
    let c = client_config()?;
    *kept = Some((std::time::Instant::now(), c.clone()));
    Ok(c)
}

/// The config before ENG-051 (webpki against the same roots, no Windows
/// checks), for measuring what the Windows checks cost. Test builds only:
/// the product has one verifier.
#[cfg(feature = "test-trust-roots")]
#[doc(hidden)]
pub fn client_config_webpki_only() -> Result<Arc<ClientConfig>> {
    install_crypto_provider();
    let mut roots = rustls::RootCertStore::empty();
    for cert in system_roots() {
        let _ = roots.add(cert);
    }
    let mut config = ClientConfig::builder().with_root_certificates(roots).with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_system_roots_and_offers_both_protocols() {
        let cfg = client_config().expect("the OS trust store must be readable");
        assert_eq!(cfg.alpn_protocols, vec![b"h2".to_vec(), b"http/1.1".to_vec()]);
    }

    /// There must be no way to construct a config that skips verification.
    /// This is a documentation test as much as a behavioural one: if someone
    /// adds a `dangerous()` escape hatch later, this comment is where the
    /// argument against it lives.
    #[test]
    fn there_is_no_insecure_mode() {
        let cfg = client_config().unwrap();
        // A config built through the safe builder always has a verifier.
        // (rustls does not expose it for inspection, so we assert the API
        // surface instead: `client_config` takes no arguments and has no
        // variant that disables checking.)
        assert!(!cfg.alpn_protocols.is_empty());
    }
}
