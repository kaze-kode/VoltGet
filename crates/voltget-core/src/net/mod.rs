// SPDX-License-Identifier: AGPL-3.0-only
//! Transport: per-interface socket binding, TLS, and connection ownership.
//!
//! The rule this module enforces is that a connection created for one adapter
//! is never reused by another. Rather than configuring a shared pool to respect
//! that, each [`InterfaceClient`] owns its connections outright — there is no
//! global pool for them to leak through, so cross-interface reuse is not
//! prevented by a check, it is unrepresentable.

pub mod api;
pub mod auth;
pub mod bind;
pub mod certs;
pub mod client;
pub mod context;
pub mod cookies;
pub mod deadlines;
pub mod pacing;
pub mod dns;
pub(crate) mod eyeballs;
pub mod fetch;
pub mod proxy;
pub mod quic;
pub mod sspi;
pub(crate) mod steer;
pub mod system_proxy;
pub mod tls;
pub mod traffic;
pub mod upload;

pub use bind::BindingProof;
pub use context::{Origin, RequestContext, DEFAULT_USER_AGENT};
pub use client::{BoundResponse, ClientConfigOpts, HttpVersion, InterfaceClient};
pub use upload::UploadBody;
