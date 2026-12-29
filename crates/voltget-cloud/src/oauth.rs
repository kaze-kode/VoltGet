// SPDX-License-Identifier: AGPL-3.0-only
//! Signing in to a provider the way it publishes for desktop apps, with no
//! listener on this computer and no password ever typed into VoltGet:
//!
//! * **Device authorization** (RFC 8628) for Google Drive and OneDrive: the
//!   user opens the provider's own page in their browser, enters a short
//!   code, and approves; VoltGet polls for the result.
//! * **Authorization code with PKCE** (RFC 7636) for Dropbox, which has no
//!   device flow: the user approves on Dropbox's page, which shows a code to
//!   paste back. No redirect, so no local listener.
//! * **Authorization code through a token service** for Box and pCloud,
//!   whose code exchange needs the app's client secret: a desktop program
//!   cannot keep one confidential, so the build names a token service (run
//!   by whoever ships the build) that adds it. The user approves on the
//!   provider's page; pCloud then shows the code to paste back, Box sends the
//!   browser to the token service's page, which shows it. Either way the
//!   pasted text carries the sign-in's `state`, checked before the code is
//!   used, and no listener runs on this computer.
//! * **Refresh** keeps the access token current; a refresh the provider
//!   refuses (`invalid_grant`) means the user must connect again.
//!
//! What comes back is [`Credentials::OAuth`], which the Core seals.

use base64::Engine as _;
use rand::RngCore;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::http::{CloudRequest, CloudTransport, Method};
use crate::{redact, unix_now, CloudError, Credentials, OAuthClient};

/// Where a provider's sign-in lives. Defaults are the providers' own;
/// tests point them at the fake ones (`testing`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthEndpoints {
    pub device: Option<String>,
    pub authorize: Option<String>,
    pub token: String,
    pub scope: String,
    /// Where a grant is given back (RFC 7009), when the provider offers it
    /// to a desktop app.
    pub revoke: Option<String>,
}

impl OAuthEndpoints {
    pub fn google() -> Self {
        Self {
            device: Some("https://oauth2.googleapis.com/device/code".into()),
            authorize: None,
            token: "https://oauth2.googleapis.com/token".into(),
            // Only files VoltGet itself creates: never the rest of the Drive.
            scope: "https://www.googleapis.com/auth/drive.file".into(),
            revoke: Some("https://oauth2.googleapis.com/revoke".into()),
        }
    }

    pub fn microsoft() -> Self {
        Self {
            device: Some("https://login.microsoftonline.com/common/oauth2/v2.0/devicecode".into()),
            authorize: None,
            token: "https://login.microsoftonline.com/common/oauth2/v2.0/token".into(),
            scope: "Files.ReadWrite offline_access".into(),
            // No revocation call for a public client: the user removes the
            // app at their Microsoft account (`ProviderKind::on_remove`).
            revoke: None,
        }
    }

    /// Box. `token` is the build's token service (empty: none, and Box
    /// cannot be connected).
    pub fn box_com() -> Self {
        Self { device: None, authorize: Some("https://account.box.com/api/oauth2/authorize".into()), token: String::new(), scope: String::new(), revoke: None }
    }

    /// pCloud. `token` is the build's token service, as Box's.
    pub fn pcloud() -> Self {
        Self { device: None, authorize: Some("https://my.pcloud.com/oauth2/authorize".into()), token: String::new(), scope: String::new(), revoke: None }
    }

    pub fn dropbox() -> Self {
        Self {
            device: None,
            authorize: Some("https://www.dropbox.com/oauth2/authorize".into()),
            token: "https://api.dropboxapi.com/oauth2/token".into(),
            scope: String::new(),
            // Dropbox revokes with the access token at its API instead
            // (`account::revoke`).
            revoke: None,
        }
    }
}

/// A device sign-in under way: what to show the user. `device_code` is the
/// poll's secret and is never shown or logged.
#[derive(Clone, PartialEq, Eq)]
pub struct DeviceSignIn {
    pub user_code: String,
    pub verification_uri: String,
    pub device_code: String,
    pub interval_secs: u64,
    pub expires_unix: u64,
}

impl std::fmt::Debug for DeviceSignIn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceSignIn").field("user_code", &self.user_code).field("verification_uri", &self.verification_uri).finish_non_exhaustive()
    }
}

/// What a poll of a device sign-in found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DevicePoll {
    /// Not approved yet: poll again after the interval.
    Pending,
    /// Poll less often: add five seconds to the interval (RFC 8628 §3.5).
    SlowDown,
    Approved(Credentials),
    Denied,
    Expired,
}

#[derive(Deserialize)]
struct TokenAnswer {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct DeviceAnswer {
    device_code: String,
    user_code: String,
    #[serde(alias = "verification_url")]
    verification_uri: String,
    expires_in: u64,
    interval: Option<u64>,
}

fn not_set_up(e: &OAuthEndpoints) -> CloudError {
    CloudError::NotConfigured(format!("this provider has no {} sign-in", if e.device.is_some() { "device" } else { "code" }))
}

/// Start a device sign-in.
pub async fn device_start(t: &dyn CloudTransport, e: &OAuthEndpoints, client: &OAuthClient) -> Result<DeviceSignIn, CloudError> {
    let url = e.device.as_deref().ok_or_else(|| not_set_up(e))?;
    let r = t.send(CloudRequest::new(Method::Post, url).form(&[("client_id", &client.client_id), ("scope", &e.scope)])).await?;
    if !r.ok() {
        return Err(match r.status {
            400 | 401 => CloudError::NotConfigured("the provider does not accept this app registration".into()),
            s if s >= 500 => CloudError::Temporary(format!("sign-in: the provider answered {s}")),
            s => CloudError::Permanent(format!("sign-in: the provider answered {s}: {}", r.text())),
        });
    }
    let a: DeviceAnswer = r.json("the device sign-in")?;
    Ok(DeviceSignIn {
        user_code: a.user_code,
        verification_uri: a.verification_uri,
        device_code: a.device_code,
        interval_secs: a.interval.unwrap_or(5).clamp(1, 60),
        expires_unix: unix_now() + a.expires_in.min(3600),
    })
}

/// Ask once whether the user approved.
pub async fn device_poll(t: &dyn CloudTransport, e: &OAuthEndpoints, client: &OAuthClient, s: &DeviceSignIn) -> Result<DevicePoll, CloudError> {
    if unix_now() > s.expires_unix {
        return Ok(DevicePoll::Expired);
    }
    let mut form = vec![("grant_type", "urn:ietf:params:oauth:grant-type:device_code"), ("client_id", client.client_id.as_str()), ("device_code", s.device_code.as_str())];
    if let Some(secret) = &client.client_secret {
        form.push(("client_secret", secret.as_str()));
    }
    let r = t.send(CloudRequest::new(Method::Post, &e.token).form(&form)).await?;
    let a: TokenAnswer = r.json("the sign-in poll")?;
    if r.ok() {
        return tokens(a, client.clone()).map(DevicePoll::Approved);
    }
    Ok(match a.error.as_deref() {
        Some("authorization_pending") => DevicePoll::Pending,
        Some("slow_down") => DevicePoll::SlowDown,
        Some("access_denied" | "authorization_declined") => DevicePoll::Denied,
        Some("expired_token" | "code_expired") => DevicePoll::Expired,
        _ => return Err(CloudError::Permanent(format!("sign-in: the provider answered {}: {}", r.status, r.text()))),
    })
}

/// A PKCE pair: the verifier (kept until the code comes back) and the
/// challenge (sent with the authorization request).
pub fn pkce() -> (String, String) {
    let mut raw = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut raw);
    let verifier = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw);
    let challenge = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

/// The page where the user approves VoltGet (Dropbox): it shows a code to
/// paste back. `offline` asks for a refresh token.
pub fn authorize_url(e: &OAuthEndpoints, client: &OAuthClient, challenge: &str) -> Result<String, CloudError> {
    let base = e.authorize.as_deref().ok_or_else(|| not_set_up(e))?;
    Ok(format!(
        "{base}?client_id={}&response_type=code&code_challenge={challenge}&code_challenge_method=S256&token_access_type=offline",
        urlencoding::encode(&client.client_id)
    ))
}

/// A sign-in's `state`: random, to tell this sign-in's answer from any other.
pub fn new_state() -> String {
    let mut raw = [0u8; 18];
    rand::thread_rng().fill_bytes(&mut raw);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
}

/// The page where the user approves VoltGet with a plain authorization code
/// (Box, pCloud): `redirect` is where the provider sends the browser (Box:
/// the token service's page that shows the code), `None` for a provider
/// that shows the code itself (pCloud).
pub fn code_url(e: &OAuthEndpoints, client: &OAuthClient, redirect: Option<&str>, state: &str) -> Result<String, CloudError> {
    let base = e.authorize.as_deref().ok_or_else(|| not_set_up(e))?;
    let mut url = format!("{base}?client_id={}&response_type=code&state={}", urlencoding::encode(&client.client_id), urlencoding::encode(state));
    if let Some(r) = redirect {
        url.push_str(&format!("&redirect_uri={}", urlencoding::encode(r)));
    }
    Ok(url)
}

/// What the user pasted back: `state:code` (the token service's page shows
/// both, as one), or the code alone where the provider shows only that and
/// the sign-in has nothing else to check it with. A `state` that is not
/// this sign-in's is refused before the code goes anywhere.
pub fn pasted_code<'a>(pasted: &'a str, state: &str, needs_state: bool) -> Result<&'a str, CloudError> {
    let pasted = pasted.trim();
    let code = match pasted.split_once(':') {
        Some((s, code)) => {
            if !constant_eq(s.as_bytes(), state.as_bytes()) {
                return Err(CloudError::Permanent("that code belongs to another sign-in; start again".into()));
            }
            code
        }
        None if needs_state => return Err(CloudError::Permanent("paste everything the page shows, including the part before the colon".into())),
        None => pasted,
    };
    if code.is_empty() || code.len() > 512 || code.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(CloudError::Permanent("that is not a sign-in code".into()));
    }
    Ok(code)
}

fn constant_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Exchange a code through the build's token service, which adds the app's
/// secret and asks the provider. The answer is the provider's, as JSON
/// (pCloud's carries the account's region).
pub async fn exchange_with_service(t: &dyn CloudTransport, e: &OAuthEndpoints, client: &OAuthClient, code: &str, redirect: Option<&str>) -> Result<serde_json::Value, CloudError> {
    if e.token.is_empty() {
        return Err(CloudError::NotConfigured("this build has no token service for this provider".into()));
    }
    let mut form = vec![("grant_type", "authorization_code"), ("code", code), ("client_id", client.client_id.as_str())];
    if let Some(r) = redirect {
        form.push(("redirect_uri", r));
    }
    let r = t.send(CloudRequest::new(Method::Post, &e.token).form(&form)).await?;
    if r.status >= 500 {
        return Err(CloudError::Temporary(format!("sign-in: the token service answered {}", r.status)));
    }
    let v: serde_json::Value = r.json("the sign-in code")?;
    if !r.ok() || v.get("error").is_some_and(|e| !e.is_null()) {
        return Err(match v.get("error").and_then(|e| e.as_str()) {
            Some("invalid_grant") => CloudError::Permanent("the code was not accepted (it may have been used already, or expired)".into()),
            _ => CloudError::Permanent(format!("sign-in: the token service answered {}", r.status)),
        });
    }
    Ok(v)
}

/// OAuth credentials from a token answer (Box's, through the token service).
pub fn credentials_from(v: &serde_json::Value, client: OAuthClient) -> Result<Credentials, CloudError> {
    let a: TokenAnswer = serde_json::from_value(v.clone()).map_err(|_| CloudError::Permanent("the sign-in's answer was not understood".into()))?;
    tokens(a, client)
}

/// Exchange the code the user pasted for credentials.
pub async fn exchange_code(t: &dyn CloudTransport, e: &OAuthEndpoints, client: &OAuthClient, code: &str, verifier: &str) -> Result<Credentials, CloudError> {
    let code = code.trim();
    if code.is_empty() || code.len() > 512 || code.chars().any(char::is_whitespace) {
        return Err(CloudError::Permanent("that is not a sign-in code".into()));
    }
    let r = t
        .send(CloudRequest::new(Method::Post, &e.token).form(&[("grant_type", "authorization_code"), ("code", code), ("client_id", &client.client_id), ("code_verifier", verifier)]))
        .await?;
    let a: TokenAnswer = r.json("the sign-in code")?;
    if r.ok() {
        return tokens(a, client.clone());
    }
    Err(match a.error.as_deref() {
        Some("invalid_grant") => CloudError::Permanent("the code was not accepted (it may have been used already, or expired)".into()),
        _ => CloudError::Permanent(format!("sign-in: the provider answered {}", r.status)),
    })
}

/// A fresh access token from the refresh token. `invalid_grant` means the
/// grant is gone (revoked, expired, password changed): connect again.
pub async fn refresh(t: &dyn CloudTransport, e: &OAuthEndpoints, creds: &Credentials) -> Result<Credentials, CloudError> {
    let Credentials::OAuth { refresh_token: Some(rt), client, .. } = creds else {
        return Err(CloudError::AuthRequired);
    };
    if e.token.is_empty() {
        // Box without its token service: the sign-in cannot be renewed here
        // (and could not have been made); not the user's credentials' fault.
        return Err(CloudError::NotConfigured("this build has no token service for this provider".into()));
    }
    let mut form = vec![("grant_type", "refresh_token"), ("refresh_token", rt.as_str()), ("client_id", client.client_id.as_str())];
    if let Some(secret) = &client.client_secret {
        form.push(("client_secret", secret.as_str()));
    }
    let r = t.send(CloudRequest::new(Method::Post, &e.token).form(&form)).await?;
    if r.status >= 500 {
        return Err(CloudError::Temporary(format!("token refresh: the provider answered {}", r.status)));
    }
    let a: TokenAnswer = r.json("the token refresh")?;
    if !r.ok() {
        tracing::info!(status = r.status, error = a.error.as_deref().map(redact), "a provider refused to refresh a token");
        return Err(CloudError::AuthRequired);
    }
    let mut fresh = tokens(a, client.clone())?;
    // A provider may keep the same refresh token and not send it again.
    if let Credentials::OAuth { refresh_token, .. } = &mut fresh {
        if refresh_token.is_none() {
            *refresh_token = Some(rt.clone());
        }
    }
    Ok(fresh)
}

fn tokens(a: TokenAnswer, client: OAuthClient) -> Result<Credentials, CloudError> {
    let access_token = a.access_token.filter(|t| !t.is_empty()).ok_or_else(|| CloudError::Permanent("the provider sent no access token".into()))?;
    Ok(Credentials::OAuth {
        access_token,
        refresh_token: a.refresh_token,
        // A minute early: a token that expires mid-chunk is refreshed first.
        expires_unix: a.expires_in.map_or(0, |s| unix_now() + s.saturating_sub(60)),
        client,
    })
}

/// Whether OAuth credentials are past their stated life.
pub fn expired(creds: &Credentials) -> bool {
    matches!(creds, Credentials::OAuth { expires_unix, .. } if *expires_unix != 0 && unix_now() >= *expires_unix)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_challenge_is_the_verifiers_sha256() {
        let (v, c) = pkce();
        assert!(v.len() >= 43 && v.len() <= 128, "RFC 7636 length");
        assert_eq!(c, base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(v.as_bytes())));
        assert_ne!(pkce().0, v, "fresh each time");
    }

    #[test]
    fn a_pasted_code_must_carry_this_sign_ins_state() {
        assert_eq!(pasted_code(" st4te:abc123 ", "st4te", true).unwrap(), "abc123");
        assert!(pasted_code("other:abc123", "st4te", true).is_err(), "another sign-in's code");
        assert!(pasted_code("abc123", "st4te", true).is_err(), "state required");
        assert_eq!(pasted_code("abc123", "st4te", false).unwrap(), "abc123", "a provider that shows only the code");
        assert!(pasted_code("st4te:", "st4te", true).is_err());
        assert!(pasted_code("st4te:a b", "st4te", true).is_err());
        let url = code_url(&OAuthEndpoints::box_com(), &OAuthClient { client_id: "cid".into(), client_secret: None }, Some("https://tokens.example/box/callback"), "s/1").unwrap();
        assert!(url.starts_with("https://account.box.com/api/oauth2/authorize?client_id=cid&response_type=code&state=s%2F1&redirect_uri=https%3A%2F%2Ftokens.example"), "{url}");
        assert!(!url.contains("secret"));
    }

    #[test]
    fn a_device_sign_in_never_shows_its_poll_secret() {
        let s = DeviceSignIn { user_code: "ABCD-EFGH".into(), verification_uri: "https://microsoft.com/devicelogin".into(), device_code: "SECRET".into(), interval_secs: 5, expires_unix: 0 };
        let d = format!("{s:?}");
        assert!(d.contains("ABCD-EFGH") && !d.contains("SECRET"));
    }
}
