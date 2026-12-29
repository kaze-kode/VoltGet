// SPDX-License-Identifier: AGPL-3.0-only
//! Origin capability probing and resource identity.

pub mod content_disposition;
pub mod digest;
pub mod http;
pub mod identity;

pub use content_disposition::suggested_file_name;
pub use digest::ServerDigest;
pub use http::{probe, ProbeOutcome, RangeSupport, MAX_REDIRECTS};
pub use identity::{
    parse_content_range, validate_partial_response, ContentRange, IdentityCheck, ResourceIdentity,
    Validator,
};
