// SPDX-License-Identifier: AGPL-3.0-only
//! The Android app's door to the VoltGet Core.
//!
//! The app is Kotlin; everything that downloads is the same Rust that the
//! Windows and Linux apps use. Between them is one narrow door: the app
//! [calls](bridge::Bridge::call) a method by name with a JSON object and gets
//! JSON back, and the Core's events go out as JSON arrays. The types are the
//! Core's own contract (`voltget_app_api::dto`), so there is no second model
//! of a download to keep in step.
//!
//! [`bridge`] is plain Rust and is tested on the machine that builds it;
//! `jni` is only the Android side of the door.

pub mod bridge;
#[cfg(target_os = "android")]
mod jni_glue;
pub mod tracks;
