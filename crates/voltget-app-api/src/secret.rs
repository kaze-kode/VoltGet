// SPDX-License-Identifier: AGPL-3.0-only
//! Protection for secrets the job store has to keep across restarts.
//!
//! A browser cookie that authorises a download is as sensitive as a password
//! for that site. The job store is a plain JSON file, so cookies are sealed
//! with Windows DPAPI before they are written: the ciphertext can only be
//! opened by the same Windows user on the same machine, and a copied state
//! file, a backup, or another account reading the profile gets nothing usable.
//!
//! Every secret is sealed for one [`Purpose`], with that purpose's own DPAPI
//! entropy, and opens only for it (LEAK-D5): a blob moved from one field of a
//! store to another — in an edited backup, say — does not open there. The
//! entropy is not a secret; another program running as the same user can
//! still open these blobs, as DPAPI allows.
//!
//! Before V1.0 every purpose sealed with one entropy, and VoltGet 0.x stores
//! hold such blobs. They are still read — under the purpose of whatever field
//! they are found in, since they name none — and sealed again for it: the
//! settings' secrets when the Core starts ([`reseal`]), a download's the next
//! time its record is written. VoltGet never writes one.
//!
//! Linux has no DPAPI. There the secrets' key is kept by the desktop's Secret
//! Service and VoltGet seals with it itself: see `secret_linux.rs`. On Android
//! the key is wrapped by the Android Keystore and the app hands it over at
//! start: see `secret_android.rs`.
//!
//! Where no such facility exists the secret is simply not persisted — a
//! restart then resumes without the cookie, and an authenticated download
//! reports that it needs the browser session again. That is the safe failure.

/// What a sealed secret is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// A download's browser cookie.
    JobCookie,
    /// A download's login, authorization and headers, and its mirrors' logins.
    JobLogin,
    /// A torrent's tracker and web-seed addresses that carry a secret.
    TorrentAddresses,
    /// A saved site login's password.
    SiteLogin,
    ProxyPassword,
    DebridToken,
    /// A cloud destination's credentials.
    CloudCredentials,
    /// A cloud upload's resumable session.
    CloudUploadSession,
    /// An RSS feed address that carries a passkey.
    FeedAddress,
    /// The marker that says this Windows account made a backup.
    BackupOwner,
}

impl Purpose {
    #[cfg(test)]
    pub const ALL: [Purpose; 10] = [
        Purpose::JobCookie,
        Purpose::JobLogin,
        Purpose::TorrentAddresses,
        Purpose::SiteLogin,
        Purpose::ProxyPassword,
        Purpose::DebridToken,
        Purpose::CloudCredentials,
        Purpose::CloudUploadSession,
        Purpose::FeedAddress,
        Purpose::BackupOwner,
    ];

    #[cfg_attr(not(any(windows, target_os = "linux", target_os = "android")), allow(dead_code))]
    fn name(self) -> &'static str {
        match self {
            Purpose::JobCookie => "job-cookie",
            Purpose::JobLogin => "job-login",
            Purpose::TorrentAddresses => "torrent-addresses",
            Purpose::SiteLogin => "site-login",
            Purpose::ProxyPassword => "proxy-password",
            Purpose::DebridToken => "debrid-token",
            Purpose::CloudCredentials => "cloud-credentials",
            Purpose::CloudUploadSession => "cloud-upload-session",
            Purpose::FeedAddress => "feed-address",
            Purpose::BackupOwner => "backup-owner",
        }
    }
}

/// What seals a secret on this system, for a message that names it.
pub const STORE: &str = if cfg!(windows) {
    "Windows' secret store"
} else if cfg!(target_os = "android") {
    "the Android Keystore"
} else {
    "the system keyring (Secret Service)"
};

#[cfg(target_os = "android")]
#[path = "secret_android.rs"]
mod android;
#[cfg(target_os = "android")]
pub use android::{open, reseal, seal, set_key};

#[cfg(target_os = "linux")]
#[path = "secret_linux.rs"]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{open, reseal, seal};

/// Mixed into DPAPI for `purpose`.
#[cfg(windows)]
fn entropy(purpose: Purpose) -> Vec<u8> {
    format!("voltget/{}/v2", purpose.name()).into_bytes()
}

/// What every purpose sealed with before V1.0. Read, never written.
#[cfg(windows)]
const LEGACY: &[u8] = b"voltget-app-api/job-cookie/v1";

/// Begins a blob sealed for a purpose. A DPAPI blob begins with its version,
/// 1 as four little-endian bytes, so the two are never taken for each other.
#[cfg(windows)]
const MARK: &[u8] = b"VG2\0";

#[cfg(windows)]
pub fn seal(purpose: Purpose, plaintext: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut sealed = MARK.to_vec();
    sealed.extend(seal_with(plaintext, &entropy(purpose))?);
    Ok(sealed)
}

/// Open a blob sealed for `purpose` — or one sealed before V1.0, which names
/// no purpose (see the module docs).
#[cfg(windows)]
pub fn open(purpose: Purpose, sealed: &[u8]) -> std::io::Result<Vec<u8>> {
    match sealed.strip_prefix(MARK) {
        Some(blob) => open_with(blob, &entropy(purpose)),
        None => open_with(sealed, LEGACY),
    }
}

/// A secret (hex) sealed before V1.0, sealed again for `purpose`. `false`,
/// and left as it is, when it is already sealed for a purpose or cannot be
/// opened here.
#[cfg(windows)]
pub fn reseal(purpose: Purpose, sealed_hex: &mut String) -> bool {
    let Ok(blob) = hex::decode(sealed_hex.as_bytes()) else { return false };
    if blob.starts_with(MARK) {
        return false;
    }
    let Ok(plain) = open_with(&blob, LEGACY) else { return false };
    match seal(purpose, &plain) {
        Ok(fresh) => {
            *sealed_hex = hex::encode(fresh);
            true
        }
        Err(_) => false,
    }
}

#[cfg(windows)]
fn seal_with(plaintext: &[u8], entropy: &[u8]) -> std::io::Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    let input = CRYPT_INTEGER_BLOB {
        cbData: plaintext.len() as u32,
        pbData: plaintext.as_ptr() as *mut u8,
    };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: entropy.len() as u32,
        pbData: entropy.as_ptr() as *mut u8,
    };
    let mut out = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    // SAFETY: input and entropy point at live buffers for the call; out is
    // allocated by DPAPI, copied, then released with LocalFree.
    unsafe {
        if CryptProtectData(
            &input,
            std::ptr::null(),
            &entropy,
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        ) == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let sealed = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        LocalFree(out.pbData as _);
        Ok(sealed)
    }
}

#[cfg(windows)]
fn open_with(sealed: &[u8], entropy: &[u8]) -> std::io::Result<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    let input = CRYPT_INTEGER_BLOB {
        cbData: sealed.len() as u32,
        pbData: sealed.as_ptr() as *mut u8,
    };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: entropy.len() as u32,
        pbData: entropy.as_ptr() as *mut u8,
    };
    let mut out = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    // SAFETY: as in `seal`.
    unsafe {
        if CryptUnprotectData(
            &input,
            std::ptr::null_mut(),
            &entropy,
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out,
        ) == 0
        {
            return Err(std::io::Error::last_os_error());
        }
        let plain = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        LocalFree(out.pbData as _);
        Ok(plain)
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
pub fn seal(_purpose: Purpose, _plaintext: &[u8]) -> std::io::Result<Vec<u8>> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "no OS secret protection available; not persisting",
    ))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
pub fn open(_purpose: Purpose, _sealed: &[u8]) -> std::io::Result<Vec<u8>> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "no OS secret protection available"))
}

#[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
pub fn reseal(_purpose: Purpose, _sealed_hex: &mut String) -> bool {
    false
}

/// A blob as VoltGet sealed it before V1.0, for tests of what reads one.
#[cfg(all(test, windows))]
pub(crate) fn seal_legacy(plaintext: &[u8]) -> Vec<u8> {
    seal_with(plaintext, LEGACY).unwrap()
}

/// What a VoltGet before V1.0 opens a blob with, for tests of what it gets back.
#[cfg(all(test, windows))]
pub(crate) fn open_legacy(sealed: &[u8]) -> std::io::Result<Vec<u8>> {
    open_with(sealed, LEGACY)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn seals_and_opens_for_the_same_user() {
        for p in Purpose::ALL {
            let sealed = seal(p, b"sid=abc123; theme=dark").unwrap();
            assert!(!sealed.windows(6).any(|w| w == b"abc123"), "ciphertext must not contain the value");
            assert_eq!(open(p, &sealed).unwrap(), b"sid=abc123; theme=dark", "{p:?}");
        }
    }

    #[test]
    fn a_tampered_blob_does_not_open() {
        let mut sealed = seal(Purpose::JobCookie, b"sid=abc123").unwrap();
        let last = sealed.len() - 1;
        sealed[last] ^= 0xff;
        assert!(open(Purpose::JobCookie, &sealed).is_err());
    }

    /// LEAK-D5: before, every purpose sealed with one entropy, so a blob
    /// moved to another field opened there as that field's secret.
    #[test]
    fn a_blob_sealed_for_one_purpose_never_opens_as_another() {
        for a in Purpose::ALL {
            let sealed = seal(a, b"for one purpose only").unwrap();
            for b in Purpose::ALL.into_iter().filter(|b| *b != a) {
                assert!(open(b, &sealed).is_err(), "sealed as {a:?}, opened as {b:?}");
            }
        }
    }

    /// A store from before V1.0 still opens, and its secret is sealed again
    /// for the purpose of the field it is in — and then only for that one.
    #[test]
    fn a_secret_sealed_before_v1_is_read_and_sealed_again_for_its_purpose() {
        let legacy = seal_legacy(b"hunter2");
        assert_eq!(open(Purpose::ProxyPassword, &legacy).unwrap(), b"hunter2");
        let mut stored = hex::encode(&legacy);
        assert!(reseal(Purpose::ProxyPassword, &mut stored), "sealed again");
        let fresh = hex::decode(&stored).unwrap();
        assert_eq!(open(Purpose::ProxyPassword, &fresh).unwrap(), b"hunter2");
        assert!(open(Purpose::DebridToken, &fresh).is_err());
        assert!(!reseal(Purpose::ProxyPassword, &mut stored), "only once");
        let mut garbage = "not hex".to_string();
        assert!(!reseal(Purpose::ProxyPassword, &mut garbage));
        assert_eq!(garbage, "not hex", "what cannot be opened is left as it is");
    }
}
