// SPDX-License-Identifier: AGPL-3.0-only
//! Experiment knobs (RC2 issue 11): environment overrides an A/B
//! measurement turns, read once when a download is prepared, never on the
//! write path. Compiled only with the `exp-knobs` feature, which nothing in
//! the product enables: without it every knob is the product's default and
//! no environment variable is read.
//!
//! - `VOLTGET_EXP_SPARSE=0|1`: new part files are made sparse (default 1,
//!   the product behaviour; `disk` module docs).
//! - `VOLTGET_EXP_CKPT_MS=<ms>`: the durable checkpoint's interval in place
//!   of `SessionConfig::checkpoint_interval`.
//! - `VOLTGET_EXP_CKPT_BYTES=<bytes>`: its byte trigger in place of
//!   `SessionConfig::checkpoint_bytes`; 0 is no byte trigger, which is
//!   also the product's default (`u64::MAX`).
//! - `VOLTGET_EXP_FLUSH_BUDGET_MS=<ms>`: the flush budget in place of
//!   `SessionConfig::checkpoint_flush_budget` (4000 ms); 0 turns it off,
//!   and the probe with it: the durable checkpoint by time only, as e3dcbae.
//! - `VOLTGET_EXP_PROBE_BYTES=<bytes>`: the probe in place of
//!   `SessionConfig::checkpoint_probe_bytes` (1 GiB, 1073741824).

use std::time::Duration;

use crate::session::SessionConfig;

/// The knobs in force for one download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Knobs {
    /// A new part file may be made sparse.
    pub sparse: bool,
    pub checkpoint_interval: Option<Duration>,
    /// `u64::MAX` for "no byte trigger".
    pub checkpoint_bytes: Option<u64>,
    /// `Duration::ZERO` for "no flush budget".
    pub flush_budget: Option<Duration>,
    pub probe_bytes: Option<u64>,
}

impl Knobs {
    /// The product: what every build without `exp-knobs` uses.
    pub const PRODUCT: Self = Self { sparse: true, checkpoint_interval: None, checkpoint_bytes: None, flush_budget: None, probe_bytes: None };

    /// The knobs for a download being prepared.
    pub fn read() -> Self {
        #[cfg(feature = "exp-knobs")]
        {
            let knobs = Self::parse(|k| std::env::var(k).ok());
            if knobs != Self::PRODUCT {
                tracing::info!(
                    sparse = knobs.sparse,
                    checkpoint_ms = ?knobs.checkpoint_interval.map(|d| d.as_millis()),
                    checkpoint_bytes = ?knobs.checkpoint_bytes,
                    flush_budget_ms = ?knobs.flush_budget.map(|d| d.as_millis()),
                    probe_bytes = ?knobs.probe_bytes,
                    "experiment knobs in force (exp-knobs build)"
                );
            }
            knobs
        }
        #[cfg(not(feature = "exp-knobs"))]
        {
            Self::PRODUCT
        }
    }

    /// The knobs `get` names; anything unset or unreadable is the product's.
    #[cfg_attr(not(feature = "exp-knobs"), allow(dead_code))]
    fn parse(get: impl Fn(&str) -> Option<String>) -> Self {
        let num = |k: &str| get(k).and_then(|v| v.trim().parse::<u64>().ok());
        Self {
            sparse: num("VOLTGET_EXP_SPARSE").is_none_or(|v| v != 0),
            checkpoint_interval: num("VOLTGET_EXP_CKPT_MS").map(Duration::from_millis),
            checkpoint_bytes: num("VOLTGET_EXP_CKPT_BYTES").map(|b| if b == 0 { u64::MAX } else { b }),
            flush_budget: num("VOLTGET_EXP_FLUSH_BUDGET_MS").map(Duration::from_millis),
            probe_bytes: num("VOLTGET_EXP_PROBE_BYTES"),
        }
    }

    /// Put the checkpoint knobs into a download's configuration.
    pub fn apply(&self, cfg: &mut SessionConfig) {
        if let Some(i) = self.checkpoint_interval {
            cfg.checkpoint_interval = i;
        }
        if let Some(b) = self.checkpoint_bytes {
            cfg.checkpoint_bytes = b;
        }
        if let Some(b) = self.flush_budget {
            cfg.checkpoint_flush_budget = b;
        }
        if let Some(p) = self.probe_bytes {
            cfg.checkpoint_probe_bytes = p;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
    }

    #[test]
    fn nothing_set_is_the_product() {
        assert_eq!(Knobs::parse(env(&[])), Knobs::PRODUCT);
        let mut cfg = SessionConfig::default();
        Knobs::PRODUCT.apply(&mut cfg);
        let d = SessionConfig::default();
        assert_eq!((cfg.checkpoint_interval, cfg.checkpoint_bytes), (d.checkpoint_interval, d.checkpoint_bytes));
        assert_eq!((cfg.checkpoint_flush_budget, cfg.checkpoint_probe_bytes), (d.checkpoint_flush_budget, d.checkpoint_probe_bytes));
    }

    #[test]
    fn the_knobs_override_sparse_and_the_checkpoint() {
        let k = Knobs::parse(env(&[("VOLTGET_EXP_SPARSE", "0"), ("VOLTGET_EXP_CKPT_MS", "5000"), ("VOLTGET_EXP_CKPT_BYTES", "0")]));
        assert_eq!(k, Knobs { sparse: false, checkpoint_interval: Some(Duration::from_secs(5)), checkpoint_bytes: Some(u64::MAX), ..Knobs::PRODUCT });
        let mut cfg = SessionConfig::default();
        k.apply(&mut cfg);
        assert_eq!((cfg.checkpoint_interval, cfg.checkpoint_bytes), (Duration::from_secs(5), u64::MAX));

        let k = Knobs::parse(env(&[("VOLTGET_EXP_SPARSE", "1"), ("VOLTGET_EXP_CKPT_BYTES", "1048576"), ("VOLTGET_EXP_CKPT_MS", "soon")]));
        assert_eq!(k, Knobs { sparse: true, checkpoint_interval: None, checkpoint_bytes: Some(1 << 20), ..Knobs::PRODUCT });
    }

    /// The flush budget's knobs: 0 is the budget off (time only, as
    /// e3dcbae), the probe's bytes as given; others untouched.
    #[test]
    fn the_knobs_set_the_flush_budget_and_the_probe() {
        let k = Knobs::parse(env(&[("VOLTGET_EXP_FLUSH_BUDGET_MS", "0")]));
        assert_eq!(k, Knobs { flush_budget: Some(Duration::ZERO), ..Knobs::PRODUCT });
        let mut cfg = SessionConfig::default();
        k.apply(&mut cfg);
        assert_eq!(cfg.checkpoint_flush_budget, Duration::ZERO);
        assert_eq!(cfg.checkpoint_probe_bytes, SessionConfig::default().checkpoint_probe_bytes);

        let k = Knobs::parse(env(&[("VOLTGET_EXP_FLUSH_BUDGET_MS", "750"), ("VOLTGET_EXP_PROBE_BYTES", "33554432")]));
        assert_eq!(k, Knobs { flush_budget: Some(Duration::from_millis(750)), probe_bytes: Some(32 << 20), ..Knobs::PRODUCT });
        let mut cfg = SessionConfig::default();
        k.apply(&mut cfg);
        assert_eq!((cfg.checkpoint_flush_budget, cfg.checkpoint_probe_bytes), (Duration::from_millis(750), 32 << 20));
        assert_eq!((cfg.checkpoint_interval, cfg.checkpoint_bytes), (Duration::from_secs(10), u64::MAX));
    }
}
