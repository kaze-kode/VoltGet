// SPDX-License-Identifier: AGPL-3.0-only
//! Cloud Export: a finished download, uploaded to where the user keeps files.
//!
//! This is a post-download stage, not part of a download. The source
//! download's range ledger, its progress and its speed know nothing of it:
//! an export starts from a completed, integrity-checked local file, and a
//! failed export never touches that file.
//!
//! ```text
//!   completed local file ─► Export (this crate) ─► provider upload ─► remote check
//!                              ▲ transport supplied by the Core
//! ```
//!
//! Rules that shape everything here, as in `voltget-debrid`:
//!
//! * **No network stack of its own.** The Core passes a [`CloudTransport`],
//!   so every request goes through the product's proxy, TLS and adapter
//!   policy, and a test passes one that never opens a socket
//!   ([`testing`]).
//! * **Secrets stay secret.** Tokens, keys, session URLs (a OneDrive upload
//!   URL needs no token: it *is* one) and bot tokens live only in
//!   [`Credentials`] and [`UploadSession`], whose `Debug` writes nothing of
//!   them, and every message that came from the network goes through
//!   [`redact`] before it can be stored or shown.
//! * **Done means verified.** An upload is complete only when the provider's
//!   own record of the file matches the local one (size, and the provider's
//!   checksum where it keeps one): [`Verified`]. Deleting the local copy
//!   after an export is the caller's decision, and only ever after that.
//! * **Bounded.** One chunk in memory at a time; a bounded number of
//!   attempts per request; a provider's `Retry-After` honoured up to a cap.

pub mod account;
pub mod boxcom;
pub mod connect;
pub mod dropbox;
pub mod explore;
pub mod gdrive;
pub mod hash;
pub mod http;
pub mod mediafire;
pub mod oauth;
pub mod onedrive;
pub mod pcloud;
pub mod s3;
pub mod sigv4;
pub mod telegram;
pub mod upload;
pub mod webdav;
#[cfg(feature = "test-support")]
pub mod testing;

pub use http::{CloudRequest, CloudResponse, CloudTransport, FilePart, Lane, Method, TransportError};
pub use upload::{Endpoints, Export, Finished, Pacer, Phase, Progress, RemoteHash};

use serde::{Deserialize, Serialize};

/// Where a file can be exported to. The string form is what is persisted
/// and what the UI names a provider by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    GoogleDrive,
    OneDrive,
    Dropbox,
    S3,
    Telegram,
    Mega,
    /// A Nextcloud server: WebDAV with Nextcloud's own sign-in (Login Flow
    /// v2), account check (OCS) and resumable chunked upload.
    Nextcloud,
    #[serde(rename = "mediafire")]
    MediaFire,
    Box,
    /// Any WebDAV server the user names (RFC 4918).
    #[serde(rename = "webdav")]
    WebDav,
    #[serde(rename = "pcloud")]
    PCloud,
}

impl ProviderKind {
    /// Every provider, in the order a person is shown them.
    pub const ALL: [ProviderKind; 11] = [
        ProviderKind::GoogleDrive,
        ProviderKind::OneDrive,
        ProviderKind::Dropbox,
        ProviderKind::S3,
        ProviderKind::Telegram,
        ProviderKind::Nextcloud,
        ProviderKind::MediaFire,
        ProviderKind::Box,
        ProviderKind::WebDav,
        ProviderKind::PCloud,
        ProviderKind::Mega,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ProviderKind::GoogleDrive => "google_drive",
            ProviderKind::OneDrive => "one_drive",
            ProviderKind::Dropbox => "dropbox",
            ProviderKind::S3 => "s3",
            ProviderKind::Telegram => "telegram",
            ProviderKind::Mega => "mega",
            ProviderKind::Nextcloud => "nextcloud",
            ProviderKind::MediaFire => "mediafire",
            ProviderKind::Box => "box",
            ProviderKind::WebDav => "webdav",
            ProviderKind::PCloud => "pcloud",
        }
    }

    /// Whether an interrupted upload continues where it stopped (a
    /// provider-side upload session), rather than starting again.
    ///
    /// Nextcloud keeps a chunked upload's chunks for a day; MediaFire tells
    /// which units of a file it already has; Box keeps an upload session's
    /// parts for a week. A generic WebDAV server and pCloud's documented
    /// upload have no such thing: an interrupted export starts again.
    pub fn resumable(self) -> bool {
        matches!(self, ProviderKind::GoogleDrive | ProviderKind::OneDrive | ProviderKind::Dropbox | ProviderKind::S3 | ProviderKind::Nextcloud | ProviderKind::MediaFire | ProviderKind::Box)
    }

    /// The largest file the provider accepts through the API VoltGet uses,
    /// when there is a fixed one.
    pub fn max_file_bytes(self) -> Option<u64> {
        match self {
            // The Bot API's own limit for a document a bot sends.
            ProviderKind::Telegram => Some(50 * 1000 * 1000),
            // 5 TiB per object; 10,000 parts.
            ProviderKind::S3 => Some(5 * 1024 * 1024 * 1024 * 1024),
            // An upload session's limit.
            ProviderKind::Dropbox => Some(350 * 1024 * 1024 * 1024),
            ProviderKind::OneDrive => Some(250 * 1024 * 1024 * 1024),
            ProviderKind::GoogleDrive => Some(5 * 1024 * 1024 * 1024 * 1024),
            // 10,000 chunks of at most 5 GiB (chunked upload v2); a server's
            // own limits and the account's quota come first.
            ProviderKind::Nextcloud => Some(10_000 * 5 * 1024 * 1024 * 1024),
            // The account decides (its plan, its quota): the provider says so
            // when it refuses, before the bytes go.
            ProviderKind::Mega | ProviderKind::MediaFire | ProviderKind::Box | ProviderKind::WebDav | ProviderKind::PCloud => None,
        }
    }

    /// Whether this build can send to it at all. MEGA is listed so the user
    /// knows it was considered, and refused (docs/CLOUD-EXPORT.md).
    pub fn shipped(self) -> bool {
        !matches!(self, ProviderKind::Mega)
    }

    /// Who VoltGet's requests go to: the provider's own servers, or a server
    /// the user names (and may run on their own network).
    pub fn user_server(self) -> bool {
        matches!(self, ProviderKind::Nextcloud | ProviderKind::WebDav)
    }

    /// Whether "fail if a file of that name is already there" can be
    /// honoured. A chat keeps every message, so there is nothing to fail
    /// against; every storage provider here can look first.
    pub fn honours_conflict_fail(self) -> bool {
        !matches!(self, ProviderKind::Telegram | ProviderKind::Mega)
    }

    /// What the provider is and what VoltGet can promise about it, for a
    /// person choosing one. Facts, not marketing: the same rules the upload
    /// driver follows.
    pub fn facts(self) -> ProviderFacts {
        let (class, verification) = match self {
            // A document in a chat: delivered, not stored; the Bot API
            // reports a size and no checksum.
            ProviderKind::Telegram => (ProviderClass::ChatDelivery, Verification::SizeOnly),
            // Each part is signed with its SHA-256 and checked by the service.
            ProviderKind::S3 => (ProviderClass::Storage, Verification::Content),
            // The provider's checksum when its answer carries one; size only
            // when it does not (and then the local copy is never removed).
            ProviderKind::GoogleDrive | ProviderKind::OneDrive | ProviderKind::Dropbox => (ProviderClass::Storage, Verification::ContentWhenReported),
            // MediaFire's SHA-256 and Box's SHA-1 of the stored file, when the
            // answer carries them; pCloud's `checksumfile` always does.
            ProviderKind::MediaFire | ProviderKind::Box => (ProviderClass::Storage, Verification::ContentWhenReported),
            ProviderKind::PCloud => (ProviderClass::Storage, Verification::Content),
            // A WebDAV server reports the stored size; a checksum it keeps is
            // one a client gave it, not one it computed, so it vouches for
            // nothing (and the local copy is never removed on its word).
            ProviderKind::Nextcloud | ProviderKind::WebDav => (ProviderClass::Storage, Verification::SizeOnly),
            ProviderKind::Mega => (ProviderClass::Storage, Verification::SizeOnly),
        };
        ProviderFacts {
            class,
            resumable: self.resumable(),
            max_file_bytes: self.max_file_bytes(),
            verification,
            conflict_fail: self.honours_conflict_fail(),
            shipped: self.shipped(),
            on_remove: self.on_remove(),
        }
    }

    /// What removing a destination does at the provider, so the dialog can
    /// say what is left for the user to do there (GUI-110).
    pub fn on_remove(self) -> OnRemove {
        match self {
            // Both offer a desktop app a call that ends its grant.
            ProviderKind::GoogleDrive | ProviderKind::Dropbox => OnRemove::Revoked,
            // A public client cannot revoke its own refresh token: the user
            // removes VoltGet from their Microsoft account's app permissions.
            ProviderKind::OneDrive => OnRemove::RemoveAppAtProvider,
            // The keys are the user's; VoltGet only forgets its copy.
            ProviderKind::S3 => OnRemove::DeleteKeysAtProvider,
            // The token is the user's bot's; BotFather can issue a new one.
            ProviderKind::Telegram => OnRemove::RevokeBotToken,
            ProviderKind::Mega => OnRemove::Forgotten,
            // The app password VoltGet's sign-in made is deleted at the server
            // (best effort); one the user typed is theirs to delete.
            ProviderKind::Nextcloud => OnRemove::Revoked,
            ProviderKind::WebDav => OnRemove::RevokeAppPassword,
            // Neither offers a desktop app a call that ends its grant.
            ProviderKind::Box | ProviderKind::PCloud => OnRemove::RemoveAppAtProvider,
            // A session token lasts until it expires or the password changes.
            ProviderKind::MediaFire => OnRemove::ChangePasswordToEnd,
        }
    }
}

/// What removing a destination leaves at the provider. VoltGet always
/// forgets its sealed copy of the credentials.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnRemove {
    /// VoltGet tells the provider to end its grant (best effort; if the
    /// provider cannot be reached, the user can remove VoltGet there).
    Revoked,
    /// The user removes VoltGet from the account's connected apps.
    RemoveAppAtProvider,
    /// The access key stays valid until the user deletes it at the provider.
    DeleteKeysAtProvider,
    /// The bot token stays valid until the user revokes it with @BotFather.
    RevokeBotToken,
    /// The (app) password stays valid until the user deletes or changes it
    /// at the server.
    RevokeAppPassword,
    /// The sign-in stays valid at the provider until it expires or the
    /// account's password is changed.
    ChangePasswordToEnd,
    /// Nothing is held at the provider.
    Forgotten,
}

/// Storage keeps a file; a chat delivery posts it as a message.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderClass {
    Storage,
    /// Telegram: a message in a chat, not a place files are kept.
    ChatDelivery,
}

/// How a finished export is compared with the local file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verification {
    /// Always by content.
    Content,
    /// By content when the provider's answer carries its checksum; by size
    /// otherwise.
    ContentWhenReported,
    /// By size only.
    SizeOnly,
}

/// A provider's facts as a person choosing it should know them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderFacts {
    pub class: ProviderClass,
    /// An interrupted export goes on where it stopped.
    pub resumable: bool,
    /// The largest file it takes through the API VoltGet uses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_file_bytes: Option<u64>,
    pub verification: Verification,
    /// "Fail if the name is taken" can be offered.
    pub conflict_fail: bool,
    /// This build can send to it.
    pub shipped: bool,
    /// What removing a destination leaves at the provider. Additive.
    pub on_remove: OnRemove,
}

impl std::fmt::Display for ProviderKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What to do when the destination already holds a file of that name.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Conflict {
    /// Keep both: the provider gives the new one another name (or, where
    /// names need not be unique, keeps both under the same name).
    #[default]
    KeepBoth,
    /// Fail the export rather than add a second file of that name. Offered
    /// only where [`ProviderKind::honours_conflict_fail`]. On Google Drive
    /// VoltGet sees only the files it created (`drive.file`), so it fails
    /// against those.
    Fail,
}

/// Where in a provider an export goes. Holds nothing secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "provider", rename_all = "snake_case")]
pub enum Target {
    /// A folder in My Drive that VoltGet creates and owns (the `drive.file`
    /// scope lets an app see only what it made), found by name.
    GoogleDrive { folder: String },
    /// A folder path under the drive's root, created as needed.
    OneDrive { folder: String },
    /// A folder path, created as needed.
    Dropbox { folder: String },
    /// A bucket and key prefix at an endpoint.
    S3 {
        /// `https://s3.<region>.amazonaws.com`, or an S3-compatible service.
        endpoint: String,
        region: String,
        bucket: String,
        #[serde(default)]
        prefix: String,
        /// `https://endpoint/bucket/key` rather than
        /// `https://bucket.endpoint/key`: what most S3-compatible services
        /// need.
        #[serde(default)]
        path_style: bool,
    },
    /// A chat, group or channel the bot can post in.
    Telegram {
        chat_id: String,
        /// `https://api.telegram.org`, or a self-hosted Bot API server.
        #[serde(default)]
        api_base: Option<String>,
    },
    /// A folder path in the account's Cloud Drive.
    Mega { folder: String },
    /// A folder under the user's files on a Nextcloud server.
    Nextcloud {
        /// `https://cloud.example.com` (with its path, when Nextcloud lives
        /// under one).
        server: String,
        #[serde(default)]
        folder: String,
        /// The user said this server is theirs, on their own network: only
        /// then may its address be a private one (O-CLD-NET).
        #[serde(default)]
        private_network: bool,
    },
    #[serde(rename = "mediafire")]
    MediaFire { folder: String },
    /// A folder path from the account's root ("All Files"), created as needed.
    Box { folder: String },
    /// A folder under a WebDAV collection.
    #[serde(rename = "webdav")]
    WebDav {
        /// The collection's address (`https://dav.example.com/remote/files/`).
        endpoint: String,
        #[serde(default)]
        folder: String,
        #[serde(default)]
        private_network: bool,
    },
    #[serde(rename = "pcloud")]
    PCloud { folder: String },
}

impl Target {
    pub fn provider(&self) -> ProviderKind {
        match self {
            Target::GoogleDrive { .. } => ProviderKind::GoogleDrive,
            Target::OneDrive { .. } => ProviderKind::OneDrive,
            Target::Dropbox { .. } => ProviderKind::Dropbox,
            Target::S3 { .. } => ProviderKind::S3,
            Target::Telegram { .. } => ProviderKind::Telegram,
            Target::Mega { .. } => ProviderKind::Mega,
            Target::Nextcloud { .. } => ProviderKind::Nextcloud,
            Target::MediaFire { .. } => ProviderKind::MediaFire,
            Target::Box { .. } => ProviderKind::Box,
            Target::WebDav { .. } => ProviderKind::WebDav,
            Target::PCloud { .. } => ProviderKind::PCloud,
        }
    }

    /// The server address the user typed for this destination, when it has
    /// one: the only place its credentials go (and, with consent, the only
    /// private address it may reach).
    pub fn typed_server(&self) -> Option<&str> {
        match self {
            Target::S3 { endpoint, .. } | Target::WebDav { endpoint, .. } => Some(endpoint),
            Target::Nextcloud { server, .. } => Some(server),
            Target::Telegram { api_base: Some(base), .. } => Some(base),
            _ => None,
        }
    }

    /// The user's consent for this destination's server to be on a private
    /// network.
    pub fn private_network(&self) -> bool {
        matches!(self, Target::Nextcloud { private_network: true, .. } | Target::WebDav { private_network: true, .. })
    }

    /// The folder files go to, for those that have one.
    pub fn folder(&self) -> Option<&str> {
        match self {
            Target::GoogleDrive { folder }
            | Target::OneDrive { folder }
            | Target::Dropbox { folder }
            | Target::Mega { folder }
            | Target::MediaFire { folder }
            | Target::Box { folder }
            | Target::PCloud { folder }
            | Target::Nextcloud { folder, .. }
            | Target::WebDav { folder, .. } => Some(folder),
            _ => None,
        }
    }

    /// Refuse a target no export could use: an empty bucket, a chat that is
    /// not a chat id, a folder path that climbs out of itself.
    pub fn validated(self) -> Result<Self, String> {
        match self.check() {
            Ok(()) => Ok(self),
            Err(issue) => Err(issue.message),
        }
    }

    /// What is wrong with the target, and in which of its fields, so a form
    /// can mark the field it came from (GUI-105). The same rules as every
    /// export, so the form never accepts what the Core would refuse.
    pub fn check(&self) -> Result<(), TargetIssue> {
        let folder_ok = |f: &str| !f.split(['/', '\\']).any(|s| s == "..") && !f.chars().any(char::is_control) && f.len() <= 1024;
        let issue = |field: &'static str, message: &str| Err(TargetIssue { field, message: message.to_string() });
        match self {
            Target::GoogleDrive { folder } | Target::OneDrive { folder } | Target::Dropbox { folder } | Target::Mega { folder } | Target::MediaFire { folder } | Target::Box { folder } | Target::PCloud { folder } => {
                if !folder_ok(folder) {
                    return issue("folder", "the folder is not a folder path");
                }
            }
            Target::Nextcloud { server: address, folder, .. } | Target::WebDav { endpoint: address, folder, .. } => {
                let field = if matches!(self, Target::Nextcloud { .. }) { "server" } else { "endpoint" };
                if let Err(why) = webdav::check_address(address) {
                    return Err(TargetIssue { field, message: why.to_string() });
                }
                if !folder_ok(folder) || folder.chars().any(|c| matches!(c, '<' | '>' | '"' | '|' | '?' | '*')) {
                    return issue("folder", "the folder is not a folder path");
                }
            }
            Target::S3 { endpoint, region, bucket, prefix, path_style } => {
                let Ok(url) = endpoint.parse::<::http::Uri>() else { return issue("endpoint", "the endpoint is not an address") };
                if url.scheme_str() != Some("https") || url.host().is_none() {
                    return issue("endpoint", "the endpoint must be an https:// address");
                }
                let host = url.host().unwrap_or_default();
                if !path_style && (host.starts_with('[') || host.parse::<std::net::Ipv4Addr>().is_ok()) {
                    return issue("endpoint", "an endpoint that is an IP address needs path-style addresses");
                }
                if region.trim().is_empty() || !region.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                    return issue("region", "the region is not a region name");
                }
                let b = bucket.trim();
                let alnum = |c: Option<u8>| c.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
                // S3's naming rules: 3 to 63 lower-case letters, digits, dots
                // and hyphens, starting and ending with a letter or a digit,
                // no two dots together, not an IP address.
                if b.len() < 3
                    || b.len() > 63
                    || !b.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-' || c == b'.')
                    || !alnum(b.bytes().next())
                    || !alnum(b.bytes().last())
                    || b.contains("..")
                    || b.parse::<std::net::Ipv4Addr>().is_ok()
                {
                    return issue("bucket", "the bucket is not a bucket name");
                }
                if !folder_ok(prefix) {
                    return issue("prefix", "the prefix is not a key prefix");
                }
            }
            Target::Telegram { chat_id, api_base } => {
                let c = chat_id.trim();
                let numeric = c.strip_prefix('-').unwrap_or(c);
                let username = c.strip_prefix('@').is_some_and(|u| u.len() >= 5 && u.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'));
                if !(username || (!numeric.is_empty() && numeric.bytes().all(|b| b.is_ascii_digit()))) {
                    return issue("chat_id", "the chat is neither a numeric chat id nor an @channel name");
                }
                if let Some(base) = api_base {
                    let Ok(url) = base.parse::<::http::Uri>() else { return issue("api_base", "the Bot API server is not an address") };
                    if url.scheme_str() != Some("https") || url.host().is_none() {
                        return issue("api_base", "the Bot API server must be an https:// address");
                    }
                }
            }
        }
        Ok(())
    }
}

/// A field of a [`Target`] that no export could use, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TargetIssue {
    /// The field's name as it is serialised (`bucket`, `endpoint`, `chat_id`…).
    pub field: &'static str,
    pub message: String,
}

/// An OAuth application: who VoltGet is to the provider. Not a user's
/// secret; a desktop app's client secret is not confidential (RFC 8252).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthClient {
    pub client_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
}

/// What signs a user in to a provider. Sealed by the Core before it is
/// written down; `Debug` shows only which kind it is.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Credentials {
    OAuth {
        access_token: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refresh_token: Option<String>,
        /// When the access token stops working (Unix seconds); 0 if unknown.
        #[serde(default)]
        expires_unix: u64,
        client: OAuthClient,
    },
    S3 {
        access_key_id: String,
        secret_access_key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_token: Option<String>,
    },
    Telegram {
        bot_token: String,
    },
    Mega {
        /// The library's serialized session, never the password.
        session: String,
    },
    /// A WebDAV or Nextcloud account: a user name and an (app) password,
    /// sent as HTTP Basic over TLS to the server the user typed and nowhere
    /// else.
    #[serde(rename = "webdav")]
    WebDav {
        username: String,
        password: String,
        /// Nextcloud: the account's user id (its files' WebDAV path), which
        /// may differ from the name signed in with.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        user_id: Option<String>,
        /// The app password was made by VoltGet's own sign-in (Login Flow
        /// v2), so VoltGet deletes it when the destination is removed.
        #[serde(default)]
        issued: bool,
    },
    /// A MediaFire session token (version 2): the password is used once to
    /// get it and never kept. Each call is signed with the secret key, which
    /// changes when MediaFire says so.
    #[serde(rename = "mediafire")]
    MediaFire {
        session_token: String,
        secret_key: u64,
        time: String,
    },
    /// A pCloud access token and the API host of the account's region
    /// (`api.pcloud.com` or `eapi.pcloud.com`), the only host it goes to.
    #[serde(rename = "pcloud")]
    PCloud {
        access_token: String,
        api_host: String,
    },
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self {
            Credentials::OAuth { .. } => "oauth",
            Credentials::S3 { .. } => "s3",
            Credentials::Telegram { .. } => "telegram",
            Credentials::Mega { .. } => "mega",
            Credentials::WebDav { .. } => "webdav",
            Credentials::MediaFire { .. } => "mediafire",
            Credentials::PCloud { .. } => "pcloud",
        };
        write!(f, "Credentials({kind}, <redacted>)")
    }
}

/// The identity of the local file an export is for, taken when it starts.
/// An export that resumes checks the file is still this one: a file changed
/// or replaced since never continues an old upload session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocalIdentity {
    pub size: u64,
    /// Last write time, Unix milliseconds.
    pub modified_ms: u64,
    /// SHA-256 of the content, when the download already computed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

impl LocalIdentity {
    /// The identity of the file at `path` now. `sha256` is carried over.
    pub fn of(path: &std::path::Path, sha256: Option<String>) -> std::io::Result<Self> {
        let m = std::fs::metadata(path)?;
        if !m.is_file() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a file"));
        }
        let modified_ms = m
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_millis() as u64);
        Ok(Self { size: m.len(), modified_ms, sha256 })
    }

    /// Whether `now` is still the same file.
    pub fn same_file(&self, now: &LocalIdentity) -> bool {
        self.size == now.size && self.modified_ms == now.modified_ms
    }
}

/// A provider's upload in progress, kept so an interrupted export can
/// continue. Sealed by the Core before it is written down: a session URL
/// grants upload access by itself. `Debug` shows none of it.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UploadSession {
    /// Nothing begun, or nothing that can be continued.
    #[default]
    None,
    GoogleDrive { session_uri: String },
    OneDrive { upload_url: String },
    Dropbox { session_id: String },
    S3 {
        key: String,
        upload_id: String,
        /// `(part number, ETag)` of every part the service accepted.
        parts: Vec<(u32, String)>,
        part_size: u64,
    },
    /// A Nextcloud chunked upload (v2): its folder under the account's
    /// uploads, the file it becomes, and its chunk size. The chunks there are
    /// what it has; the server is asked.
    Nextcloud { upload_dir: String, destination: String, chunk_size: u64 },
    /// A generic WebDAV upload goes to a temporary name first: that name, so
    /// a stopped export's leftover can be removed.
    #[serde(rename = "webdav")]
    WebDav { temp_url: String },
    /// A MediaFire upload whose units are all sent: the key to poll for the
    /// file it became. Before that, MediaFire's own bitmap says which units
    /// it has.
    #[serde(rename = "mediafire")]
    MediaFire { poll_key: String },
    /// A Box upload session and the parts Box accepted.
    Box { session_id: String, part_size: u64, parts: Vec<boxcom::Part> },
}

impl std::fmt::Debug for UploadSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UploadSession::None => f.write_str("UploadSession::None"),
            UploadSession::S3 { parts, .. } => write!(f, "UploadSession::S3({} parts, <redacted>)", parts.len()),
            UploadSession::Box { parts, .. } => write!(f, "UploadSession::Box({} parts, <redacted>)", parts.len()),
            _ => f.write_str("UploadSession(<redacted>)"),
        }
    }
}

/// The file as the provider now records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteFile {
    /// The provider's own id or key for it. Not a secret.
    pub id: String,
    /// Its name there (which may differ from the local name: a conflict
    /// renamed it).
    pub name: String,
    pub size: u64,
    /// Which checksum the provider vouched for, if any (`sha256`,
    /// `quick_xor`, `dropbox_content_hash`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_by: Option<String>,
}

/// An export whose remote file was compared with the local one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verified {
    pub remote: RemoteFile,
    /// Unix seconds.
    pub verified_unix: u64,
}

/// Why an export did not finish, in terms a person can act on.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CloudError {
    /// No account, or no app registration for this provider in this build.
    #[error("not set up: {0}")]
    NotConfigured(String),
    /// The provider no longer accepts these credentials (revoked, expired
    /// beyond refreshing, wrong key): the user must connect again.
    #[error("the account needs to be connected again")]
    AuthRequired,
    #[error("the account's storage is full")]
    QuotaExceeded,
    #[error("the provider asked to slow down")]
    RateLimited { retry_after_secs: Option<u64> },
    /// The folder, bucket or chat does not exist or cannot be written.
    #[error("the destination cannot be used: {0}")]
    InvalidDestination(String),
    #[error("the file is larger than {provider} accepts ({limit} bytes)")]
    TooLarge { provider: &'static str, limit: u64 },
    #[error("a file of that name is already there")]
    AlreadyExists,
    /// The local file is not the one the export started with.
    #[error("the local file changed since the export began")]
    LocalFileChanged,
    #[error("the local file cannot be read: {0}")]
    LocalFile(String),
    /// The provider's record of the file does not match the local file.
    #[error("the uploaded file does not match: {0}")]
    Mismatch(String),
    /// A failure that may pass: the network, a server error, a timeout.
    #[error("{0}")]
    Temporary(String),
    /// The provider refused for a reason trying again will not change.
    #[error("{0}")]
    Permanent(String),
    /// The server's certificate was refused; VoltGet never sends a password
    /// or a file past that.
    #[error("the server's certificate is not trusted: {0}")]
    Untrusted(String),
    #[error("cancelled")]
    Cancelled,
}

impl CloudError {
    /// Worth trying again later without the user doing anything.
    pub fn is_transient(&self) -> bool {
        matches!(self, CloudError::Temporary(_) | CloudError::RateLimited { .. })
    }

    /// A stable code for the UI and the record.
    pub fn code(&self) -> &'static str {
        match self {
            CloudError::NotConfigured(_) => "not_configured",
            CloudError::AuthRequired => "auth_required",
            CloudError::QuotaExceeded => "quota_exceeded",
            CloudError::RateLimited { .. } => "rate_limited",
            CloudError::InvalidDestination(_) => "invalid_destination",
            CloudError::TooLarge { .. } => "too_large",
            CloudError::AlreadyExists => "already_exists",
            CloudError::LocalFileChanged => "local_file_changed",
            CloudError::LocalFile(_) => "local_file",
            CloudError::Mismatch(_) => "mismatch",
            CloudError::Temporary(_) => "temporary",
            CloudError::Permanent(_) => "permanent",
            CloudError::Untrusted(_) => "untrusted",
            CloudError::Cancelled => "cancelled",
        }
    }
}

/// `text` with every `scheme://…` cut to `scheme://host/…` (a session URL,
/// a bot token in a path, a signed query), and anything after `Bearer ` or
/// a `key=`-style secret masked. For every message that came from the
/// network before it is stored or shown.
pub fn redact(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let scheme_start = rest[..at]
            .char_indices()
            .rev()
            .find(|&(_, c)| !c.is_ascii_alphanumeric() && c != '+' && c != '-' && c != '.')
            // After the whole character: a server's message is not ASCII
            // ("错误：https://…" panicked at i + 1; audit run 3).
            .map(|(i, c)| i + c.len_utf8())
            .unwrap_or(0);
        out.push_str(&rest[..scheme_start]);
        let after = &rest[at + 3..];
        let end = after.find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')')).unwrap_or(after.len());
        let (url, tail) = after.split_at(end);
        let host = url.split(['/', '?', '#']).next().unwrap_or("");
        let host = host.rsplit('@').next().unwrap_or(host);
        out.push_str(&rest[scheme_start..at + 3]);
        out.push_str(host);
        if url.len() > host.len() {
            out.push_str("/…");
        }
        rest = tail;
    }
    out.push_str(rest);
    // Tokens that travel outside URLs: the value after each marker (and
    // any `=`, `:`, space or quote after it) is masked.
    for marker in ["Bearer ", "bearer ", "Basic ", "access_token", "refresh_token", "bot_token", "client_secret", "X-Amz-Signature", "Signature", "session_token", "appPassword", "\"password\"", "password=", "auth=", "signature="] {
        let mut from = 0;
        while let Some(i) = out[from..].find(marker) {
            let mut start = from + i + marker.len();
            while out[start..].starts_with(['=', ':', ' ', '"']) {
                start += 1;
            }
            let end = out[start..].find(|c: char| c.is_whitespace() || matches!(c, ',' | '&' | '}' | '"' | '\'')).map_or(out.len(), |e| start + e);
            if end > start {
                out.replace_range(start..end, "<redacted>");
                from = start + "<redacted>".len();
            } else {
                from = start;
            }
        }
    }
    out
}

/// Seconds since the Unix epoch.
pub fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_secret_survives_redaction_or_debug() {
        let msg = "PUT https://www.googleapis.com/upload/drive/v3/files?upload_id=SECRETSESSION failed; Authorization: Bearer ya29.SECRET, refresh_token=1//SECRET bot https://api.telegram.org/bot123:SECRET/sendDocument";
        let r = redact(msg);
        assert!(!r.contains("SECRET"), "{r}");
        assert!(r.contains("www.googleapis.com") && r.contains("api.telegram.org"), "{r}");
        let c = Credentials::Telegram { bot_token: "123:SECRET".into() };
        assert!(!format!("{c:?}").contains("SECRET"));
        let s = UploadSession::OneDrive { upload_url: "https://x.example/up?tempauth=SECRET".into() };
        assert!(!format!("{s:?}").contains("SECRET"));
    }

    #[test]
    fn a_target_that_cannot_be_used_is_refused() {
        assert!(Target::Dropbox { folder: "VoltGet/../../etc".into() }.validated().is_err());
        assert!(Target::S3 { endpoint: "http://s3.example".into(), region: "us-east-1".into(), bucket: "my-bucket".into(), prefix: String::new(), path_style: false }.validated().is_err(), "plain HTTP endpoint");
        assert!(Target::S3 { endpoint: "https://s3.us-east-1.amazonaws.com".into(), region: "us-east-1".into(), bucket: "My_Bucket".into(), prefix: String::new(), path_style: false }.validated().is_err());
        assert!(Target::S3 { endpoint: "https://s3.us-east-1.amazonaws.com".into(), region: "us-east-1".into(), bucket: "my-bucket".into(), prefix: "exports/".into(), path_style: false }.validated().is_ok());
        let at = |endpoint: &str, path_style: bool| Target::S3 { endpoint: endpoint.into(), region: "us-east-1".into(), bucket: "my-bucket".into(), prefix: String::new(), path_style }.validated();
        for ip in ["https://[::1]:9000", "https://192.0.2.7:9000"] {
            assert!(at(ip, false).is_err(), "{ip}: a bucket cannot be put before an IP address");
            assert!(at(ip, true).is_ok(), "{ip}: in the path it can");
        }
        assert!(Target::Telegram { chat_id: "-1001234567890".into(), api_base: None }.validated().is_ok());
        assert!(Target::Telegram { chat_id: "@voltget_test".into(), api_base: None }.validated().is_ok());
        assert!(Target::Telegram { chat_id: "hello world".into(), api_base: None }.validated().is_err());
        assert!(Target::Telegram { chat_id: "42".into(), api_base: Some("http://bot.example".into()) }.validated().is_err());
    }

    #[test]
    fn a_refused_target_names_the_field_it_came_from() {
        let s3 = |endpoint: &str, region: &str, bucket: &str, prefix: &str| Target::S3 { endpoint: endpoint.into(), region: region.into(), bucket: bucket.into(), prefix: prefix.into(), path_style: false };
        let field = |t: Target| t.check().err().map(|i| i.field);
        assert_eq!(field(s3("http://s3.example", "us-east-1", "my-bucket", "")), Some("endpoint"));
        assert_eq!(field(s3("https://s3.example", "us east", "my-bucket", "")), Some("region"));
        for bad in ["My_Bucket", "ab", "-bucket", "bucket-", "my..bucket", "192.168.1.10", ".bucket"] {
            assert_eq!(field(s3("https://s3.example", "us-east-1", bad, "")), Some("bucket"), "{bad}");
        }
        assert_eq!(field(s3("https://s3.example", "us-east-1", "my.bucket-01", "a/../b")), Some("prefix"));
        assert_eq!(field(s3("https://s3.example", "us-east-1", "my.bucket-01", "exports/")), None);
        assert_eq!(field(Target::Telegram { chat_id: "hello".into(), api_base: None }), Some("chat_id"));
        assert_eq!(field(Target::Telegram { chat_id: "42".into(), api_base: Some("http://bot.example".into()) }), Some("api_base"));
        assert_eq!(field(Target::OneDrive { folder: "a/../../b".into() }), Some("folder"));
        // `validated` is the same check, with the message.
        assert_eq!(s3("https://s3.example", "us-east-1", "ab", "").validated().unwrap_err(), "the bucket is not a bucket name");
    }

    #[test]
    fn provider_facts_say_what_each_one_can_promise() {
        let tg = ProviderKind::Telegram.facts();
        assert_eq!(tg.class, ProviderClass::ChatDelivery, "a chat is a delivery, not storage");
        assert_eq!(tg.verification, Verification::SizeOnly);
        assert!(!tg.resumable && !tg.conflict_fail);
        assert_eq!(tg.max_file_bytes, Some(50_000_000));
        assert_eq!(ProviderKind::S3.facts().verification, Verification::Content);
        for p in [ProviderKind::GoogleDrive, ProviderKind::OneDrive, ProviderKind::Dropbox] {
            let f = p.facts();
            assert_eq!(f.class, ProviderClass::Storage);
            assert_eq!(f.verification, Verification::ContentWhenReported, "{p}");
            assert!(f.resumable && f.conflict_fail && f.shipped, "{p}");
        }
        assert!(!ProviderKind::Mega.facts().shipped, "MEGA stays deferred");
        let json = serde_json::to_value(ProviderKind::Telegram.facts()).unwrap();
        assert_eq!(json["class"], "chat_delivery");
        assert_eq!(json["verification"], "size_only");
        assert_eq!(json["on_remove"], "revoke_bot_token");
        assert_eq!(ProviderKind::GoogleDrive.facts().on_remove, OnRemove::Revoked);
        assert_eq!(ProviderKind::Dropbox.facts().on_remove, OnRemove::Revoked);
        assert_eq!(ProviderKind::OneDrive.facts().on_remove, OnRemove::RemoveAppAtProvider, "Microsoft has no revocation call for a public client");
        assert_eq!(ProviderKind::S3.facts().on_remove, OnRemove::DeleteKeysAtProvider);
    }

    // Audit run 3 (RC2 c374b0d0): code-quality: redact slices at i + 1 after a multi-byte character. Written to fail on RC2 and pass once fixed.
    #[test]
    fn redaction_survives_a_non_ascii_character_before_an_address() {
        let r = redact("错误：https://api.example/upload?token=SECRET");
        assert!(!r.contains("SECRET") && r.contains("api.example"), "{r}");
        let r = redact("«https://api.example/bot1:SECRET/send»");
        assert!(!r.contains("SECRET") && r.contains("api.example"), "{r}");
    }
}
