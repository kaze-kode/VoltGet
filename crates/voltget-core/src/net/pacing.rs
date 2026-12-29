// SPDX-License-Identifier: AGPL-3.0-only
//! Request admission pacing: *when* a new range request may start on an
//! origin over one network, apart from *how many* connections run there.
//!
//! The connection controller (`scheduler::boost`) decides how many connections
//! a link should run, from useful throughput. A `429` used to be taken as the
//! origin's answer to that question alone. Some origins answer `429` to a
//! *burst of requests* while they go on serving the responses already granted:
//! their limit is a budget of requests over time. Closing connections that are
//! delivering does nothing for such an origin, and remembering "one
//! connection" for a week costs every later download from it (c8: B1 and B4).
//! The right answer to a request budget is to start requests less often.
//!
//! One gate per origin (scheme, host, port) and network, for the whole
//! process, as `net::deadlines` keeps `Retry-After`: every session's range
//! requests to an origin pass through it, so downloads running together share
//! one budget. A gate is in one of two modes.
//!
//! * **Opening** (the origin has not refused). Until the origin has served
//!   [`OPENED_AFTER`] requests, at most [`OPENING_WINDOW`] may await their
//!   response head at once, so new requests reach an unknown origin two per
//!   round trip instead of every one at once; a refusal while opening stops
//!   the opening there, so the origin is asked for one or two more than it
//!   takes, not six. An origin that served that many without refusing has
//!   shown it takes bursts, and the gate is open for it from then on (a
//!   later refusal still paces it). (A window that widened on each head let
//!   the acks of one round admit a burst while that round's refusal was
//!   still on the wire; a window kept for the whole download held back a
//!   link reallocating many connections at once.)
//! * **Paced** (the origin has refused). A token bucket: capacity is the
//!   number of requests the origin served at once, refilling one request per
//!   `interval` ([`INITIAL_INTERVAL`] when the refusal named no wait). A
//!   further refusal that names no wait doubles the interval and empties the
//!   bucket; a `Retry-After` is honoured as the next admission time. Only a
//!   refusal inside a burst also lowers the burst: a lone request refused at
//!   the pace says the pace is too fast, not that the origin takes fewer at
//!   once (c11). The pace
//!   is never loosened while the gate lives: a paced origin stays paced in
//!   this process, and the application remembers the pace for a limited time
//!   ([`seed`]) so the next download opens the served burst at once and then
//!   paces from its first request. Reconsideration is by expiry, not by
//!   asking the origin again faster.
//! * **Cooling down** (the origin named a wait, `Retry-After`, for one of a
//!   burst of requests while it went on serving). The wait is the origin's
//!   own answer and is honoured as such: nothing goes before it, and after
//!   it the origin is approached as an unknown one again (two per round
//!   trip until it has served [`OPENED_AFTER`]) at the level the download
//!   had. Nothing is paced and nothing remembered: an origin that says when
//!   to come back has not asked to be approached slower for good (measured:
//!   a 2 s pace after a 10 s wait, on an edge that took sixteen connections
//!   before and after it, cost a 100 MB download twice its time). An origin
//!   already paced keeps its pace, the wait becoming its next admission.
//!
//! A request's **burst** — how many requests this client started on the
//! origin within [`BURST_WINDOW`] before it, itself included — travels with
//! its [`Ticket`]. The session uses it to tell a refusal of one request among
//! several (request pressure: pace) from a refusal of a lone, well-spaced
//! request while other responses are being served (a connection limit: the
//! controller's answer, as before). Only the latter says how many connections
//! the origin takes.
//!
//! Nothing here shortens a `Retry-After` (the link is still parked for it),
//! and nothing is persisted here: the application keeps the pace a download
//! ends with, as a hint, the way it keeps the useful level.

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::interfaces::InterfaceId;

type Key = (InterfaceId, String, String, u16);

/// Requests awaiting their response head at once on an origin that has not
/// refused, while it is being opened.
pub const OPENING_WINDOW: u32 = 2;
/// Requests an origin has served without refusing before it counts as
/// opened and the window no longer applies: the start level of a large
/// download, so first contact is what the window governs. (Four, two round
/// trips, let the rest of a start level go as one burst: five refusals
/// where eight drew two, and no steadier reallocation on a slow link.)
pub const OPENED_AFTER: u32 = 8;
/// How long an admitted request may wait for its head before the opening
/// counts it as answered anyway: a request stuck in connect must not hold
/// the window for the others.
const OPENING_ACK_GRACE: Duration = Duration::from_secs(2);
/// How often a worker held by the opening window looks again.
const OPENING_POLL: Duration = Duration::from_millis(20);
/// The interval a paced origin starts at when its refusal named no wait: the
/// engine's own back-off for a `429` without `Retry-After`.
pub const INITIAL_INTERVAL: Duration = Duration::from_secs(2);
/// The longest a doubled interval gets.
pub const MAX_INTERVAL: Duration = Duration::from_secs(60);
/// Requests started within this long of one another are one burst.
pub const BURST_WINDOW: Duration = Duration::from_secs(1);
/// The largest burst a paced origin is credited with.
pub const MAX_BURST: u32 = 8;
/// How much slower than the pace the count drains: the margin that keeps a
/// request off the exact edge of the origin's count.
pub const DRAIN_MARGIN: f64 = 0.1;
/// Requests admitted this close together may reach the origin in either
/// order: they are one burst, whichever of them it refuses (103).
pub const ORDER_SLACK: Duration = Duration::from_millis(100);
/// The longest a refusal waits for the answers of the requests sent beside
/// it before it is judged without them ([`Ticket::refusal_heard`]). The link
/// is parked for at least a second by the refusal itself, so nothing is
/// held back by it.
pub const HEAR_AT_MOST: Duration = Duration::from_secs(1);
/// Origins kept at once; the least recently used goes first.
const MAX_KEPT: usize = 1024;
/// Request times kept per origin for burst counting.
const RECENT: usize = 32;

/// A pace worth remembering for the next download from an origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaceHint {
    /// One new request per this long, once the burst is spent.
    pub interval: Duration,
    /// Requests the origin took at once.
    pub burst: u32,
}

#[derive(Debug, Clone, Copy)]
struct Pace {
    interval: Duration,
    burst: u32,
    /// Requests over the pace, as a limiter counts them: each admission adds
    /// one, and it drains one per interval. A request goes while the count
    /// after it is within `burst`: from idle, `burst` at once, then one an
    /// interval. (A token bucket let a fraction of a token shorten the
    /// spacing after a burst; measured: a request 1.8 s after a burst on a
    /// 2 s pace was refused by an origin at its limit.)
    excess: f64,
    /// When `excess` was last brought up to date.
    at: Instant,
    /// No admission before this: a `Retry-After` the origin named.
    not_before: Option<Instant>,
    refusals: u32,
    /// When the origin last refused: refusals within [`BURST_WINDOW`] of one
    /// another answer the same burst and count once.
    last_refusal: Instant,
}

impl Pace {
    /// The count as it stands at `now`, drained since it was last updated:
    /// a tenth slower than the pace, so a request never lands on the exact
    /// edge of an origin's own count, where a few milliseconds of clock or
    /// queueing difference decide (measured: at the edge, one in a burst of
    /// three was refused by a count of 3.01 against 3).
    fn drained(&self, now: Instant) -> f64 {
        let dt = now.saturating_duration_since(self.at).as_secs_f64();
        let per = self.interval.as_secs_f64().max(1e-3) * (1.0 + DRAIN_MARGIN);
        (self.excess - dt / per).max(0.0)
    }

    fn hint(&self) -> PaceHint {
        PaceHint { interval: self.interval, burst: self.burst }
    }
}

#[derive(Debug)]
struct Origin {
    /// When each request still awaiting an answer (head, refusal or failure)
    /// was admitted, oldest first.
    unacked: VecDeque<Instant>,
    /// Refusals that arrived and are not yet judged
    /// ([`Ticket::refusal_heard`]). Nothing is admitted meanwhile.
    judging: u32,
    window: u32,
    /// When requests were admitted, oldest first.
    admitted: VecDeque<Instant>,
    /// When requests were served (a `206` head), oldest first.
    granted: VecDeque<Instant>,
    /// Requests served in all: past [`OPENED_AFTER`] the origin is opened.
    served: u32,
    pace: Option<Pace>,
    /// No admission before this: a wait the origin named for a burst
    /// (`cooled_down`), kept apart from a pace.
    cooldown: Option<Instant>,
    /// The last span in which the gate admitted nothing because the origin
    /// named a wait (a cooldown, or a paced origin's `Retry-After`): from the
    /// refusal to the end of the wait. The origin served nothing in it
    /// because it was asked nothing, so it does not count against what the
    /// origin takes at once (D-b).
    shut: Option<(Instant, Instant)>,
    touched: Instant,
}

impl Origin {
    fn new(now: Instant) -> Self {
        Self { unacked: VecDeque::new(), judging: 0, window: OPENING_WINDOW, admitted: VecDeque::new(), granted: VecDeque::new(), served: 0, pace: None, cooldown: None, shut: None, touched: now }
    }

    fn within(times: &VecDeque<Instant>, end: Instant, window: Duration) -> u32 {
        times.iter().filter(|t| **t <= end && end.saturating_duration_since(**t) <= window).count() as u32
    }

    /// What the origin took at once before a refusal at `now`: the requests
    /// it served in the window before it, less one, because a limiter's first
    /// request from an idle bucket is commonly free and the next idle burst
    /// gets one fewer (measured: a resume that opened the full count drew a
    /// refusal). Nothing served means one at a time. Time the gate was shut
    /// by a wait the origin named does not count: the window reaches back
    /// past it, to requests the origin was actually asked. (D-b: a refusal
    /// just after a wait found the window emptied by it and learned a burst
    /// of one.)
    fn served_burst(&self, now: Instant) -> u32 {
        let window = BURST_WINDOW + OPENING_ACK_GRACE;
        let shut = self.shut.map_or(Duration::ZERO, |(from, until)| {
            let start = now.checked_sub(window).unwrap_or(from).max(from);
            until.min(now).saturating_duration_since(start)
        });
        Self::within(&self.granted, now, window + shut).saturating_sub(1).clamp(1, MAX_BURST)
    }

    /// Admit one request now (with its burst, and whether the origin is
    /// paced), or say when to ask again.
    fn admit(&mut self, now: Instant) -> Result<(u32, bool), Instant> {
        self.touched = now;
        if let Some(cd) = self.cooldown.filter(|c| *c > now) {
            return Err(cd);
        }
        if self.judging > 0 {
            return Err(now + OPENING_POLL);
        }
        match self.pace.as_mut() {
            None => {
                while self.unacked.front().is_some_and(|t| now.saturating_duration_since(*t) > OPENING_ACK_GRACE) {
                    self.unacked.pop_front();
                }
                if self.served < OPENED_AFTER && self.unacked.len() as u32 >= self.window {
                    return Err(now + OPENING_POLL);
                }
            }
            Some(p) => {
                if let Some(nb) = p.not_before.filter(|nb| *nb > now) {
                    return Err(nb);
                }
                let excess = p.drained(now) + 1.0;
                if excess > p.burst as f64 {
                    let wait = (excess - p.burst as f64) * p.interval.as_secs_f64() * (1.0 + DRAIN_MARGIN);
                    return Err(now + Duration::from_secs_f64(wait.max(0.001)));
                }
                p.excess = excess;
                p.at = now;
                tracing::debug!(excess = format!("{:.2}", p.excess), burst = p.burst, interval_ms = p.interval.as_millis() as u64, "request admitted by the pace");
            }
        }
        self.unacked.push_back(now);
        push(&mut self.admitted, now);
        if self.pace.is_none() && self.served < OPENED_AFTER {
            tracing::debug!(unacked = self.unacked.len(), served = self.served, "request admitted by the opening window");
        }
        Ok((Self::within(&self.admitted, now, BURST_WINDOW), self.pace.is_some()))
    }

    fn acked(&mut self) {
        self.unacked.pop_front();
    }

    /// A refusal arrived for the request admitted at `at` with `burst`: no
    /// longer awaiting its answer, and judged once the answers beside it are
    /// in. Returns its burst with the requests sent just after it counted
    /// too. A request knows only of those before it, but two sent together
    /// can reach the origin in either order: the first of a pair refused was
    /// read as a lone request, so an origin that counts requests was taken
    /// for one that counts connections (103).
    fn refusal_heard(&mut self, at: Instant, burst: u32) -> u32 {
        self.acked();
        self.judging += 1;
        let together = self
            .admitted
            .iter()
            .filter(|t| at.saturating_duration_since(**t) <= BURST_WINDOW && t.saturating_duration_since(at) <= ORDER_SLACK)
            .count() as u32;
        burst.max(together)
    }

    /// The answer to a request is taken: one awaiting it, or one whose
    /// refusal was being judged.
    fn settled(&mut self, judged: bool) {
        if judged {
            self.judging = self.judging.saturating_sub(1);
        } else {
            self.acked();
        }
    }

    fn granted(&mut self, now: Instant) {
        self.touched = now;
        self.acked();
        push(&mut self.granted, now);
        self.served = self.served.saturating_add(1);
    }

    /// A refusal: paced from now, or paced harder. `burst` is the refused
    /// request's own ([`Ticket::burst`]).
    fn refused(&mut self, now: Instant, retry_after: Option<Duration>, burst: u32, judged: bool) {
        self.touched = now;
        self.settled(judged);
        let served_burst = self.served_burst(now);
        if let Some(r) = retry_after {
            self.shut = Some((now, now + r));
        }
        match self.pace.as_mut() {
            None => {
                self.pace = Some(Pace {
                    interval: INITIAL_INTERVAL,
                    burst: served_burst,
                    excess: served_burst as f64,
                    at: now,
                    not_before: retry_after.map(|r| now + r),
                    refusals: 1,
                    last_refusal: now,
                });
                tracing::debug!(
                    interval_ms = INITIAL_INTERVAL.as_millis() as u64,
                    burst = served_burst,
                    retry_after_s = retry_after.map(|r| r.as_secs()),
                    "request pace set: new requests to this origin are spaced from now"
                );
            }
            Some(p) => {
                // Refusals of one burst arrive together: the same answer,
                // counted once.
                let same_answer = now.saturating_duration_since(p.last_refusal) < BURST_WINDOW;
                p.last_refusal = now;
                // The burst first, then the count, which is full: the origin
                // said so. (The old order set the count from the old burst
                // and then cut the burst, so the next request waited for the
                // difference to drain: 17 s, measured, in an outage.) Only a
                // refusal inside a burst says the burst is too large. A lone
                // request refused at the pace says the pace is too fast; the
                // requests served in the seconds before it are the pace's
                // own, one an interval, and taking them for the burst learned
                // a burst of one (c10: a 4 s pace of one request remembered
                // for six hours, so the next download's probe spent the whole
                // burst and its first worker waited a full interval).
                if burst >= 2 {
                    p.burst = p.burst.min(served_burst);
                }
                p.excess = p.burst as f64;
                p.at = now;
                if let Some(r) = retry_after {
                    p.not_before = Some(now + r);
                }
                if same_answer {
                    return;
                }
                p.refusals += 1;
                if retry_after.is_none() {
                    p.interval = (p.interval * 2).min(MAX_INTERVAL);
                }
                tracing::debug!(
                    interval_ms = p.interval.as_millis() as u64,
                    burst = p.burst,
                    refusals = p.refusals,
                    retry_after_s = retry_after.map(|r| r.as_secs()),
                    "request pace tightened: a paced request was refused"
                );
            }
        }
    }

    /// The origin named a wait for one of a burst of requests while it went
    /// on serving: nothing before the wait, and after it the origin is
    /// opened again by acknowledgement, at whatever level the download has.
    /// No pace: the origin said when, not how often. An origin already
    /// paced keeps its pace, with the wait as its next admission time.
    fn cooled_down(&mut self, now: Instant, wait: Duration, burst: u32, judged: bool) {
        if self.pace.is_some() {
            return self.refused(now, Some(wait), burst, judged);
        }
        self.touched = now;
        self.settled(judged);
        let until = now + wait;
        if self.cooldown.map_or(true, |c| c < until) {
            self.cooldown = Some(until);
            self.shut = Some((self.shut.filter(|(_, u)| *u >= now).map_or(now, |(f, _)| f), until));
        }
        self.served = 0;
        tracing::debug!(wait_s = wait.as_secs(), "request cooldown: the origin named a wait for a burst; after it, requests go two per round trip until it has served eight again");
    }

    fn failed(&mut self, judged: bool) {
        self.settled(judged);
    }

    /// The origin counts connections, not requests (a lone request refused
    /// while others were served): the controller answers that, and a pace
    /// would only hold back the connections the origin does serve.
    fn unpace(&mut self, judged: bool) {
        self.settled(judged);
        if self.pace.take().is_some() {
            tracing::debug!("request pace dropped: the origin limits connections, not requests");
        }
    }

    /// An admission that sent nothing: it leaves the count and the burst
    /// window both, as if it had never been (an admission handed back and
    /// taken by the next worker at once must not look like a burst to the
    /// refusal that a real request then draws).
    fn unused(&mut self) {
        self.acked();
        self.admitted.pop_back();
        if let Some(p) = self.pace.as_mut() {
            p.excess = (p.drained(Instant::now()) - 1.0).max(0.0);
            p.at = Instant::now();
        }
    }
}

fn push(d: &mut VecDeque<Instant>, t: Instant) {
    if d.len() >= RECENT {
        d.pop_front();
    }
    d.push_back(t);
}

fn gates() -> &'static Mutex<HashMap<Key, Origin>> {
    static G: OnceLock<Mutex<HashMap<Key, Origin>>> = OnceLock::new();
    G.get_or_init(Default::default)
}

fn key(iface: InterfaceId, uri: &http::Uri) -> Option<Key> {
    let scheme = uri.scheme_str()?.to_ascii_lowercase();
    let host = uri.host()?.to_ascii_lowercase();
    let port = uri.port_u16().unwrap_or(if scheme == "https" { 443 } else { 80 });
    Some((iface, scheme, host, port))
}

/// The gate for `k`, made if missing; a full map forgets the origin least
/// recently asked about.
fn gate<'a>(map: &'a mut HashMap<Key, Origin>, k: &Key, now: Instant) -> &'a mut Origin {
    if !map.contains_key(k) && map.len() >= MAX_KEPT {
        if let Some(old) = map.iter().min_by_key(|(_, o)| o.touched).map(|(k, _)| k.clone()) {
            map.remove(&old);
        }
    }
    map.entry(k.clone()).or_insert_with(|| Origin::new(now))
}

/// Whether a request may start now.
#[derive(Debug)]
pub enum Admission {
    /// Go. Settle the ticket with what the origin answered.
    Go(Ticket),
    /// Not before this.
    Wait(Instant),
}

/// One admitted request. Settled with the origin's answer; dropped unsettled
/// (the request was never sent, or failed before a status) it counts as
/// answered and teaches nothing.
#[derive(Debug)]
pub struct Ticket {
    key: Option<Key>,
    /// When it was admitted.
    at: Instant,
    burst: u32,
    paced: bool,
    /// Its refusal arrived and is being judged ([`Self::refusal_heard`]).
    judged: bool,
    settled: bool,
}

impl Ticket {
    /// How many requests this client started on the origin within
    /// [`BURST_WINDOW`] before this one, itself included.
    pub fn burst(&self) -> u32 {
        self.burst
    }

    /// Whether the origin was paced when this request was admitted: a lone
    /// request refused on a paced origin says the pace is still too fast
    /// before it says anything about connections.
    pub fn paced(&self) -> bool {
        self.paced
    }

    /// The origin refused the request. Its answer is in, so it no longer
    /// counts among [`awaiting`]; what the refusal means is said when it is
    /// settled, and until then the gate admits nothing. [`Self::burst`]
    /// counts the requests sent just after it too from here on.
    pub fn refusal_heard(&mut self) {
        if self.judged || self.settled {
            return;
        }
        if let Some(k) = &self.key {
            if let Some(o) = gates().lock().unwrap().get_mut(k) {
                self.burst = o.refusal_heard(self.at, self.burst);
                self.judged = true;
            }
        }
    }

    /// The request was refused with a wait named, as one of a burst, while
    /// the origin went on serving: the origin cools down for that long and
    /// is then opened again by acknowledgement; no pace is set.
    pub fn cooled_down(mut self, now: Instant, wait: Duration) {
        self.settled = true;
        if let Some(k) = &self.key {
            gate(&mut gates().lock().unwrap(), k, now).cooled_down(now, wait, self.burst, self.judged);
        }
    }

    /// The request was served (a `206` head).
    pub fn granted(mut self, now: Instant) {
        self.settled = true;
        if let Some(k) = &self.key {
            if let Some(o) = gates().lock().unwrap().get_mut(k) {
                o.granted(now);
            }
        }
    }

    /// No request was sent for this admission: it goes back to the gate.
    pub fn unused(mut self) {
        self.settled = true;
        if let Some(k) = &self.key {
            if let Some(o) = gates().lock().unwrap().get_mut(k) {
                o.unused();
            }
        }
    }

    /// The request was refused as a lone request while others were served:
    /// the origin limits connections, which the controller handles; the
    /// gate stops pacing it.
    pub fn connection_limited(mut self) {
        self.settled = true;
        if let Some(k) = &self.key {
            if let Some(o) = gates().lock().unwrap().get_mut(k) {
                o.unpace(self.judged);
            }
        }
    }

    /// The request was refused (`429`, or `503` with `Retry-After`).
    pub fn refused(mut self, now: Instant, retry_after: Option<Duration>) {
        self.settled = true;
        if let Some(k) = &self.key {
            gate(&mut gates().lock().unwrap(), k, now).refused(now, retry_after, self.burst, self.judged);
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        if let Some(k) = &self.key {
            if let Some(o) = gates().lock().unwrap().get_mut(k) {
                o.failed(self.judged);
            }
        }
    }
}

/// Ask to start a request to the origin of `uri` over `iface` now. A URI
/// that names no origin is always admitted and teaches nothing.
pub fn admit(iface: InterfaceId, uri: &http::Uri, now: Instant) -> Admission {
    let Some(k) = key(iface, uri) else {
        return Admission::Go(Ticket { key: None, at: now, burst: 1, paced: false, judged: false, settled: false });
    };
    let mut g = gates().lock().unwrap();
    match gate(&mut g, &k, now).admit(now) {
        Ok((burst, paced)) => Admission::Go(Ticket { key: Some(k), at: now, burst, paced, judged: false, settled: false }),
        Err(at) => Admission::Wait(at),
    }
}

/// The longest a request outside the worker loop (a probe, a verification
/// window) waits at the gate before it goes anyway: a paced origin is asked
/// within its interval; a wait beyond this is a deadline, which is the
/// request's own business (`net::deadlines`).
pub const WAIT_AT_MOST: Duration = Duration::from_secs(20);

/// Wait for the gate to admit a request to the origin of `uri` over `iface`:
/// the ticket, or `None` after [`WAIT_AT_MOST`] (the request then goes
/// ungated and teaches nothing).
pub async fn admit_waiting(iface: InterfaceId, uri: &http::Uri) -> Option<Ticket> {
    let started = Instant::now();
    loop {
        match admit(iface, uri, Instant::now()) {
            Admission::Go(t) => return Some(t),
            Admission::Wait(until) => {
                if started.elapsed() > WAIT_AT_MOST {
                    return None;
                }
                let wait = until.saturating_duration_since(Instant::now()).clamp(Duration::from_millis(5), Duration::from_millis(250));
                tokio::time::sleep(wait).await;
            }
        }
    }
}

/// Start the origin of `uri` over `iface` paced as an earlier download left
/// it, with a full bucket. An origin this process already paces keeps what
/// it learned here: live evidence over memory.
pub fn seed(iface: InterfaceId, uri: &http::Uri, hint: PaceHint, now: Instant) {
    let Some(k) = key(iface, uri) else { return };
    let mut g = gates().lock().unwrap();
    let o = gate(&mut g, &k, now);
    if o.pace.is_some() {
        return;
    }
    let burst = hint.burst.clamp(1, MAX_BURST);
    o.pace = Some(Pace {
        interval: hint.interval.clamp(Duration::from_millis(100), MAX_INTERVAL),
        burst,
        excess: 0.0,
        at: now,
        not_before: None,
        refusals: 0,
        last_refusal: now,
    });
    tracing::debug!(interval_ms = hint.interval.as_millis() as u64, burst, "request pace seeded from an earlier download");
}

/// The pace the origin of `uri` is held to over `iface`, if it is paced.
pub fn pace_of(iface: InterfaceId, uri: &http::Uri) -> Option<PaceHint> {
    let k = key(iface, uri)?;
    gates().lock().unwrap().get(&k).and_then(|o| o.pace.map(|p| p.hint()))
}

/// Requests to the origin admitted and still awaiting their answer (a head,
/// a refusal or a failure), the asking one included: what a link's count of
/// live requests holds beside the responses actually being served (D-b).
pub fn awaiting(iface: InterfaceId, uri: &http::Uri) -> usize {
    let Some(k) = key(iface, uri) else { return 0 };
    gates().lock().unwrap().get(&k).map_or(0, |o| o.unacked.len())
}

/// [`awaiting`], and the refusals still being judged: every request that is
/// not a response the origin serves.
pub fn unserved(iface: InterfaceId, uri: &http::Uri) -> usize {
    let Some(k) = key(iface, uri) else { return 0 };
    gates().lock().unwrap().get(&k).map_or(0, |o| o.unacked.len() + o.judging as usize)
}

/// Whether the origin of `uri` is paced over `iface`.
pub fn is_paced(iface: InterfaceId, uri: &http::Uri) -> bool {
    pace_of(iface, uri).is_some()
}

/// Forget every gate (tests).
#[doc(hidden)]
pub fn forget_all() {
    gates().lock().unwrap().clear();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uri(n: u32) -> http::Uri {
        format!("https://pace-{n}.example/file.bin").parse().unwrap()
    }

    fn go(a: Admission) -> Ticket {
        match a {
            Admission::Go(t) => t,
            Admission::Wait(at) => panic!("expected admission, told to wait until {at:?}"),
        }
    }

    #[test]
    fn an_unknown_origin_opens_by_acknowledgement_and_a_refusal_stops_the_opening() {
        let (i, u, now) = (InterfaceId::new(81_001), uri(1), Instant::now());
        let a = go(admit(i, &u, now));
        let b = go(admit(i, &u, now));
        assert!(matches!(admit(i, &u, now), Admission::Wait(_)), "two await their heads");
        assert_eq!((a.burst(), b.burst()), (1, 2), "the second is the second of a burst");
        a.granted(now + Duration::from_millis(30));
        // One head: one more may go; the window never widens.
        let c = go(admit(i, &u, now + Duration::from_millis(31)));
        assert!(matches!(admit(i, &u, now + Duration::from_millis(31)), Admission::Wait(_)));
        b.granted(now + Duration::from_millis(40));
        let d = go(admit(i, &u, now + Duration::from_millis(41)));
        assert!(matches!(admit(i, &u, now + Duration::from_millis(41)), Admission::Wait(_)), "two at a time, however many heads came");
        c.granted(now + Duration::from_millis(60));
        // Refused while opening: paced from now, with the burst it served.
        d.refused(now + Duration::from_millis(70), None);
        let p = pace_of(i, &u).expect("paced");
        assert_eq!(p.interval, INITIAL_INTERVAL);
        assert_eq!(p.burst, 2, "three were served around the refusal, one of them the idle bucket's free one");
        // The bucket is empty: the next request waits an interval.
        match admit(i, &u, now + Duration::from_millis(71)) {
            Admission::Wait(at) => assert!(at >= now + Duration::from_millis(70) + INITIAL_INTERVAL - Duration::from_millis(5)),
            Admission::Go(_) => panic!("admitted inside the pace"),
        }
        assert!(matches!(admit(i, &u, now + Duration::from_millis(70) + INITIAL_INTERVAL.mul_f64(1.0 + DRAIN_MARGIN)), Admission::Go(_)));
    }

    #[test]
    fn a_paced_origin_is_never_asked_faster_than_its_pace_and_a_refusal_doubles_it() {
        let (i, u, now) = (InterfaceId::new(81_002), uri(2), Instant::now());
        go(admit(i, &u, now)).refused(now, None);
        let mut t = now;
        let mut sent = vec![];
        for _ in 0..4 {
            t = match admit(i, &u, t) {
                Admission::Wait(at) => at,
                Admission::Go(_) => panic!("admitted early"),
            };
            sent.push(t);
            go(admit(i, &u, t)).granted(t + Duration::from_millis(20));
        }
        for w in sent.windows(2) {
            assert!(w[1] - w[0] >= INITIAL_INTERVAL - Duration::from_millis(5), "{:?}", w[1] - w[0]);
            assert!(w[1] - w[0] <= INITIAL_INTERVAL.mul_f64(1.0 + DRAIN_MARGIN) + Duration::from_millis(5), "{:?}", w[1] - w[0]);
        }
        assert_eq!(pace_of(i, &u).unwrap().interval, INITIAL_INTERVAL, "served requests never loosen the pace");
        // A refusal of a lone paced request with no wait named: twice as slow.
        let next = t + INITIAL_INTERVAL.mul_f64(1.0 + DRAIN_MARGIN);
        go(admit(i, &u, next)).refused(next, None);
        assert_eq!(pace_of(i, &u).unwrap().interval, INITIAL_INTERVAL * 2);
        // Another refusal within a second answers the same burst: counted once.
        let same = t + INITIAL_INTERVAL + Duration::from_millis(200);
        let key = (i, "https".to_string(), "pace-2.example".to_string(), 443);
        Ticket { key: Some(key.clone()), at: same, burst: 2, paced: true, judged: false, settled: false }.refused(same, None);
        assert_eq!(pace_of(i, &u).unwrap().interval, INITIAL_INTERVAL * 2, "the same answer is not doubled twice");
        // A lone request refused while others are served: the origin limits
        // connections, and the gate lets go of its pace.
        Ticket { key: Some(key), at: same, burst: 1, paced: true, judged: false, settled: false }.connection_limited();
        assert_eq!(pace_of(i, &u), None, "a connection limit is the controller's, not the gate's");
        go(admit(i, &u, same + Duration::from_secs(1))).refused(same + Duration::from_secs(1), None);
        // One with a wait named: that wait, and the interval stands.
        let at = t + INITIAL_INTERVAL * 3;
        go(admit(i, &u, at)).refused(at, Some(Duration::from_secs(10)));
        assert_eq!(pace_of(i, &u).unwrap().interval, INITIAL_INTERVAL, "a wait named leaves the interval");
        match admit(i, &u, at + Duration::from_secs(5)) {
            Admission::Wait(w) => assert_eq!(w, at + Duration::from_secs(10)),
            Admission::Go(_) => panic!("admitted inside the Retry-After"),
        }
    }

    #[test]
    fn a_seeded_pace_opens_the_served_burst_at_once_then_paces_and_never_loosens_a_live_one() {
        let (i, u, now) = (InterfaceId::new(81_003), uri(3), Instant::now());
        seed(i, &u, PaceHint { interval: Duration::from_secs(3), burst: 3 }, now);
        let a = go(admit(i, &u, now));
        let b = go(admit(i, &u, now));
        let c = go(admit(i, &u, now));
        assert_eq!(c.burst(), 3);
        assert!(matches!(admit(i, &u, now), Admission::Wait(_)), "the burst is spent");
        a.granted(now);
        b.granted(now);
        c.granted(now);
        assert!(matches!(admit(i, &u, now + Duration::from_millis(3300)), Admission::Go(_)));
        // A later, looser hint does not loosen the live gate.
        seed(i, &u, PaceHint { interval: Duration::from_millis(500), burst: 8 }, now + Duration::from_secs(4));
        assert_eq!(pace_of(i, &u).unwrap(), PaceHint { interval: Duration::from_secs(3), burst: 3 });
    }

    #[test]
    fn gates_are_per_origin_and_network_and_a_dropped_ticket_frees_the_window() {
        let (a, b, now) = (InterfaceId::new(81_004), InterfaceId::new(81_005), Instant::now());
        let u = uri(4);
        let other: http::Uri = "https://pace-4.example:8443/file.bin".parse().unwrap();
        let t1 = go(admit(a, &u, now));
        let _t2 = go(admit(a, &u, now));
        assert!(matches!(admit(a, &u, now), Admission::Wait(_)));
        assert!(matches!(admit(b, &u, now), Admission::Go(_)), "another network has its own gate");
        assert!(matches!(admit(a, &other, now), Admission::Go(_)), "another port is another origin");
        drop(t1);
        assert!(matches!(admit(a, &u, now), Admission::Go(_)), "an unsettled ticket gives its place back");
        // A request that never got a head stops holding the window after the grace.
        let t = now + OPENING_ACK_GRACE + Duration::from_millis(1);
        assert!(matches!(admit(a, &u, t), Admission::Go(_)));
        // An origin that served OPENED_AFTER requests without refusing is
        // opened: as many at once as the download wants.
        let (o, v) = (InterfaceId::new(81_006), uri(6));
        for _ in 0..OPENED_AFTER {
            go(admit(o, &v, t)).granted(t);
        }
        let burst: Vec<Ticket> = (0..6).map(|_| go(admit(o, &v, t))).collect();
        assert_eq!(burst.len(), 6, "opened: no window");
        drop(burst);
        // Until a refusal: then it is paced like any other.
        go(admit(o, &v, t)).refused(t, None);
        assert!(matches!(admit(o, &v, t + Duration::from_millis(10)), Admission::Wait(_)));
    }

    #[test]
    fn a_wait_named_for_a_burst_cools_the_origin_down_without_a_pace_and_reopens_it_by_acknowledgement() {
        let (i, u, now) = (InterfaceId::new(81_007), uri(7), Instant::now());
        for _ in 0..OPENED_AFTER {
            go(admit(i, &u, now)).granted(now);
        }
        let mut burst = (0..4).map(|_| go(admit(i, &u, now))).collect::<Vec<Ticket>>().into_iter();
        let first = burst.next().unwrap();
        assert!(!first.paced());
        first.granted(now);
        burst.next().unwrap().cooled_down(now, Duration::from_secs(10));
        burst.next().unwrap().cooled_down(now + Duration::from_millis(5), Duration::from_secs(10));
        drop(burst);
        assert_eq!(pace_of(i, &u), None, "a wait named is not a pace");
        // The later refusal of the same burst named the later end.
        let t = now + Duration::from_millis(5) + Duration::from_secs(10);
        match admit(i, &u, now + Duration::from_secs(3)) {
            Admission::Wait(at) => assert_eq!(at, t),
            Admission::Go(_) => panic!("admitted inside the wait"),
        }
        // After the wait: two per round trip again, as for an unknown origin.
        let a = go(admit(i, &u, t));
        let _b = go(admit(i, &u, t));
        assert!(matches!(admit(i, &u, t), Admission::Wait(_)), "opened again by acknowledgement");
        a.granted(t + Duration::from_millis(30));
        assert!(matches!(admit(i, &u, t + Duration::from_millis(31)), Admission::Go(_)));
        // An origin already paced keeps its pace; the wait is its next admission time.
        let (j, v) = (InterfaceId::new(81_008), uri(8));
        go(admit(j, &v, now)).refused(now, None);
        let late = now + INITIAL_INTERVAL.mul_f64(1.0 + DRAIN_MARGIN) + Duration::from_millis(1);
        let p = go(admit(j, &v, late));
        assert!(p.paced());
        p.cooled_down(late, Duration::from_secs(5));
        assert_eq!(pace_of(j, &v).unwrap().interval, INITIAL_INTERVAL, "a wait named leaves the interval");
        match admit(j, &v, late + Duration::from_secs(1)) {
            Admission::Wait(at) => assert_eq!(at, late + Duration::from_secs(5)),
            Admission::Go(_) => panic!("admitted inside the wait"),
        }
    }

    #[test]
    fn a_lone_refusal_at_the_pace_slows_it_and_keeps_the_burst_and_a_refusal_inside_a_burst_lowers_it() {
        let (i, u, now) = (InterfaceId::new(81_009), uri(9), Instant::now());
        let ms = Duration::from_millis;
        seed(i, &u, PaceHint { interval: INITIAL_INTERVAL, burst: 3 }, now);
        for _ in 0..3 {
            go(admit(i, &u, now)).granted(now + ms(30));
        }
        // Requests one an interval, each served, then a lone one refused: the
        // requests served in the seconds before it are the pace's own.
        let mut t = now;
        for n in 0..4 {
            t = match admit(i, &u, t) {
                Admission::Wait(at) => at,
                Admission::Go(_) => panic!("admitted early"),
            };
            let r = go(admit(i, &u, t));
            assert_eq!(r.burst(), 1, "a request at the pace goes alone");
            if n < 3 {
                r.granted(t + ms(30));
            } else {
                r.refused(t + ms(30), None);
            }
        }
        assert_eq!(pace_of(i, &u).unwrap(), PaceHint { interval: INITIAL_INTERVAL * 2, burst: 3 }, "slower, with the burst the origin took at once");
        // The count is full: the next request waits the new interval...
        match admit(i, &u, t + ms(31)) {
            Admission::Wait(at) => assert!(at >= t + ms(30) + INITIAL_INTERVAL * 2 - ms(5), "{:?}", at - t),
            Admission::Go(_) => panic!("admitted inside the pace"),
        }
        // ...and after an idle spell the whole burst goes at once.
        let idle = t + (INITIAL_INTERVAL * 2).mul_f64(3.0 * (1.0 + DRAIN_MARGIN)) + ms(100);
        let mut burst = (0..3).map(|_| go(admit(i, &u, idle))).collect::<Vec<Ticket>>().into_iter();
        assert!(matches!(admit(i, &u, idle), Admission::Wait(_)), "the burst is spent");
        // A refusal inside a burst still says the burst is too large.
        burst.next().unwrap().granted(idle + ms(30));
        burst.next().unwrap().granted(idle + ms(30));
        burst.next().unwrap().refused(idle + ms(30), None);
        assert!(pace_of(i, &u).unwrap().burst < 3, "{:?}", pace_of(i, &u));
    }

    #[test]
    fn the_first_of_two_sent_together_is_one_of_a_burst_and_nothing_goes_while_its_refusal_is_judged() {
        let (i, u, now) = (InterfaceId::new(81_012), uri(12), Instant::now());
        let ms = Duration::from_millis;
        let mut a = go(admit(i, &u, now));
        let b = go(admit(i, &u, now + ms(3)));
        assert_eq!((a.burst(), b.burst()), (1, 2));
        assert_eq!((awaiting(i, &u), unserved(i, &u)), (2, 2));
        a.refusal_heard();
        assert_eq!(a.burst(), 2, "the origin may have had them the other way round");
        a.refusal_heard();
        assert_eq!((awaiting(i, &u), unserved(i, &u)), (1, 2), "heard once: the other still awaits its answer, and neither is served");
        b.granted(now + ms(40));
        assert_eq!((awaiting(i, &u), unserved(i, &u)), (0, 1));
        assert!(matches!(admit(i, &u, now + ms(41)), Admission::Wait(_)), "nothing goes before the refusal is judged");
        a.refused(now + ms(42), Some(Duration::from_secs(2)));
        assert_eq!((awaiting(i, &u), unserved(i, &u)), (0, 0));
        assert!(pace_of(i, &u).is_some());
        // A judged refusal dropped unsettled frees the gate.
        let (j, v) = (InterfaceId::new(81_013), uri(13));
        let mut c = go(admit(j, &v, now));
        c.refusal_heard();
        assert_eq!(c.burst(), 1, "alone");
        drop(c);
        assert_eq!(unserved(j, &v), 0);
        // On an origin of its own: the one above was sent a request already.
        let (k, w) = (InterfaceId::new(81_014), uri(14));
        let mut d = go(admit(k, &w, now));
        let _late = go(admit(k, &w, now + ORDER_SLACK + ms(1)));
        d.refusal_heard();
        assert_eq!(d.burst(), 1, "a request sent well after it was not sent with it");
    }

    #[test]
    fn a_refusal_just_after_a_named_wait_learns_the_burst_served_before_it_not_one() {
        // D-b. An opened origin served eight requests, then named a 5 s wait
        // for a burst (a cooldown: no pace). Refused again as a burst once
        // the wait is over, it is paced from then; the burst it took at once
        // was counted in the window before the refusal, which the wait had
        // emptied, so it learned one (one request at a time after every
        // idle spell, and remembered so for the next download).
        let (i, u, now) = (InterfaceId::new(81_010), uri(10), Instant::now());
        let ms = Duration::from_millis;
        for _ in 0..OPENED_AFTER {
            go(admit(i, &u, now)).granted(now + ms(30));
        }
        let wait = Duration::from_secs(5);
        let mut b = (0..2).map(|_| go(admit(i, &u, now + ms(500)))).collect::<Vec<Ticket>>().into_iter();
        b.next().unwrap().cooled_down(now + ms(530), wait);
        drop(b);
        assert_eq!(pace_of(i, &u), None);
        let t = now + ms(530) + wait;
        let x = go(admit(i, &u, t));
        let _y = go(admit(i, &u, t));
        x.refused(t + ms(40), None);
        let p = pace_of(i, &u).expect("paced");
        assert_eq!(p.burst, OPENED_AFTER - 1, "the requests served before the wait, less the idle bucket's free one: {p:?}");
        // A wait long past does not reach back: an origin refused after
        // serving nothing for a while is still one at a time.
        let (j, v) = (InterfaceId::new(81_011), uri(11));
        for _ in 0..OPENED_AFTER {
            go(admit(j, &v, now)).granted(now + ms(30));
        }
        let mut b = (0..2).map(|_| go(admit(j, &v, now + ms(500)))).collect::<Vec<Ticket>>().into_iter();
        b.next().unwrap().cooled_down(now + ms(530), Duration::from_secs(1));
        drop(b);
        let late = now + Duration::from_secs(20);
        go(admit(j, &v, late)).refused(late, None);
        assert_eq!(pace_of(j, &v).unwrap().burst, 1, "{:?}", pace_of(j, &v));
    }
}
