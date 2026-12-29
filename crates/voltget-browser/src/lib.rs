// SPDX-License-Identifier: AGPL-3.0-only
//! The VoltGet browser-integration protocol.
//!
//! ```text
//!  extension ──stdio frames──► voltget-nm-host ──pipe frames──► voltget-browser-bridge ──► app-api
//! ```
//!
//! Everything that crosses a process boundary on that path is defined here:
//!
//! * [`frame`] — the 4-byte length-prefixed framing Native Messaging uses, with
//!   a hard size cap applied *before* allocating.
//! * [`protocol`] — the message envelope and every request/response type.
//!   Unknown fields are refused at every level, so a message cannot smuggle a
//!   field that a later version might start honouring.
//! * [`validate`] — the policy for URLs, file-name hints, cookies and ids that
//!   arrive from a browser. The browser is not trusted: a compromised or buggy
//!   extension must not be able to aim VoltGet at loopback services, attach
//!   cookies to unrelated hosts, or write outside the download directory.
//! * [`origin`] — which extension the browser says it launched the host for,
//!   and the allowlist that decides whether that extension may talk to VoltGet.
//! * [`pipe`] — the per-user named pipe between the host and the app. There is
//!   no TCP listener anywhere in the browser path.
//! * [`registration`] — per-user Native Messaging host registration for
//!   Chrome, Edge, Brave and Firefox.
//!
//! Secrets (cookie values, pairing tokens) have hand-written `Debug` impls that
//! redact them, so a stray `{:?}` in a log line cannot leak a session.

pub mod frame;
pub mod origin;
pub mod pipe;
pub mod protocol;
pub mod registration;
pub mod validate;

/// Current protocol version. A message with any other `v` is refused.
pub const PROTOCOL_VERSION: u32 = 1;

/// The Native Messaging host name registered with every browser.
///
/// Compatibility-sensitive: it is a registry key name and a constant compiled
/// into the extension, and the two must agree exactly or no browser connects.
/// It must never change once the product ships. The name it replaced, and the
/// cleanup for it, are in [`compat`].
pub const HOST_NAME: &str = "com.voltget.native";

/// Largest frame accepted in either direction.
///
/// Chrome caps host→browser messages at 1 MiB. Using the same cap inbound
/// keeps a hostile or runaway sender from making either side allocate more.
pub const MAX_FRAME_BYTES: usize = 1024 * 1024;
