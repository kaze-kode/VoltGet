// SPDX-License-Identifier: AGPL-3.0-only
//! Deadlines origins have set: a `429` or `503` with `Retry-After` says when
//! this client may ask again.
//!
//! A session honours one while it runs (`target_connections` parks the
//! link until it passes). It is kept here as well, for the process, so that
//! a session starting while one is in force — a download resumed after a
//! pause, a retry, a second download from the same origin — does not ask
//! early either: its probe sits a short wait out ([`PROBE_SITS_OUT`]) and
//! answers a longer one with the time left instead of sending a request
//! (`Error::ThrottledTooLong`, which the retry layer honours), and its links
//! start parked. RC1 forgot the deadline with the session that was
//! told it: a download paused and resumed inside a `Retry-After` probed the
//! origin a second early.
//!
//! Per adapter (the origin told that address) and origin (scheme, host,
//! port). Nothing is persisted, and nothing here can shorten a deadline: a
//! later answer only ever extends it.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::interfaces::InterfaceId;

type Key = (InterfaceId, String, String, u16);

/// The longest wait a probe sits out before asking; a longer one ends the
/// probe with `ThrottledTooLong` and the time left.
pub(crate) const PROBE_SITS_OUT: Duration = Duration::from_secs(15);

/// Origins remembered at once; expired deadlines are dropped first.
const MAX_KEPT: usize = 1024;

fn deadlines() -> &'static Mutex<HashMap<Key, Instant>> {
    static D: OnceLock<Mutex<HashMap<Key, Instant>>> = OnceLock::new();
    D.get_or_init(Default::default)
}

fn origin(uri: &http::Uri) -> Option<(String, String, u16)> {
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    let host = uri.host()?.to_ascii_lowercase();
    let port = uri.port_u16().unwrap_or(if scheme == "https" { 443 } else { 80 });
    Some((scheme, host, port))
}

fn key(iface: InterfaceId, uri: &http::Uri) -> Option<Key> {
    let (scheme, host, port) = origin(uri)?;
    Some((iface, scheme, host, port))
}

/// When each origin last delivered bytes to each network, for the process.
/// A `429` or `503` from an origin that is serving this network — this
/// download a moment ago, or another download — is the origin being busy,
/// not gone (W2 F14/F16): the download's only path waits as told instead of
/// being benched by a run of refusals (`LinkState::origin_served_at`), and
/// the retry layer does not spend its attempts on them. Same keys and bound
/// as the deadlines; nothing is persisted.
fn served() -> &'static Mutex<HashMap<Key, Instant>> {
    static S: OnceLock<Mutex<HashMap<Key, Instant>>> = OnceLock::new();
    S.get_or_init(Default::default)
}

/// The origin of `uri` delivered bytes to `iface` at `at`.
pub(crate) fn note_served(iface: InterfaceId, uri: &http::Uri, at: Instant) {
    let Some(k) = key(iface, uri) else { return };
    remember_served(&mut served().lock().unwrap(), k, at, MAX_KEPT);
}

/// Record `at` for `k` in a map of at most `cap` entries, never moving one
/// back in time. A full map forgets the oldest delivery: the least evidence
/// that its origin is serving anyone now.
fn remember_served(s: &mut HashMap<Key, Instant>, k: Key, at: Instant, cap: usize) {
    if s.len() >= cap && !s.contains_key(&k) {
        if let Some(oldest) = s.iter().min_by_key(|(_, t)| **t).map(|(k, _)| k.clone()) {
            s.remove(&oldest);
        }
    }
    let t = s.entry(k).or_insert(at);
    *t = (*t).max(at);
}

/// When the origin of `uri` last delivered bytes to `iface` in this process.
pub(crate) fn last_served(iface: InterfaceId, uri: &http::Uri) -> Option<Instant> {
    let k = key(iface, uri)?;
    served().lock().unwrap().get(&k).copied()
}

/// Whether the origin of `uri` delivered bytes to any network of this
/// process within `within` before `now`: the retry layer's evidence, which
/// does not know the network an attempt used.
pub fn served_within(uri: &http::Uri, within: Duration, now: Instant) -> bool {
    let Some(o) = origin(uri) else { return false };
    served()
        .lock()
        .unwrap()
        .iter()
        .any(|((_, s, h, p), t)| (s, h, *p) == (&o.0, &o.1, o.2) && now.saturating_duration_since(*t) < within)
}

/// The origin of `uri` told `iface` not to ask again before `until`.
pub(crate) fn note(iface: InterfaceId, uri: &http::Uri, until: Instant) {
    let Some(k) = key(iface, uri) else { return };
    keep(&mut deadlines().lock().unwrap(), k, until, Instant::now(), MAX_KEPT);
}

/// Record `until` for `k` in a map of at most `cap` deadlines, never
/// shortening one already there. A full map drops what has expired, then the
/// deadline that ends soonest — the newcomer itself when it would (ENG-096):
/// dropping the newcomer whatever its length let the origin that had just
/// answered be asked again early.
fn keep(d: &mut HashMap<Key, Instant>, k: Key, until: Instant, now: Instant, cap: usize) {
    if d.len() >= cap && !d.contains_key(&k) {
        d.retain(|_, t| *t > now);
        if d.len() >= cap {
            let soonest = d.iter().min_by_key(|(_, t)| **t).map(|(k, t)| (k.clone(), *t));
            match soonest {
                Some((old, t)) if t < until => {
                    d.remove(&old);
                }
                _ => return,
            }
        }
    }
    let t = d.entry(k).or_insert(until);
    *t = (*t).max(until);
}

/// When `iface` may ask the origin of `uri` again, if a deadline it set is
/// still in force at `now`.
/// Whether the origin told `iface`'s address to wait before asking `uri`
/// again, and the wait is not over: nothing optional (the Add dialog's
/// prefetch, ENG-017) is sent then.
pub fn held_off(iface: InterfaceId, uri: &http::Uri) -> bool {
    until(iface, uri, Instant::now()).is_some()
}

pub(crate) fn until(iface: InterfaceId, uri: &http::Uri, now: Instant) -> Option<Instant> {
    let k = key(iface, uri)?;
    let mut d = deadlines().lock().unwrap();
    match d.get(&k).copied() {
        Some(t) if t > now => Some(t),
        Some(_) => {
            d.remove(&k);
            None
        }
        None => None,
    }
}

/// The wait left before `until`, rounded up to the second the header
/// counts in, so a retry scheduled from it is never early.
pub(crate) fn wait_until(until: Instant, now: Instant) -> Duration {
    let left = until.saturating_duration_since(now);
    Duration::from_secs(left.as_secs() + u64::from(left.subsec_nanos() > 0))
}

/// Forget every deadline, and every origin's last delivery (tests).
#[doc(hidden)]
pub fn forget_all() {
    deadlines().lock().unwrap().clear();
    served().lock().unwrap().clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deadline_holds_per_adapter_and_origin_and_only_grows() {
        let now = Instant::now();
        let (a, b) = (InterfaceId::new(71_001), InterfaceId::new(71_002));
        let uri: http::Uri = "https://Deadline.Example/file.bin".parse().unwrap();
        let same: http::Uri = "https://deadline.example:443/other".parse().unwrap();
        let other: http::Uri = "https://deadline.example:8443/file.bin".parse().unwrap();
        assert_eq!(until(a, &uri, now), None);
        note(a, &uri, now + Duration::from_secs(10));
        assert_eq!(until(a, &same, now), Some(now + Duration::from_secs(10)), "the origin, not the path");
        assert_eq!(until(b, &uri, now), None, "told one address, not another");
        assert_eq!(until(a, &other, now), None, "another port is another origin");
        note(a, &uri, now + Duration::from_secs(2));
        assert_eq!(until(a, &uri, now), Some(now + Duration::from_secs(10)), "never shortened");
        assert_eq!(until(a, &uri, now + Duration::from_secs(11)), None, "passed");
        assert_eq!(wait_until(now + Duration::from_millis(1100), now), Duration::from_secs(2), "rounded up");
        assert_eq!(wait_until(now, now + Duration::from_secs(1)), Duration::ZERO);
    }

    /// ENG-096: a full map made room by dropping the *new* deadline, so the
    /// origin that had just answered was asked again early. It now gives up
    /// the one that ends soonest, which costs least to forget.
    #[test]
    fn a_full_map_forgets_the_soonest_deadline_not_the_newest() {
        let now = Instant::now();
        let k = |n: u32| (InterfaceId::new(72_000 + n), "https".to_string(), "full.example".to_string(), 443);
        let mut d = HashMap::new();
        for n in 0..4 {
            keep(&mut d, k(n), now + Duration::from_secs(10 + u64::from(n)), now, 4);
        }
        keep(&mut d, k(9), now + Duration::from_secs(60), now, 4);
        assert_eq!(d.len(), 4, "still bounded");
        assert_eq!(d.get(&k(9)), Some(&(now + Duration::from_secs(60))), "the newest is kept");
        assert!(!d.contains_key(&k(0)), "the soonest to end is the one forgotten");
        // A newcomer that would end before every kept one is the soonest itself.
        keep(&mut d, k(8), now + Duration::from_secs(1), now, 4);
        assert!(!d.contains_key(&k(8)));
        assert_eq!(d.len(), 4);
        // Expired ones still go first.
        keep(&mut d, k(7), now + Duration::from_secs(5), now + Duration::from_secs(12), 4);
        assert_eq!(d.get(&k(7)), Some(&(now + Duration::from_secs(5))));
    }

    /// F14/F16: what an origin delivered is kept per network and origin, for
    /// any download of the process; the retry layer asks about any network.
    #[test]
    fn a_delivery_is_kept_per_network_and_origin_and_seen_from_any_network() {
        let now = Instant::now();
        let (a, b) = (InterfaceId::new(73_001), InterfaceId::new(73_002));
        let uri: http::Uri = "https://Served.Example/one.bin".parse().unwrap();
        let same: http::Uri = "https://served.example:443/two.bin".parse().unwrap();
        let other: http::Uri = "https://served.example:8443/one.bin".parse().unwrap();
        assert_eq!(last_served(a, &uri), None);
        note_served(a, &uri, now);
        assert_eq!(last_served(a, &same), Some(now), "the origin, not the path");
        assert_eq!(last_served(b, &uri), None, "served one network, not another");
        assert_eq!(last_served(a, &other), None, "another port is another origin");
        // An `Instant` that far back exists once the machine has been up that long.
        if let Some(earlier) = now.checked_sub(Duration::from_secs(5)) {
            note_served(a, &uri, earlier);
            assert_eq!(last_served(a, &uri), Some(now), "never moved back");
        }
        assert!(served_within(&same, Duration::from_secs(60), now + Duration::from_secs(30)), "any network");
        assert!(!served_within(&same, Duration::from_secs(60), now + Duration::from_secs(61)), "too long ago");
        assert!(!served_within(&other, Duration::from_secs(60), now));
    }

    #[test]
    fn a_full_served_map_forgets_the_oldest_delivery() {
        let now = Instant::now();
        let k = |n: u32| (InterfaceId::new(74_000 + n), "https".to_string(), "busy.example".to_string(), 443);
        let mut s = HashMap::new();
        for n in 0..4 {
            remember_served(&mut s, k(n), now + Duration::from_secs(u64::from(n)), 4);
        }
        remember_served(&mut s, k(9), now + Duration::from_secs(10), 4);
        assert_eq!(s.len(), 4, "still bounded");
        assert!(!s.contains_key(&k(0)), "the oldest delivery is the one forgotten");
        assert_eq!(s.get(&k(9)), Some(&(now + Duration::from_secs(10))));
    }
}
