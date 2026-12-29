// SPDX-License-Identifier: AGPL-3.0-only
//! Android: the key that seals VoltGet's secrets is wrapped by the Android
//! Keystore.
//!
//! Android has no call that seals bytes for an app the way DPAPI does. Its
//! Keystore keeps a key no program can read back, not even the app, and
//! encrypts with it on request; each request is an IPC to a system service,
//! on some devices to a separate chip. So the app makes one random 256-bit key,
//! stores it only as the Keystore's ciphertext, and unwraps it once at start
//! (`KeyVault.kt`). VoltGet then seals every secret itself, as on Linux:
//! ChaCha20-Poly1305, a random nonce for each blob, and the purpose as
//! associated data, so a blob moved to another field does not open there
//! (LEAK-D5). The store holds only ciphertext, and neither it nor the
//! wrapped key opens on another device: a Keystore key never leaves its own.
//!
//! Without a key (the Keystore refused, or the app did not hand one over)
//! nothing is sealed and the secret is not persisted, the safe failure
//! `secret` describes. The key stays in memory for the process's life, since
//! every seal needs it; another app cannot read this app's memory, and root
//! can read it whatever is done here.

use super::Purpose;
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305, NONCE_LEN};
use ring::rand::{SecureRandom, SystemRandom};
use std::io;
use std::sync::RwLock;
use zeroize::Zeroizing;

/// Begins a blob sealed here. No other system's blobs begin with it, so a
/// store carried between systems opens on neither.
const MARK: &[u8] = b"VGA1";
pub const KEY_LEN: usize = 32;

static KEY: RwLock<Option<Zeroizing<[u8; KEY_LEN]>>> = RwLock::new(None);

/// The key the app unwrapped with the Keystore. Called once, before the Core
/// starts; a key that is not 32 bytes is refused and nothing is sealed.
pub fn set_key(key: &[u8]) -> io::Result<()> {
    let key: [u8; KEY_LEN] = key.try_into().map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "the secrets key must be 32 bytes"))?;
    *KEY.write().unwrap() = Some(Zeroizing::new(key));
    Ok(())
}

fn with_key<T>(f: impl FnOnce(&[u8; KEY_LEN]) -> io::Result<T>) -> io::Result<T> {
    match KEY.read().unwrap().as_ref() {
        Some(k) => f(k),
        None => Err(io::Error::new(io::ErrorKind::Unsupported, "the Android Keystore gave no key; not persisting")),
    }
}

fn aad(purpose: Purpose) -> Vec<u8> {
    format!("voltget/{}/android-v1", purpose.name()).into_bytes()
}

fn seal_with_key(key: &[u8; KEY_LEN], purpose: Purpose, plaintext: &[u8]) -> io::Result<Vec<u8>> {
    let failed = |_| io::Error::other("the secret could not be sealed");
    let mut nonce = [0u8; NONCE_LEN];
    SystemRandom::new().fill(&mut nonce).map_err(failed)?;
    let cipher = LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, key).map_err(failed)?);
    let mut body = plaintext.to_vec();
    cipher.seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::from(aad(purpose)), &mut body).map_err(failed)?;
    let mut sealed = Vec::with_capacity(MARK.len() + NONCE_LEN + body.len());
    sealed.extend_from_slice(MARK);
    sealed.extend_from_slice(&nonce);
    sealed.extend_from_slice(&body);
    Ok(sealed)
}

fn open_with_key(key: &[u8; KEY_LEN], purpose: Purpose, sealed: &[u8]) -> io::Result<Vec<u8>> {
    let not_ours = || io::Error::new(io::ErrorKind::InvalidData, "the secret does not open");
    let rest = sealed.strip_prefix(MARK).filter(|r| r.len() >= NONCE_LEN).ok_or_else(not_ours)?;
    let (nonce, body) = rest.split_at(NONCE_LEN);
    let nonce = Nonce::try_assume_unique_for_key(nonce).map_err(|_| not_ours())?;
    let cipher = LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, key).map_err(|_| not_ours())?);
    let mut body = Zeroizing::new(body.to_vec());
    let plain = cipher.open_in_place(nonce, Aad::from(aad(purpose)), &mut body).map_err(|_| not_ours())?;
    Ok(plain.to_vec())
}

pub fn seal(purpose: Purpose, plaintext: &[u8]) -> io::Result<Vec<u8>> {
    with_key(|k| seal_with_key(k, purpose, plaintext))
}

pub fn open(purpose: Purpose, sealed: &[u8]) -> io::Result<Vec<u8>> {
    with_key(|k| open_with_key(k, purpose, sealed))
}

/// Nothing was sealed on Android before a purpose was part of every blob.
pub fn reseal(_purpose: Purpose, _sealed_hex: &mut String) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    const K: [u8; KEY_LEN] = [7; KEY_LEN];

    #[test]
    fn seals_and_opens_with_the_key_and_for_its_purpose_only() {
        for a in Purpose::ALL {
            let sealed = seal_with_key(&K, a, b"sid=abc123; theme=dark").unwrap();
            assert!(!sealed.windows(6).any(|w| w == b"abc123"), "ciphertext must not contain the value");
            for b in Purpose::ALL {
                assert_eq!(open_with_key(&K, b, &sealed).is_ok(), a == b, "sealed as {a:?}, opened as {b:?}");
            }
            assert!(open_with_key(&[8; KEY_LEN], a, &sealed).is_err(), "another device's key");
        }
    }

    #[test]
    fn a_tampered_or_cut_blob_does_not_open() {
        let sealed = seal_with_key(&K, Purpose::JobCookie, b"sid=abc123").unwrap();
        for i in 0..sealed.len() {
            let mut bad = sealed.clone();
            bad[i] ^= 1;
            assert!(open_with_key(&K, Purpose::JobCookie, &bad).is_err(), "byte {i}");
            assert!(open_with_key(&K, Purpose::JobCookie, &sealed[..i]).is_err(), "cut at {i}");
        }
    }

    #[test]
    fn a_key_of_the_wrong_length_is_refused() {
        assert!(set_key(&[1; 31]).is_err());
        assert!(set_key(&[]).is_err());
    }
}
