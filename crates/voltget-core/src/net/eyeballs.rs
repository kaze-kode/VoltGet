// SPDX-License-Identifier: AGPL-3.0-only
//! Happy Eyeballs v2 for TCP connects (RFC 8305, ENG-048).
//!
//! A host's addresses used to be tried one after another, each with the full
//! connect timeout: a dual-stack origin whose IPv6 path is broken (a router
//! that advertises IPv6 and drops it, a tunnel that went down) cost 15 s per
//! connection before IPv4 was even tried. Here the addresses are tried
//! staggered instead:
//!
//! * ordered by family, alternating, starting with the family the resolver
//!   put first (Windows sorts by RFC 6724), and with the address that last
//!   connected for this origin on this adapter first of all (§4; QUIC keeps
//!   the same memory, `quic::good_first`);
//! * one attempt starts, and the next one [`ATTEMPT_DELAY`] later, or at once
//!   when an attempt fails (§5);
//! * the first connection made wins and every other attempt is dropped,
//!   closing its socket;
//! * at most [`MAX_IN_FLIGHT`] attempts at once, each still bounded by the
//!   connect timeout.
//!
//! Only the TCP connection is raced. TLS and the HTTP handshake run on the
//! winner alone, so a healthy but slow handshake never sets off a second one.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::net::SocketAddr;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::interfaces::InterfaceId;
use crate::{Error, Result};

/// RFC 8305 §5's recommended Connection Attempt Delay.
pub(crate) const ATTEMPT_DELAY: Duration = Duration::from_millis(250);

/// Attempts racing at once: a host with many blackholed addresses does not
/// open a connection to each of them at the same time.
pub(crate) const MAX_IN_FLIGHT: usize = 4;

/// Origins whose winning address is remembered; the map starts over when full.
const MAX_REMEMBERED: usize = 1024;

type GoodKey = (InterfaceId, String, u16);

fn good() -> &'static Mutex<HashMap<GoodKey, SocketAddr>> {
    static G: OnceLock<Mutex<HashMap<GoodKey, SocketAddr>>> = OnceLock::new();
    G.get_or_init(Default::default)
}

/// `addr` connected for `host:port` on `iface`: it goes first next time.
pub(crate) fn note_connected(iface: InterfaceId, host: &str, port: u16, addr: SocketAddr) {
    let mut g = good().lock().unwrap();
    if g.len() >= MAX_REMEMBERED {
        g.clear();
    }
    g.insert((iface, host.to_ascii_lowercase(), port), addr);
}

/// `addrs` in the order they are tried for `host:port` on `iface`.
pub(crate) fn order(iface: InterfaceId, host: &str, port: u16, addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let known = good().lock().unwrap().get(&(iface, host.to_ascii_lowercase(), port)).copied();
    interleave(addrs, known)
}

/// RFC 8305 §4: alternate the families, starting with the first address's
/// (or `first`'s, when it is among them, which then leads).
fn interleave(mut addrs: Vec<SocketAddr>, first: Option<SocketAddr>) -> Vec<SocketAddr> {
    let mut seen = std::collections::HashSet::new();
    addrs.retain(|a| seen.insert(*a));
    if let Some(i) = first.and_then(|f| addrs.iter().position(|a| *a == f)) {
        let a = addrs.remove(i);
        addrs.insert(0, a);
    }
    let Some(lead) = addrs.first().map(SocketAddr::is_ipv6) else {
        return addrs;
    };
    let (mut same, mut other): (VecDeque<_>, VecDeque<_>) = addrs.into_iter().partition(|a| a.is_ipv6() == lead);
    let mut out = Vec::with_capacity(same.len() + other.len());
    loop {
        match (same.pop_front(), other.pop_front()) {
            (None, None) => return out,
            (a, b) => out.extend(a.into_iter().chain(b)),
        }
    }
}

/// What a race ends with: the winner and its address, and the addresses
/// whose attempts failed (the caller does not try them again for this
/// connection).
pub(crate) struct Won<T> {
    pub value: T,
    pub addr: SocketAddr,
    pub failed: Vec<SocketAddr>,
}

/// Race `attempt` over `addrs`, in order, staggered by `delay`: the first to
/// succeed wins, the others are dropped. `Err` with the last failure when
/// every attempt failed.
pub(crate) async fn race<T, F, Fut>(addrs: Vec<SocketAddr>, delay: Duration, attempt: F) -> Result<Won<T>>
where
    T: Send + 'static,
    F: Fn(SocketAddr) -> Fut,
    Fut: Future<Output = Result<T>> + Send + 'static,
{
    let mut queue: VecDeque<SocketAddr> = addrs.into();
    let mut set = tokio::task::JoinSet::new();
    let mut failed = Vec::new();
    let mut last_err: Option<Error> = None;
    let start = |set: &mut tokio::task::JoinSet<(SocketAddr, Result<T>)>, queue: &mut VecDeque<SocketAddr>| {
        if set.len() >= MAX_IN_FLIGHT {
            return;
        }
        if let Some(a) = queue.pop_front() {
            let fut = attempt(a);
            set.spawn(async move { (a, fut.await) });
        }
    };
    start(&mut set, &mut queue);
    loop {
        if set.is_empty() {
            if queue.is_empty() {
                return Err(last_err.unwrap_or_else(|| Error::Other("no address to connect to".into())));
            }
            start(&mut set, &mut queue);
        }
        let next_due = !queue.is_empty() && set.len() < MAX_IN_FLIGHT;
        tokio::select! {
            joined = set.join_next() => match joined {
                Some(Ok((addr, Ok(value)))) => return Ok(Won { value, addr, failed }),
                Some(Ok((addr, Err(e)))) => {
                    tracing::debug!(%addr, error = %e, "connect attempt failed");
                    failed.push(addr);
                    last_err = Some(e);
                    // A failure starts the next attempt at once (§5).
                    start(&mut set, &mut queue);
                }
                Some(Err(e)) => last_err = Some(Error::Other(format!("connect attempt panicked: {e}"))),
                None => {}
            },
            _ = tokio::time::sleep(delay), if next_due => start(&mut set, &mut queue),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::time::Instant;

    fn v4(n: u8) -> SocketAddr {
        SocketAddr::from(([192, 0, 2, n], 443))
    }
    fn v6(n: u16) -> SocketAddr {
        SocketAddr::from(([0x2001, 0xdb8, 0, 0, 0, 0, 0, n], 443))
    }

    #[test]
    fn families_alternate_starting_with_the_resolvers_first() {
        assert_eq!(interleave(vec![v6(1), v6(2), v6(3), v4(1), v4(2)], None), vec![v6(1), v4(1), v6(2), v4(2), v6(3)]);
        assert_eq!(interleave(vec![v4(1), v4(2), v6(1)], None), vec![v4(1), v6(1), v4(2)]);
        assert_eq!(interleave(vec![v4(1), v4(2)], None), vec![v4(1), v4(2)], "one family keeps its order");
        assert_eq!(interleave(vec![v6(1), v4(1), v6(1)], None), vec![v6(1), v4(1)], "no address twice");
        assert_eq!(interleave(vec![], None), vec![]);
    }

    #[test]
    fn the_address_that_connected_last_leads_and_sets_the_family() {
        assert_eq!(interleave(vec![v6(1), v6(2), v4(1), v4(2)], Some(v4(2))), vec![v4(2), v6(1), v4(1), v6(2)]);
        // Not among them any more (the DNS answer changed): the resolver's order.
        assert_eq!(interleave(vec![v6(1), v4(1)], Some(v4(9))), vec![v6(1), v4(1)]);
        let iface = InterfaceId::new(73_001);
        note_connected(iface, "Dual.Example", 443, v4(1));
        assert_eq!(order(iface, "dual.example", 443, vec![v6(1), v4(1)]), vec![v4(1), v6(1)]);
        assert_eq!(order(InterfaceId::new(73_002), "dual.example", 443, vec![v6(1), v4(1)]), vec![v6(1), v4(1)], "per adapter");
    }

    /// The blackholed-IPv6 case: the first address never answers, and the
    /// second connects 250 ms later instead of after the 15 s timeout.
    #[tokio::test(start_paused = true)]
    async fn a_blackholed_first_address_costs_one_attempt_delay_not_a_timeout() {
        let t0 = Instant::now();
        let won = race(vec![v6(1), v4(1)], ATTEMPT_DELAY, |a| async move {
            if a.is_ipv6() {
                tokio::time::sleep(Duration::from_secs(15)).await;
                Err(Error::Timeout(Duration::from_secs(15)))
            } else {
                tokio::time::sleep(Duration::from_millis(20)).await;
                Ok(a)
            }
        })
        .await
        .unwrap();
        assert_eq!(won.value, v4(1));
        assert_eq!(t0.elapsed(), ATTEMPT_DELAY + Duration::from_millis(20));
        assert!(won.failed.is_empty(), "the blackholed attempt was dropped, not failed");
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_attempt_starts_the_next_at_once() {
        let t0 = Instant::now();
        let won = race(vec![v6(1), v4(1)], ATTEMPT_DELAY, |a| async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            if a.is_ipv6() { Err(Error::Io(std::io::ErrorKind::ConnectionRefused.into())) } else { Ok(a) }
        })
        .await
        .unwrap();
        assert_eq!((won.value, won.failed), (v4(1), vec![v6(1)]));
        assert_eq!(t0.elapsed(), Duration::from_millis(10), "no attempt delay after a failure");
    }

    #[tokio::test(start_paused = true)]
    async fn a_fast_first_address_starts_nothing_else() {
        let started = Arc::new(AtomicUsize::new(0));
        let s = started.clone();
        let won = race(vec![v6(1), v4(1), v6(2)], ATTEMPT_DELAY, move |a| {
            s.fetch_add(1, Ordering::SeqCst);
            async move {
                tokio::time::sleep(Duration::from_millis(30)).await;
                Ok(a)
            }
        })
        .await
        .unwrap();
        assert_eq!(won.value, v6(1));
        assert_eq!(started.load(Ordering::SeqCst), 1, "one connection, as before");
    }

    #[tokio::test(start_paused = true)]
    async fn every_attempt_failing_returns_the_last_failure() {
        let r = race(vec![v6(1), v4(1)], ATTEMPT_DELAY, |a| async move {
            Err::<SocketAddr, _>(Error::Other(format!("refused {a}")))
        })
        .await;
        match r {
            Err(Error::Other(m)) => assert!(m.contains("192.0.2.1"), "{m}"),
            other => panic!("{:?}", other.map(|w| w.addr)),
        }
        let empty = race(Vec::new(), ATTEMPT_DELAY, |a| async move { Ok(a) }).await;
        assert!(empty.is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn attempts_in_flight_are_bounded() {
        let live = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let (l, p) = (live.clone(), peak.clone());
        let addrs: Vec<SocketAddr> = (1..=10).map(v4).collect();
        let t0 = Instant::now();
        let r = race(addrs, ATTEMPT_DELAY, move |_| {
            let (l, p) = (l.clone(), p.clone());
            async move {
                let now = l.fetch_add(1, Ordering::SeqCst) + 1;
                p.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(15)).await;
                l.fetch_sub(1, Ordering::SeqCst);
                Err::<SocketAddr, _>(Error::Timeout(Duration::from_secs(15)))
            }
        })
        .await;
        assert!(r.is_err());
        assert_eq!(peak.load(Ordering::SeqCst), MAX_IN_FLIGHT);
        // Ten blackholed addresses, four at a time: three rounds of the
        // timeout (plus the stagger), not ten.
        assert!(t0.elapsed() < Duration::from_secs(46), "{:?}", t0.elapsed());
    }
}
