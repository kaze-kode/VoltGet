// SPDX-License-Identifier: AGPL-3.0-only
//! VoltGet download engine core.
//!
//! Owns the whole download lifecycle: interface selection, per-NIC connection
//! pools, range probing, adaptive segment scheduling, positioned disk writes,
//! crash-safe resume, bandwidth limiting and telemetry.
//!
//! The core has no dependency on Tauri, Electron or any UI. It is driven by a
//! desktop shell, a CLI, or a test harness through the same API.

pub mod error;
mod exp;
pub mod file_id;
pub mod ftp;
pub mod integrity;
pub mod interfaces;
pub mod limiter;
pub mod long_path;
pub mod motw;
pub mod naming;
pub mod partial;
pub mod paths;
pub mod net;
#[cfg(any(target_os = "android", test))]
pub mod android;
pub mod disk;
pub mod probe;
pub mod redact;
pub mod resume;
pub mod session;
pub mod source;
pub mod storage;
pub mod telemetry;
pub mod scheduler;

pub use error::{Error, LinkFailure, Result, Retryability};
