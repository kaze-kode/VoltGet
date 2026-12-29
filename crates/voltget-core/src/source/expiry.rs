// SPDX-License-Identifier: AGPL-3.0-only
//! When to ask for a new link before the one in use is refused: the
//! proactive refresh decision, pure and deterministic.
//!
//! A refresh is normally started by evidence (a network turned away, see
//! the session's `refresh_source`). A link that says when it expires
//! ([`super::classify::expires_at`], carried as [`super::Resolved::expires_in`])
//! can be refreshed *ahead* of that, so a healthy transfer never stalls on
//! an expired link. The rules:
//!
//! * **No expiry, no proactive refresh.** A link that names no expiry is
//!   refreshed only when a server turns it away, as before.
//! * **An implausible expiry is ignored.** A lifetime under
//!   [`UNTRUSTED_BELOW`] when the link was obtained is a clock disagreement
//!   or a link already gone; planning on it would loop. Refusal-driven
//!   refresh still covers it.
//! * **Lead time.** The refresh is due a fifth of the link's lifetime
//!   before it expires, never less than [`MIN_LEAD`] nor more than
//!   [`MAX_LEAD`] ahead.
//! * **Jitter.** Up to a quarter of the lead earlier still, taken from a
//!   seed (a network's id, say), so links obtained together on several
//!   networks do not all refresh in the same instant.
//! * **Never before half the lifetime.** However short the link, it is used
//!   for at least half of its life: refreshes are at most twice as frequent
//!   as links expire, never a tight loop.
//!
//! What the caller still owns (the session): one refresh per link at a
//! time, the old link kept working until the new one is verified
//! ([`super::verify_source`]) and healthy links untouched.

use std::time::Duration;

/// The least lead time ahead of expiry.
pub const MIN_LEAD: Duration = Duration::from_secs(30);
/// The most lead time ahead of expiry.
pub const MAX_LEAD: Duration = Duration::from_secs(5 * 60);
/// A lifetime shorter than this, at the moment the link was obtained, is not
/// planned on.
pub const UNTRUSTED_BELOW: Duration = Duration::from_secs(5);

/// How long after a link was obtained to ask for its replacement, given the
/// lifetime it said it had then (`expires_in`) and a `seed` for jitter.
/// `None`: never proactively (no expiry, or one not worth trusting).
pub fn refresh_after(expires_in: Option<Duration>, seed: u64) -> Option<Duration> {
    let life = expires_in?;
    if life < UNTRUSTED_BELOW {
        return None;
    }
    let lead = (life / 5).clamp(MIN_LEAD, MAX_LEAD);
    let span = (lead / 4).as_millis() as u64;
    let jitter = Duration::from_millis(if span == 0 { 0 } else { mix(seed) % (span + 1) });
    let at = life.saturating_sub(lead + jitter);
    Some(at.max(life / 2))
}

/// Whether a link obtained `elapsed` ago, with `expires_in` then, is due to
/// be replaced now.
pub fn refresh_due(expires_in: Option<Duration>, elapsed: Duration, seed: u64) -> bool {
    refresh_after(expires_in, seed).is_some_and(|at| elapsed >= at)
}

/// SplitMix64: a seed spread over its whole range.
fn mix(seed: u64) -> u64 {
    let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: fn(u64) -> Duration = Duration::from_secs;

    #[test]
    fn a_link_with_no_expiry_is_never_refreshed_ahead() {
        for seed in 0..100 {
            assert_eq!(refresh_after(None, seed), None);
            assert!(!refresh_due(None, S(1_000_000), seed));
        }
    }

    #[test]
    fn an_implausible_lifetime_is_not_planned_on() {
        for life in [Duration::ZERO, Duration::from_millis(1), S(4)] {
            assert_eq!(refresh_after(Some(life), 7), None, "{life:?}");
        }
        assert!(refresh_after(Some(UNTRUSTED_BELOW), 7).is_some());
    }

    #[test]
    fn the_lead_is_a_fifth_of_the_life_within_its_bounds() {
        // Five minutes: the lead is a fifth, 60 s; jitter up to 15 s.
        let five = refresh_after(Some(S(300)), 0).unwrap();
        assert!(five <= S(240) && five >= S(240) - Duration::from_secs(15), "{five:?}");
        // Two minutes: the 30 s floor applies, jitter up to 7.5 s.
        let two = refresh_after(Some(S(120)), 3).unwrap();
        assert!(two <= S(90) && two >= Duration::from_millis(82_500), "{two:?}");
        // A day: the lead is capped at five minutes, jitter up to 75 s.
        let day = refresh_after(Some(S(86_400)), 9).unwrap();
        assert!(day <= S(86_100) && day >= S(86_025), "{day:?}");
    }

    #[test]
    fn a_short_link_is_used_for_at_least_half_its_life() {
        for life in [5u64, 10, 30, 45, 59] {
            for seed in 0..50 {
                let at = refresh_after(Some(S(life)), seed).unwrap();
                assert!(at >= S(life) / 2 && at < S(life), "{life}s seed {seed}: {at:?}");
            }
        }
    }

    #[test]
    fn jitter_spreads_networks_and_is_deterministic() {
        let at: std::collections::BTreeSet<Duration> = (0..32).map(|seed| refresh_after(Some(S(3600)), seed).unwrap()).collect();
        assert!(at.len() > 16, "seeds spread the refresh: {at:?}");
        assert!(at.iter().all(|a| *a <= S(3600) - S(300) && *a >= S(3600) - S(375)));
        assert_eq!(refresh_after(Some(S(3600)), 42), refresh_after(Some(S(3600)), 42));
    }

    #[test]
    fn always_before_expiry_with_at_least_the_lead_or_half_the_life_left() {
        for life in (5..20_000u64).step_by(37) {
            for seed in [1u64, 2, 99] {
                let at = refresh_after(Some(S(life)), seed).unwrap();
                let left = S(life) - at;
                let lead = (S(life) / 5).clamp(MIN_LEAD, MAX_LEAD);
                assert!(at < S(life), "{life}: {at:?}");
                assert!(left >= lead.min(S(life) / 2) && left <= lead + lead / 4 + Duration::from_millis(1), "{life}s seed {seed}: {left:?} left, lead {lead:?}");
            }
        }
    }

    #[test]
    fn due_is_after_the_planned_moment() {
        let at = refresh_after(Some(S(600)), 5).unwrap();
        assert!(!refresh_due(Some(S(600)), at - Duration::from_millis(1), 5));
        assert!(refresh_due(Some(S(600)), at, 5));
    }
}
