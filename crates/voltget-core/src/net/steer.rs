// SPDX-License-Identifier: AGPL-3.0-only
//! Address spreading (77): which of a host's addresses a download's
//! connections go to.
//!
//! A name often resolves to several addresses, and they need not serve this
//! client alike. Measured on dl.google.com (77 `b6\addr1`, `b6\addr2`,
//! `b6\pin1`, GUI sitting n77a): of the four addresses of one answer a fast
//! one gave ~9 MB/s to one connection and 10-12 to eight, a slow one ~3.5 to
//! one and 4-6 to eight (the answer's slow addresses sharing that cap), and
//! which ones were fast changed within two hours. Happy Eyeballs' memory
//! (`eyeballs`, RFC 8305 §4) sent every connection of a download to one
//! address, the one that last connected: c19 pinned to a slow one took
//! 2.3-3.3x as long as pinned to a fast one.
//!
//! So a download's connections are spread over the addresses of the answer
//! (the leading family, in Happy Eyeballs' order): each new connection goes
//! to the address with the fewest so far, the answer's order breaking ties,
//! counted when it is chosen so that connections opened together spread
//! too. Nothing is measured or chosen. The scheduler already gives the
//! remaining work to the connections that deliver it (77 `d1`: new
//! connections moved to the fast address 1 s in took 65-67 % of the bytes
//! and finished as fast as starting there), and an address the server caps
//! on its own adds its cap instead of being bet on. An address a connection
//! chosen for it could not reach (it failed, or another address won the
//! race) gets no more.
//!
//! Choosing addresses from early measurements was tried and rejected (77
//! `d1` scout and pick, `d2`/`d3` select, `addr/PREREG-select.md`): what a
//! connection receives early depends on the work the scheduler has given it,
//! not only on its address, and a fast address seen idle was dropped.
//!
//! The file stays one file. Nothing is spread until the session says a
//! validator (a strong `ETag` or `Last-Modified`) holds the file's identity
//! ([`Steer::spread_from`]), and then from the address the probe's answer
//! came from, the anchor. A part from any other address is taken only when
//! it carries that validator itself: one that does not (another version, or
//! a server farm whose machines name the same bytes differently) is not
//! taken, the range is asked for again, and from then on the host is pinned
//! to the anchor ([`Steer::withdrawn`]); the download fails only when the
//! anchor disagrees too, as c19 did. So with any other answer from another
//! address (no such file there, a redirect, a refusal of ranges, a failure),
//! but 429 and 503, which hold the whole host. A download prepared without a
//! held probe is anchored by its first part that carries the validator.
//! Happy Eyeballs' memory, shared by the process, is left to connections
//! that are not spread.
//!
//! Nothing else changes: the number of connections is still the
//! controller's, requests still pass the host's pacing gate (429 and
//! Retry-After hold the host whatever address answered), TLS still verifies
//! the host's name, and every response is still checked against the file's
//! validators; only addresses the resolver gave for the name are used. A
//! refusal or failure from the host (4xx but a login's challenge, 5xx) stops
//! the spreading: from then on new connections go to the anchor first, as
//! c19's would have, and an address is never sought because the host
//! refused. Only direct TCP
//! connections are spread (no proxy, no integrated sign-in pool, no QUIC,
//! never FTP's `connect_raw`).

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Mutex;

/// The spreading of an adapter's connections (an `InterfaceClient`'s).
/// (c20's measurement modes, `VOLTGET_EXP_STEER` off/force under feature
/// `exp-addr-pin`, stay on `perf/c20-spread-ctl`.)
#[derive(Default)]
pub(crate) struct Steer {
    hosts: Mutex<HashMap<(String, u16), Host>>,
}

#[derive(Default)]
struct Host {
    /// Connections to the host per address, each counted when its address
    /// was chosen (or, not chosen, when it was made).
    made: HashMap<SocketAddr, u64>,
    /// Addresses a connection chosen for could not reach: no more go there.
    missed: HashSet<SocketAddr>,
    /// The address the probe's answer came from, once the session lets the
    /// host's connections spread ([`Steer::spread_from`]).
    anchor: Option<SocketAddr>,
    /// A part from another address did not carry the file's validator: new
    /// connections go to the anchor, idle ones elsewhere are not used, and
    /// this many more such parts (one per connection elsewhere then, each
    /// with at most one request in flight) are asked for again.
    pinned: Option<u64>,
    /// A refusal or failure from the host: no more spreading.
    frozen: bool,
    /// The last answer listed the anchor.
    anchor_listed: bool,
}

/// Where a new connection to a host goes first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Pick {
    pub first: SocketAddr,
}

impl Steer {
    fn key(host: &str, port: u16) -> (String, u16) {
        (host.to_ascii_lowercase(), port)
    }

    /// Where a new connection to `host:port` goes first, of `ordered` (the
    /// addresses in Happy Eyeballs' order), counted there now: spread, the
    /// address of the leading family with the fewest; pinned or frozen, the
    /// anchor wherever the answer lists it. `None`: Happy Eyeballs' order
    /// stands (not let spread, fewer than two addresses of the leading
    /// family, every address missed, or the anchor not listed).
    pub(crate) fn choose(&self, host: &str, port: u16, ordered: &[SocketAddr]) -> Option<Pick> {
        let lead_v6 = ordered.first()?.is_ipv6();
        let family: Vec<SocketAddr> = ordered.iter().copied().filter(|a| a.is_ipv6() == lead_v6).collect();
        let mut hosts = self.hosts.lock().unwrap();
        let h = hosts.entry(Self::key(host, port)).or_default();
        let anchor = h.anchor?;
        h.anchor_listed = ordered.contains(&anchor);
        let first = if h.pinned.is_some() || h.frozen {
            h.anchor_listed.then_some(anchor)?
        } else if family.len() < 2 {
            return None;
        } else {
            // The address with the fewest connections; `min_by_key` keeps
            // the first of equals, so the answer's order breaks ties.
            family.iter().copied().filter(|a| !h.missed.contains(a)).min_by_key(|a| h.made.get(a).copied().unwrap_or(0))?
        };
        *h.made.entry(first).or_default() += 1;
        Some(Pick { first })
    }

    /// A direct connection to `host:port` was made to `won`, chosen for
    /// `picked` (`None`: not spread).
    pub(crate) fn connected(&self, host: &str, port: u16, picked: Option<SocketAddr>, won: SocketAddr) {
        let mut hosts = self.hosts.lock().unwrap();
        let h = hosts.entry(Self::key(host, port)).or_default();
        match picked {
            Some(p) if p == won => {}
            Some(p) => {
                Self::missed_in(h, p);
                *h.made.entry(won).or_default() += 1;
            }
            None => *h.made.entry(won).or_default() += 1,
        }
    }

    /// A connection chosen for `picked` was not made at all.
    pub(crate) fn missed(&self, host: &str, port: u16, picked: SocketAddr) {
        if let Some(h) = self.hosts.lock().unwrap().get_mut(&Self::key(host, port)) {
            Self::missed_in(h, picked);
        }
    }

    fn missed_in(h: &mut Host, p: SocketAddr) {
        if let Some(n) = h.made.get_mut(&p) {
            *n = n.saturating_sub(1);
        }
        h.missed.insert(p);
    }

    /// The session's word that a validator holds the file's identity on
    /// `host:port`, whose probe was answered from `anchor`: from now on its
    /// connections spread. Only the first word counts.
    pub(crate) fn spread_from(&self, host: &str, port: u16, anchor: SocketAddr) {
        let mut hosts = self.hosts.lock().unwrap();
        let h = hosts.entry(Self::key(host, port)).or_default();
        if h.anchor.is_none() {
            // No host or address in the log (link_refusal: nothing that
            // identifies the resource or the machine).
            tracing::info!("address spreading: on");
            h.anchor = Some(anchor);
        }
    }

    /// A 2xx from `dest` for `host:port` did not carry the file's validator.
    /// True when the host's connections are spread and `dest` is not the
    /// anchor: the part is not taken but asked for again, and the host is
    /// pinned to the anchor. False (the caller fails as c19 did) otherwise,
    /// and once as many parts were asked for again as there were connections
    /// elsewhere when it was pinned.
    pub(crate) fn withdrawn(&self, host: &str, port: u16, dest: SocketAddr) -> bool {
        let mut hosts = self.hosts.lock().unwrap();
        let Some(h) = hosts.get_mut(&Self::key(host, port)) else { return false };
        let Some(anchor) = h.anchor.filter(|a| *a != dest) else { return false };
        let left = h.pinned.get_or_insert_with(|| {
            let elsewhere = h.made.iter().filter(|(a, _)| **a != anchor).map(|(_, n)| *n).sum();
            tracing::info!("address spreading: a part did not carry the file's validator; pinned to the probe's address");
            elsewhere
        });
        if *left == 0 {
            return false;
        }
        *left -= 1;
        true
    }

    /// For a pool checkout on `host:port`: the addresses whose idle
    /// connections may be used (`None`: any). The anchor alone once pinned,
    /// while the answer lists it and it was not missed (else a connection
    /// just made elsewhere would be closed at each request's end).
    pub(crate) fn keep(&self, host: &str, port: u16) -> Option<Vec<SocketAddr>> {
        let hosts = self.hosts.lock().unwrap();
        let h = hosts.get(&Self::key(host, port))?;
        let a = h.anchor?;
        (h.pinned.is_some() && h.anchor_listed && !h.missed.contains(&a)).then(|| vec![a])
    }

    /// A response head from the host. A refusal or failure (4xx but a
    /// login's challenge, 5xx) stops the spreading for it: an address is
    /// never sought or left because the host refused or failed.
    pub(crate) fn answered(&self, host: &str, port: u16, status: u16) {
        if (100..400).contains(&status) || status == 401 || status == 407 {
            return;
        }
        let mut hosts = self.hosts.lock().unwrap();
        let h = hosts.entry(Self::key(host, port)).or_default();
        if !h.frozen && h.anchor.is_some() {
            tracing::info!(status, "address spreading: stopped by the host's answer");
        }
        h.frozen = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(n: u8) -> SocketAddr {
        SocketAddr::from(([10, 77, 0, n], 443))
    }

    fn v6(n: u16) -> SocketAddr {
        SocketAddr::from(([0x2001, 0xdb8, 0, 0, 0, 0, 0, n], 443))
    }

    /// Lets `host` spread, anchored at `anchor`, as the session does.
    fn spreading(host: &str, anchor: SocketAddr) -> Steer {
        let s = Steer::default();
        s.spread_from(host, 443, anchor);
        s
    }

    /// Makes a connection as the client would, to the address chosen.
    fn open(s: &Steer, host: &str, ordered: &[SocketAddr]) -> SocketAddr {
        let first = s.choose(host, 443, ordered).unwrap().first;
        s.connected(host, 443, Some(first), first);
        first
    }

    #[test]
    fn nothing_spreads_before_the_session_lets_it_or_with_one_address() {
        let s = Steer::default();
        assert_eq!(s.choose("new.test", 443, &[a(1), a(2)]), None, "no validator vouched yet: c19's order");
        let s = spreading("one.test", a(1));
        assert_eq!(s.choose("one.test", 443, &[a(1)]), None);
    }

    #[test]
    fn connections_opened_together_go_one_per_address_fewest_first() {
        let s = spreading("four.test", a(1));
        let ord = [a(1), a(2), a(3), a(4)];
        // The probe's connection, made before the session let it spread.
        s.connected("four.test", 443, None, a(1));
        // Eight chosen at once, none made yet: each counted when chosen.
        let got: Vec<SocketAddr> = (0..8).map(|_| s.choose("four.test", 443, &ord).unwrap().first).collect();
        assert_eq!(got, [a(2), a(3), a(4), a(1), a(2), a(3), a(4), a(1)]);
        assert_eq!(s.keep("four.test", 443), None, "idle connections anywhere are used");
    }

    #[test]
    fn an_address_a_chosen_connection_could_not_reach_gets_no_more() {
        let s = spreading("lost.test", a(1));
        let ord = [a(1), a(2), a(3)];
        assert_eq!(open(&s, "lost.test", &ord), a(1));
        // a(2) chosen; Happy Eyeballs connected a(1) instead (a(2) failed or
        // lost the race).
        let p = s.choose("lost.test", 443, &ord).unwrap().first;
        assert_eq!(p, a(2));
        s.connected("lost.test", 443, Some(p), a(1));
        // a(3) chosen, and not made at all.
        let p = s.choose("lost.test", 443, &ord).unwrap().first;
        assert_eq!(p, a(3));
        s.missed("lost.test", 443, p);
        assert_eq!(s.choose("lost.test", 443, &ord).unwrap().first, a(1), "only a(1) is left");
        let s = spreading("dead.test", a(1));
        for x in [a(1), a(2)] {
            let p = s.choose("dead.test", 443, &[a(1), a(2)]).unwrap().first;
            assert_eq!(p, x);
            s.missed("dead.test", 443, p);
        }
        assert_eq!(s.choose("dead.test", 443, &[a(1), a(2)]), None, "every address missed: Happy Eyeballs' order");
    }

    #[test]
    fn only_the_answers_leading_family_and_current_addresses_are_used() {
        let s = spreading("mixed.test", v6(1));
        assert_eq!(s.choose("mixed.test", 443, &[v6(1), a(1), a(2)]), None, "one address of the leading family");
        let s = spreading("six.test", v6(1));
        let ord = [v6(1), a(1), v6(2)];
        assert_eq!([open(&s, "six.test", &ord), open(&s, "six.test", &ord), open(&s, "six.test", &ord)], [v6(1), v6(2), v6(1)]);
        // A new answer: an address it no longer gives is not used.
        let s = spreading("moved.test", a(1));
        for _ in 0..2 {
            open(&s, "moved.test", &[a(1), a(2)]);
        }
        assert_eq!(open(&s, "moved.test", &[a(2), a(3)]), a(3));
    }

    #[test]
    fn a_refusal_stops_the_spreading_a_redirect_or_challenge_does_not() {
        let s = spreading("busy.test", a(1));
        let ord = [a(1), a(2)];
        open(&s, "busy.test", &ord);
        for status in [200, 206, 302, 304, 401, 407] {
            s.answered("busy.test", 443, status);
        }
        assert_eq!(open(&s, "busy.test", &ord), a(2));
        s.answered("busy.test", 443, 429);
        assert_eq!(s.choose("busy.test", 443, &ord).unwrap().first, a(1), "the probe's address, as c19's");
        assert_eq!(s.choose("busy.test", 443, &[a(2), a(1)]).unwrap().first, a(1));
        assert_eq!(s.choose("busy.test", 443, &[a(2), a(3)]), None, "not listed: Happy Eyeballs' order");
        assert_eq!(s.keep("busy.test", 443), None, "nothing closed");
        // A refusal before the host was let spread holds too.
        let s = Steer::default();
        s.answered("early.test", 443, 503);
        s.spread_from("early.test", 443, a(1));
        assert_eq!(s.choose("early.test", 443, &[a(2), a(1)]).unwrap().first, a(1));
    }

    #[test]
    fn a_part_without_the_validator_pins_the_host_to_the_anchor_a_bounded_number_of_times() {
        let s = spreading("farm.test", a(1));
        let ord = [a(1), a(2), a(3)];
        s.connected("farm.test", 443, None, a(1));
        for _ in 0..4 {
            open(&s, "farm.test", &ord);
        }
        // a(1) 2, a(2) 2, a(3) 1: three connections elsewhere, each with at
        // most one request in flight.
        assert!(!s.withdrawn("farm.test", 443, a(1)), "the anchor itself disagreeing fails, as c19");
        assert!(s.withdrawn("farm.test", 443, a(2)));
        assert_eq!(s.keep("farm.test", 443), Some(vec![a(1)]), "idle connections elsewhere unused");
        assert_eq!(s.choose("farm.test", 443, &ord).unwrap().first, a(1));
        assert!(s.withdrawn("farm.test", 443, a(3)));
        assert!(s.withdrawn("farm.test", 443, a(2)));
        assert!(!s.withdrawn("farm.test", 443, a(2)), "no more than were in flight");
        // The anchor missed (Happy Eyeballs connected elsewhere), or no
        // longer listed: idle connections elsewhere are used, not closed.
        let p = s.choose("farm.test", 443, &ord).unwrap().first;
        s.connected("farm.test", 443, Some(p), a(2));
        assert_eq!(s.keep("farm.test", 443), None);
        let s = spreading("gone.test", a(1));
        assert_eq!([open(&s, "gone.test", &ord), open(&s, "gone.test", &ord)], [a(1), a(2)]);
        assert!(s.withdrawn("gone.test", 443, a(2)));
        assert_eq!(s.choose("gone.test", 443, &[a(2), a(3)]), None);
        assert_eq!(s.keep("gone.test", 443), None);
        // Not spread: a part without the validator fails, as c19.
        let s = Steer::default();
        assert!(!s.withdrawn("plain.test", 443, a(2)));
    }
}
