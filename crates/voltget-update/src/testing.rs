// SPDX-License-Identifier: AGPL-3.0-only
//! Test support: a signing key made at run time, a scripted transport, and
//! manifest builders. Built only with the `test-support` feature, never
//! into the app.
//!
//! **No private key is stored here.** A [`TestSigner`] is generated in memory
//! when a test or the QA server starts and is gone when it ends, or is read
//! from a throwaway key file outside the source ([`TestSigner::load`]).
//! It is TEST ONLY: the app accepts its public key only from a development
//! build's `VOLTGET_DEV_UPDATE_PUBKEY`, which a release build ignores.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;

use crate::manifest::Target;
use crate::verify::TrustedKey;
use crate::{Fut, NetFault, Resume, Transfer, Transport, PRODUCT};

/// A throwaway minisign key pair, in the Tauri updater's formats.
pub struct TestSigner {
    pk: minisign::PublicKey,
    sk: minisign::SecretKey,
}

impl TestSigner {
    pub fn generate() -> Self {
        let kp = minisign::KeyPair::generate_unencrypted_keypair().expect("a test key pair");
        Self { pk: kp.pk, sk: kp.sk }
    }

    /// A TEST key `release_sign keygen --no-password` made: for a trial whose
    /// installed program has the public half built in. A key with a password,
    /// as the owner's has, does not load.
    pub fn load(file: &Path) -> Self {
        let text = std::fs::read_to_string(file).expect("the test key");
        let sk = minisign::SecretKeyBox::from_string(&text).and_then(|b| b.into_secret_key(Some(String::new()))).expect("a test key has no password");
        Self { pk: minisign::PublicKey::from_secret_key(&sk).expect("its public half"), sk }
    }

    /// The public key as `tauri signer generate` prints it.
    pub fn public_b64(&self) -> String {
        let text = self.pk.to_box().expect("public key box").into_string();
        base64::engine::general_purpose::STANDARD.encode(text)
    }

    pub fn key(&self) -> TrustedKey {
        TrustedKey::from_tauri(&self.public_b64()).expect("own key parses")
    }

    /// Sign as `tauri signer sign` does: the trusted comment is a timestamp
    /// and the signed file's name.
    pub fn sign_as(&self, data: &[u8], file_name: &str) -> String {
        self.sign_with_comment(data, &format!("timestamp:1790000000\tfile:{file_name}"))
    }

    /// Sign as the release pipeline would for `version`.
    pub fn sign_release(&self, data: &[u8], version: &str) -> String {
        self.sign_as(data, &package_name(version))
    }

    pub fn sign_with_comment(&self, data: &[u8], trusted_comment: &str) -> String {
        let sig = minisign::sign(Some(&self.pk), &self.sk, data, Some(trusted_comment), Some("signature from tauri secret key"))
            .expect("signing");
        base64::engine::general_purpose::STANDARD.encode(sig.into_string())
    }
}

/// `VoltGet_1.2.3_x64-setup.exe`, the name `tauri build` gives the package.
pub fn package_name(version: &str) -> String {
    format!("{PRODUCT}_{version}_x64-setup.exe")
}

/// Bytes that look like a Windows executable to the checks here.
pub fn fake_installer(len: usize) -> Vec<u8> {
    let mut v: Vec<u8> = (0..len).map(|i| (i * 31 % 251) as u8).collect();
    if len >= 2 {
        v[0] = b'M';
        v[1] = b'Z';
    }
    v
}

/// What a test manifest says. `..Default::default()` fills in the rest.
#[derive(Clone)]
pub struct ManifestSpec<'a> {
    pub target: Target,
    pub version: &'a str,
    pub url: &'a str,
    pub mirror_url: Option<&'a str>,
    pub signature: &'a str,
    /// The package described: its size and SHA-256.
    pub package: &'a [u8],
    /// Say another size than the package's.
    pub size: Option<u64>,
    pub notes: &'a str,
    pub build_number: Option<u64>,
    /// `None`: larger than every manifest made before it.
    pub serial: Option<u64>,
}

impl Default for ManifestSpec<'_> {
    fn default() -> Self {
        Self {
            target: Target::WINDOWS_X64,
            version: "1.1.0",
            url: "",
            mirror_url: None,
            signature: "",
            package: b"MZ",
            size: None,
            notes: "",
            build_number: None,
            serial: None,
        }
    }
}

impl TestSigner {
    /// A published manifest: the envelope, signed as the release tool signs.
    pub fn manifest(&self, m: &ManifestSpec) -> Vec<u8> {
        use sha2::Digest;
        static SERIAL: AtomicUsize = AtomicUsize::new(1);
        let serial = m.serial.unwrap_or_else(|| SERIAL.fetch_add(1, Ordering::SeqCst) as u64);
        let sha256: String = sha2::Sha256::digest(m.package).iter().map(|b| format!("{b:02x}")).collect();
        let mut package = serde_json::json!({
            "format": m.target.format, "url": m.url, "signature": m.signature,
            "size": m.size.unwrap_or(m.package.len() as u64), "sha256": sha256,
        });
        if let Some(u) = m.mirror_url {
            package["mirror_url"] = u.into();
        }
        let payload = serde_json::json!({
            "schema": 1, "product": PRODUCT, "channel": "stable", "platform": m.target.platform, "arch": m.target.arch,
            "serial": serial, "version": m.version, "build": "test", "build_number": m.build_number,
            "released": "2026-10-01T12:00:00Z", "notes": m.notes, "packages": [package],
        })
        .to_string();
        let signature = self.sign_with_comment(payload.as_bytes(), &format!("component:{}\tversion:{}", m.target.component(), m.version));
        serde_json::json!({ "payload": payload, "signature": signature }).to_string().into_bytes()
    }
}

/// One scripted answer.
#[derive(Clone)]
pub enum Answer {
    Body(Vec<u8>),
    Fail(NetFault),
    /// Deliver the body up to this offset (counted from its first byte,
    /// whatever a resumed request started from), then fail.
    Cut(Vec<u8>, usize, NetFault),
    /// Wait, then answer.
    Slow(Duration, Box<Answer>),
    /// Deliver the body up to this offset, then never finish: the shape of
    /// a download VoltGet was closed in the middle of.
    Hang(Vec<u8>, usize),
}

/// A transport that answers from a script, by URL.
///
/// A URL given a version tag ([`ScriptedTransport::validator`]) sends it with
/// every download and honours a resume that names it, as a server with a
/// strong `ETag` and `If-Range` does; a resume naming another tag gets the
/// whole body again. Without one, nothing can be resumed.
#[derive(Default, Clone)]
pub struct ScriptedTransport {
    answers: Arc<Mutex<BTreeMap<String, Answer>>>,
    validators: Arc<Mutex<BTreeMap<String, String>>>,
    pub fetches: Arc<AtomicUsize>,
    pub downloads: Arc<AtomicUsize>,
    /// The offset each download asked to resume from (`None`: from the start).
    pub resumes: Arc<Mutex<Vec<Option<u64>>>>,
    /// The connection is paid for by the byte.
    pub metered: Arc<std::sync::atomic::AtomicBool>,
}

impl ScriptedTransport {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn answer(&self, url: &str, a: Answer) {
        self.answers.lock().unwrap().insert(url.to_string(), a);
    }

    /// Serve `url` with this version tag (see the type's notes).
    pub fn validator(&self, url: &str, tag: &str) {
        self.validators.lock().unwrap().insert(url.to_string(), tag.to_string());
    }

    fn get(&self, url: &str) -> Answer {
        self.answers.lock().unwrap().get(url).cloned().unwrap_or(Answer::Fail(NetFault::Status(404)))
    }
}

fn resolve(a: Answer) -> Fut<'static, Answer> {
    Box::pin(async move {
        let mut a = a;
        while let Answer::Slow(d, inner) = a {
            tokio::time::sleep(d).await;
            a = *inner;
        }
        a
    })
}

impl Transport for ScriptedTransport {
    fn unmetered(&self) -> Fut<'_, bool> {
        Box::pin(std::future::ready(!self.metered.load(Ordering::SeqCst)))
    }

    fn fetch<'a>(&'a self, url: &'a str, max_bytes: u64, timeout: Duration) -> Fut<'a, Result<Vec<u8>, NetFault>> {
        self.fetches.fetch_add(1, Ordering::SeqCst);
        let a = self.get(url);
        Box::pin(async move {
            let a = match tokio::time::timeout(timeout, resolve(a)).await {
                Ok(a) => a,
                Err(_) => return Err(NetFault::Timeout),
            };
            match a {
                Answer::Body(b) if b.len() as u64 > max_bytes => Err(NetFault::TooLarge),
                Answer::Body(b) => Ok(b),
                Answer::Fail(f) | Answer::Cut(_, _, f) => Err(f),
                Answer::Hang(..) => std::future::pending().await,
                Answer::Slow(..) => unreachable!(),
            }
        })
    }

    fn download<'a>(
        &'a self,
        url: &'a str,
        to: &'a Path,
        resume: Option<Resume>,
        max_bytes: u64,
        _idle: Duration,
        started: &'a (dyn Fn(Option<&str>, u64) + Send + Sync),
        progress: &'a (dyn Fn(u64) + Send + Sync),
    ) -> Fut<'a, Transfer> {
        self.downloads.fetch_add(1, Ordering::SeqCst);
        self.resumes.lock().unwrap().push(resume.as_ref().map(|r| r.offset));
        let a = self.get(url);
        let validator = self.validators.lock().unwrap().get(url).cloned();
        Box::pin(async move {
            let mut hang = false;
            let (body, cut, fault) = match resolve(a).await {
                Answer::Body(b) => (b, None, None),
                Answer::Cut(b, n, f) => (b, Some(n), Some(f)),
                Answer::Hang(b, n) => {
                    hang = true;
                    (b, Some(n), None)
                }
                Answer::Fail(f) => return Transfer { result: Err(f), validator: None, resumed_from: 0 },
                Answer::Slow(..) => unreachable!(),
            };
            // `If-Range`: the rest only for the same version, else everything.
            let from = match (&resume, &validator) {
                (Some(r), Some(v)) if &r.validator == v && r.offset <= body.len() as u64 => r.offset as usize,
                _ => 0,
            };
            started(validator.as_deref(), from as u64);
            let mut out = if from > 0 {
                let mut kept = std::fs::read(to).unwrap_or_default();
                kept.truncate(from);
                if kept.len() != from {
                    // The partial file is shorter than claimed: the server's
                    // bytes would land at the wrong offset.
                    return Transfer { result: Err(NetFault::Storage("partial file shorter than recorded".into())), validator, resumed_from: 0 };
                }
                kept
            } else {
                Vec::new()
            };
            let take = cut.unwrap_or(body.len()).min(body.len()).max(from);
            let mut failed = None;
            for chunk in body[from..take].chunks(16 * 1024) {
                if (out.len() + chunk.len()) as u64 > max_bytes {
                    failed = Some(NetFault::TooLarge);
                    break;
                }
                out.extend_from_slice(chunk);
                progress(out.len() as u64);
                tokio::task::yield_now().await;
            }
            if let Err(e) = std::fs::write(to, &out) {
                return Transfer { result: Err(NetFault::from_io(&e)), validator, resumed_from: from as u64 };
            }
            if hang {
                std::future::pending::<()>().await;
            }
            let result = match failed.or(fault) {
                Some(f) => Err(f),
                None => Ok(out.len() as u64),
            };
            Transfer { result, validator, resumed_from: from as u64 }
        })
    }
}
