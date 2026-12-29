// SPDX-License-Identifier: AGPL-3.0-only
//! The shim's per-adapter attribution rules, deterministic (S14, owner decision
//! 2026-10-10): driven through the shim's test seam with made-up peer lists,
//! no session, no sockets, no timing. A connection still being made is no
//! adapter; a later address resolves the bytes held for it; a list that no
//! longer names a closed connection keeps what was learned of it; nothing is
//! credited twice.

#[test]
fn the_shims_attribution_rules_hold() {
    voltget_torrent_lt::attribution_selftest().unwrap();
}
