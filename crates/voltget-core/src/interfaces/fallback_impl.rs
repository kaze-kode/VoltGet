// SPDX-License-Identifier: AGPL-3.0-only
//! Non-Windows stub.
//!
//! The production target is Windows. This exists so the crate still builds on
//! Linux/macOS for CI and for scheduler/ledger unit tests that do not touch the
//! OS networking layer. It deliberately returns an empty list rather than
//! guessing, so nothing can silently "succeed" with fake adapters.

use crate::Result;
use super::NetInterface;

pub fn enumerate() -> Result<Vec<NetInterface>> {
    Ok(Vec::new())
}
