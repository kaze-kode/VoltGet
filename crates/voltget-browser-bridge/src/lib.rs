// SPDX-License-Identifier: AGPL-3.0-only
//! VoltGet's side of browser integration.
//!
//! ```text
//!  voltget-nm-host ──pipe──► server ──► service ──► voltget-app-api ──► Core
//!                                        │
//!                                     pairing (browser-clients.json)
//! ```
//!
//! * [`pairing`] — which browser profiles may send work, and their tokens.
//! * [`service`] — one answer per request: hello, pairing, status, the durable
//!   handoff, batch adds.
//! * [`server`] — the per-user pipe listener, host identity checks, preface,
//!   rate limiting.
//! * [`trusted`] — sites the user lets VoltGet download from over plain HTTP
//!   without asking again.

pub mod pairing;
pub mod server;
pub mod service;
pub mod trusted;

pub use pairing::{PairedClient, Pairing, PairingError, PendingPairing};
pub use server::ServerConfig;
pub use service::{BridgeEvent, BridgePolicy, BridgeService, ConfirmItem, ConfirmView, HeldDownload, InsecureDecision, ReviewLink, REFRESH_ARMED_FOR};
pub use trusted::{TrustedSites, TrustedSitesError};
