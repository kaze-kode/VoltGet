// SPDX-License-Identifier: AGPL-3.0-only
//! Who a signed-in account is, and letting go of it.
//!
//! * [`account_name`]: the name the provider gives the account (an email, or
//!   the display name where the API VoltGet may call gives no email), so a
//!   destination says whose it is. Asked once, after a sign-in; a failure
//!   only leaves the name out.
//! * [`revoke`]: when a destination is removed, the provider is told to
//!   forget VoltGet's grant where it offers that to a desktop app (Google,
//!   Dropbox). Where it does not (Microsoft's public clients, a bot token, an
//!   S3 key), [`ProviderKind::on_remove`](crate::ProviderKind::on_remove)
//!   says what the user can do at the provider.
//!
//! Nothing here is needed for an export; both are best effort.

use crate::http::{CloudRequest, CloudTransport, Method};
use crate::upload::Endpoints;
use crate::{CloudError, Credentials, ProviderKind};

/// The longest account name kept.
const MAX_NAME: usize = 120;

/// A provider's name for the account, cleaned for display: control
/// characters dropped, bounded.
fn clean(name: &str) -> Option<String> {
    let s: String = name.chars().filter(|c| !c.is_control()).collect::<String>().trim().chars().take(MAX_NAME).collect();
    (!s.is_empty()).then_some(s)
}

/// The account's name as the provider gives it, for an OAuth destination.
/// `Ok(None)` when the provider answers without one.
pub async fn account_name(t: &dyn CloudTransport, e: &Endpoints, provider: ProviderKind, creds: &Credentials) -> Result<Option<String>, CloudError> {
    let Credentials::OAuth { access_token, .. } = creds else { return Ok(None) };
    let request = match provider {
        // `about` is open to the drive.file scope.
        ProviderKind::GoogleDrive => CloudRequest::new(Method::Get, format!("{}/drive/v3/about?fields=user(emailAddress,displayName)", e.google_api.trim_end_matches('/'))),
        // The drive's owner: Files.ReadWrite reads it; /me would need
        // User.Read, which VoltGet does not ask for.
        ProviderKind::OneDrive => CloudRequest::new(Method::Get, format!("{}/me/drive?$select=owner", e.graph.trim_end_matches('/'))),
        // account_info.read, which every scoped Dropbox app has.
        ProviderKind::Dropbox => CloudRequest::new(Method::Post, format!("{}/2/users/get_current_account", e.dropbox_api.trim_end_matches('/'))).header("Content-Type", "application/json").body(bytes::Bytes::from_static(b"null")),
        _ => return Ok(None),
    };
    let r = t.send(request.bearer(access_token)).await?;
    if r.status == 401 {
        return Err(CloudError::AuthRequired);
    }
    if !r.ok() {
        return Ok(None);
    }
    let v: serde_json::Value = r.json("the account")?;
    let pick = |paths: &[&str]| paths.iter().find_map(|p| v.pointer(p).and_then(|x| x.as_str()).and_then(clean));
    Ok(match provider {
        ProviderKind::GoogleDrive => pick(&["/user/emailAddress", "/user/displayName"]),
        ProviderKind::OneDrive => pick(&["/owner/user/email", "/owner/user/displayName"]),
        _ => pick(&["/email", "/name/display_name"]),
    })
}

/// Tell the provider to forget VoltGet's grant. `Ok(true)` when it was told
/// and agreed; `Ok(false)` when it offers no such call to a desktop app.
pub async fn revoke(t: &dyn CloudTransport, e: &Endpoints, provider: ProviderKind, creds: &Credentials) -> Result<bool, CloudError> {
    let Credentials::OAuth { access_token, refresh_token, .. } = creds else { return Ok(false) };
    let r = match provider {
        ProviderKind::GoogleDrive => {
            let Some(url) = e.google_oauth.revoke.as_deref() else { return Ok(false) };
            // Revoking the refresh token ends the whole grant, access tokens
            // with it (RFC 7009).
            let token = refresh_token.as_deref().unwrap_or(access_token);
            t.send(CloudRequest::new(Method::Post, url).form(&[("token", token)])).await?
        }
        ProviderKind::Dropbox => {
            t.send(CloudRequest::new(Method::Post, format!("{}/2/auth/token/revoke", e.dropbox_api.trim_end_matches('/'))).bearer(access_token).header("Content-Type", "application/json").body(bytes::Bytes::from_static(b"null"))).await?
        }
        _ => return Ok(false),
    };
    match r.status {
        s if (200..300).contains(&s) => Ok(true),
        // Already gone: the grant no longer works, which is what was asked.
        400 | 401 => Ok(true),
        s if s >= 500 => Err(CloudError::Temporary(format!("revocation: the provider answered {s}"))),
        s => Err(CloudError::Permanent(format!("revocation: the provider answered {s}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::clean;

    #[test]
    fn a_name_is_cleaned_and_bounded() {
        assert_eq!(clean("  ana@example.org \u{7}").as_deref(), Some("ana@example.org"));
        assert_eq!(clean(" \n "), None);
        assert_eq!(clean(&"x".repeat(500)).map(|s| s.chars().count()), Some(120));
    }
}
