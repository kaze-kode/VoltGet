# i-slint-backend-winit 1.18.1, patched for VoltGet

Source: crates.io `i-slint-backend-winit` 1.18.1, copied unchanged except `accesskit.rs` (three changes, marked
"VoltGet patch"). Licence: as upstream (`LICENSES/`); VoltGet uses it under LicenseRef-Slint-Royalty-free-2.0,
which allows modifying and distributing the Software as part of an application.

## The change

Upstream gives an element's `accessible-value` to AccessKit as a number (`set_numeric_value`) whenever it parses as
one, unless the role is a spin button or a text input. A combobox showing "4" therefore reached UI Automation through
the RangeValue pattern only, with no Value pattern, while a combobox showing "Unlimited" had Value; Chromium gives a
`<select>` the Value pattern with its option's text in both cases (VoltGet deviation D26).

A combobox now always gives its value as text (`set_value`), a number or not.

## The second change: names without a leading direction mark

VoltGet's `I18n::t` puts U+200F before a right-to-left message that starts with a Latin word ("VoltGet …" in Arabic
or Persian), because Slint takes a text's direction from its first strong letter and has no `dir=rtl`. The mark is
layout only; a browser's accessible name for the same words has none (Persian Options, Tab 7: the radio "‏VoltGet در
ناحیه اعلان …" vs the reference's "VoltGet در ناحیه اعلان …"). A leading U+200F or U+200E is now left out of a
node's name and description.

## The third change: radio buttons are focusable

Upstream gives AccessKit's Focus action only to a list of roles (button, check box, combobox, list option, the text
inputs, slider, spin button, tab); radio buttons are not on it, so every Slint radio was "not keyboard focusable" to
UI Automation and refused SetFocus, even the checked one Tab reaches. Chromium's radios are focusable. RadioButton
is now on the list.

## Updating Slint

Remove this directory and its `[patch.crates-io]` entry in `apps/slint-native/Cargo.toml`, or re-apply the arm to the
new version's `accesskit.rs`, then re-check a numeric select's UI Automation value (the settings comparison,
`settings-run-final.ps1`, reads it).
