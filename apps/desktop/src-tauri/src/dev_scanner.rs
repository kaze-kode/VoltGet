// SPDX-License-Identifier: AGPL-3.0-only
//! Development only: a stand-in malware scanner for QA of the states a real
//! scanner will not produce on demand.
//!
//! `VOLTGET_DEV_SCANNER=<verdict>[:<milliseconds>]`, where the verdict is
//! `clean`, `threat`, `failed`, `timeout`, `missing` or `unavailable`, and
//! the optional number is how long each scan takes (cancellation applies).
//! A release build never reads it: this module is not compiled there.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use voltget_app_api::scan::{Availability, Fault, Fut, MalwareScanner, ScanRequest, Verdict};

pub struct DevScanner {
    verdict: Verdict,
    available: bool,
    takes: Duration,
}

impl DevScanner {
    pub fn from_env() -> Option<Arc<dyn MalwareScanner>> {
        let spec = std::env::var("VOLTGET_DEV_SCANNER").ok()?;
        let (kind, ms) = spec.split_once(':').unwrap_or((spec.as_str(), "0"));
        let verdict = match kind {
            "clean" => Verdict::Clean,
            "threat" => Verdict::Threat { name: Some("VoltGet-QA:Simulated/Threat".into()), removed: false },
            "failed" => Verdict::Failed(Fault::ProcessFailed),
            "timeout" => Verdict::Failed(Fault::Timeout),
            "missing" => Verdict::Failed(Fault::Missing),
            "unavailable" => Verdict::Failed(Fault::Unavailable),
            _ => return None,
        };
        tracing::warn!(scanner = %spec, "development build: a simulated malware scanner is in use");
        Some(Arc::new(Self {
            available: kind != "unavailable",
            verdict,
            takes: Duration::from_millis(ms.parse().unwrap_or(0)),
        }))
    }
}

impl MalwareScanner for DevScanner {
    fn id(&self) -> &'static str {
        "dev"
    }

    fn availability(&self) -> Availability {
        Availability {
            name: "Simulated scanner (QA)".into(),
            available: self.available,
            problem: (!self.available).then(|| "Simulated: no scanner.".into()),
        }
    }

    fn scan<'a>(&'a self, req: ScanRequest<'a>) -> Fut<'a, Verdict> {
        Box::pin(async move {
            let started = std::time::Instant::now();
            while started.elapsed() < self.takes {
                if req.cancel.load(Ordering::SeqCst) {
                    return Verdict::Cancelled;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            self.verdict.clone()
        })
    }
}
