# i-slint-core 1.18.1, patched for VoltGet

Source: crates.io `i-slint-core` 1.18.1, copied unchanged except `window.rs` (two lines, marked "VoltGet patch (D27)").
Licence: as upstream (`LICENSES/`); VoltGet uses it under LicenseRef-Slint-Royalty-free-2.0, which allows modifying
and distributing the Software as part of an application.

## The change

Upstream drops the keyboard focus at the start of every key event (`process_key_input`) and every pointer event
(`process_mouse_input`) when the focused item `is_visible()` is false, i.e. wholly outside its clipping ancestors. The
comment there gives the intent: a TabWidget that switched away from the tab holding the focus.

That also drops the focus of an element the user only scrolled out of view (PageDown in a scrolled page), after which
PageUp, the arrows and Space reach nothing; Chromium keeps the focus there (VoltGet deviation D27).

Both checks now use `is_visible_or_clipped_by_flickable()`, the rule Slint itself already applies to Tab navigation
(`move_focus`, FocusReason::TabNavigation): an item hidden only because a Flickable scrolled it away keeps the focus;
an item hidden by any other clip (`visible: false`, a TabWidget's other tab) still loses it.

## Updating Slint

Remove this directory and the `[patch.crates-io]` entry in `apps/slint-native/Cargo.toml`, or re-apply the two lines
to the new version's `window.rs`, then re-run the Options keyboard check (`opt-keys.ps1` vs `keys-ref.txt`).
