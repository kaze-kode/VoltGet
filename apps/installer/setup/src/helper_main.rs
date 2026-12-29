// SPDX-License-Identifier: AGPL-3.0-only
//! The elevated helper's entry point: no window, one session, then exit.
//!
//! It takes its channel out of the setup that started it (after the identity
//! checks in `voltget_installer::sys::pipe::attach`), and serves the typed
//! schema of `voltget_installer::helper` with its **own** embedded payload.

use voltget_installer::helper;
use voltget_installer::payload::Payload;
use voltget_installer::sys::{pipe, shell};

use crate::cli::HelperArgs;

pub fn run(h: &HelperArgs, payload_bytes: &'static [u8]) -> i32 {
    let sandboxed = cfg!(feature = "sandbox") && std::env::var_os("VOLTGET_SETUP_SANDBOX").is_some();
    if !sandboxed && !shell::is_elevated() {
        crate::log::line("helper: not elevated; refusing");
        return 12;
    }
    let (requests, events) = match pipe::attach(h.parent, h.req, h.evt) {
        Ok(x) => x,
        Err(e) => {
            crate::log::line(&format!("helper: refused its parent: {e}"));
            return 10;
        }
    };
    let payload = match Payload::parse(payload_bytes) {
        Ok(p) => p,
        Err(e) => {
            crate::log::line(&format!("helper: payload: {e}"));
            return 11;
        }
    };
    let sys = match crate::system() {
        Ok(s) => s,
        Err(e) => {
            crate::log::line(&format!("helper: {e}"));
            return 11;
        }
    };
    crate::log::line("helper: serving");
    match helper::serve(&sys, &payload, requests, events) {
        Ok(()) => 0,
        Err(e) => {
            crate::log::line(&format!("helper: {e}"));
            13
        }
    }
}
