// SPDX-License-Identifier: AGPL-3.0-only
//! Name resolution for a download's connections (ENG-023, ENG-050).
//!
//! * **The system resolver first**, as before: the hosts file, Name
//!   Resolution Policy, DNS over HTTPS and the search suffixes all apply.
//! * **Its answers are kept in this process** for as long as Windows' own
//!   cache keeps them: their remaining TTL, read from that cache without
//!   asking the network, and at most [`MAX_TTL`]. A download that opens 32
//!   connections to an origin resolves it once, not 32 times (ENG-050). An
//!   answer whose TTL cannot be read is kept [`UNKNOWN_TTL`].
//! * **An adapter's own DNS servers** answer when the system resolver cannot
//!   (ENG-023). With Multi-WAN the system resolver asks the DNS of the
//!   network Windows prefers; while that network's DNS is down, every link
//!   failed to resolve, a working second WAN included. A link now asks its
//!   own network's servers, over a socket bound to its adapter as its
//!   downloads are, and those answers are kept per adapter.
//!
//! Nothing here decides where a download may connect: the destination
//! policy (`LocalDestinations`) is checked on every address after
//! resolution, kept or fresh, so no answer reaches an address it forbids.
//! Failures are never kept.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::interfaces::NetInterface;
use crate::{Error, Result};

/// The longest an answer is kept in this process.
pub const MAX_TTL: Duration = Duration::from_secs(60);
/// How long an answer is kept when its TTL cannot be read (a hosts-file
/// name, a name the system resolved without DNS).
pub const UNKNOWN_TTL: Duration = Duration::from_secs(5);
/// Names kept at most; the soonest to expire goes first.
const MAX_ENTRIES: usize = 512;
/// How long one of an adapter's servers is given to answer.
const QUERY_TIMEOUT: Duration = Duration::from_secs(2);
/// An adapter's servers asked at most, in its order.
const MAX_SERVERS: usize = 3;

/// A name, and the adapter whose servers answered it (`None`: the system).
type Key = (String, Option<u32>);

struct Entry {
    addrs: Vec<IpAddr>,
    until: Instant,
}

fn cache() -> &'static Mutex<HashMap<Key, Entry>> {
    static CACHE: OnceLock<Mutex<HashMap<Key, Entry>>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

fn kept(key: &Key, now: Instant) -> Option<Vec<IpAddr>> {
    cache().lock().unwrap().get(key).filter(|e| e.until > now).map(|e| e.addrs.clone())
}

fn keep(key: Key, addrs: &[IpAddr], ttl: Duration, now: Instant) {
    let ttl = ttl.min(MAX_TTL);
    if ttl.is_zero() || addrs.is_empty() {
        return;
    }
    let mut c = cache().lock().unwrap();
    if c.len() >= MAX_ENTRIES {
        c.retain(|_, e| e.until > now);
    }
    if c.len() >= MAX_ENTRIES {
        if let Some(k) = c.iter().min_by_key(|(_, e)| e.until).map(|(k, _)| k.clone()) {
            c.remove(&k);
        }
    }
    c.insert(key, Entry { addrs: addrs.to_vec(), until: now + ttl });
}

/// Forget every answer kept: after the network changed under them.
pub fn forget_all() {
    cache().lock().unwrap().clear();
}

/// Forget what is kept for `host`, from the system and from every adapter.
pub fn forget(host: &str) {
    let name = host.trim_end_matches('.').to_ascii_lowercase();
    cache().lock().unwrap().retain(|(n, _), _| *n != name);
}

fn with_port(addrs: &[IpAddr], port: u16) -> Vec<SocketAddr> {
    addrs.iter().map(|ip| SocketAddr::new(*ip, port)).collect()
}

/// [`resolve`] without an adapter, for measurements in tests.
#[cfg(feature = "test-dns-faults")]
pub async fn resolve_for_test(host: &str, port: u16) -> Result<Vec<SocketAddr>> {
    resolve(host, port, None).await
}

/// Resolve `host` for a connection over `iface` (`None`: no adapter of its
/// own to fall back to).
pub(crate) async fn resolve(host: &str, port: u16, iface: Option<&NetInterface>) -> Result<Vec<SocketAddr>> {
    // An address needs no name service, and is never kept.
    if let Ok(ip) = host.trim_start_matches('[').trim_end_matches(']').parse::<IpAddr>() {
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let name = host.trim_end_matches('.').to_ascii_lowercase();
    let now = Instant::now();
    if let Some(addrs) = kept(&(name.clone(), None), now) {
        return Ok(with_port(&addrs, port));
    }
    let system_error = match system(&name).await {
        Ok((addrs, ttl)) => {
            keep((name, None), &addrs, ttl, now);
            return Ok(with_port(&addrs, port));
        }
        Err(e) => e,
    };
    let Some(iface) = iface else { return Err(system_error) };
    let key = (name.clone(), Some(iface.id.if_index));
    if let Some(addrs) = kept(&key, now) {
        return Ok(with_port(&addrs, port));
    }
    match on_adapter(iface, &name).await {
        Ok((addrs, ttl)) => {
            tracing::info!(host = %name, adapter = %iface.name, answers = addrs.len(), "the system resolver failed; the adapter's own DNS servers answered");
            keep(key, &addrs, ttl, now);
            Ok(with_port(&addrs, port))
        }
        Err(why) => {
            tracing::debug!(host = %name, adapter = %iface.name, why = %why, "the adapter's own DNS servers did not answer either");
            Err(system_error)
        }
    }
}

/// The system resolver's answer for `host`, with how long Windows keeps it.
async fn system(host: &str) -> Result<(Vec<IpAddr>, Duration)> {
    #[cfg(feature = "test-dns-faults")]
    {
        if super::client::test_dns::failing(host) {
            return Err(Error::Dns {
                host: host.to_string(),
                source: std::io::Error::new(std::io::ErrorKind::NotFound, "no such host is known (test DNS outage)"),
            });
        }
        if let Some(answer) = super::client::test_dns::system_answer(host) {
            return Ok(answer);
        }
    }
    let owned = host.to_string();
    tokio::task::spawn_blocking(move || {
        use std::net::ToSocketAddrs;
        let found = (owned.as_str(), 0).to_socket_addrs().map_err(|e| Error::Dns { host: owned.clone(), source: e })?;
        let mut addrs: Vec<IpAddr> = Vec::new();
        for a in found {
            if !addrs.contains(&a.ip()) {
                addrs.push(a.ip());
            }
        }
        if addrs.is_empty() {
            return Err(Error::Dns { host: owned, source: std::io::Error::new(std::io::ErrorKind::NotFound, "no addresses") });
        }
        let ttl = cached_ttl(&owned).unwrap_or(UNKNOWN_TTL);
        Ok((addrs, ttl))
    })
    .await
    .map_err(|e| Error::Other(format!("resolver task panicked: {e}")))?
}

/// The remaining TTL Windows' cache gives `host`'s addresses, read from the
/// cache only (`DNS_QUERY_NO_WIRE_QUERY`): nothing is sent.
#[cfg(windows)]
fn cached_ttl(host: &str) -> Option<Duration> {
    use windows_sys::Win32::NetworkManagement::Dns::{
        DnsFree, DnsFreeRecordList, DnsQuery_W, DNS_QUERY_NO_WIRE_QUERY, DNS_RECORDA, DNS_RECORDW, DNS_TYPE_A, DNS_TYPE_AAAA,
    };
    let wide: Vec<u16> = host.encode_utf16().chain(std::iter::once(0)).collect();
    let mut least: Option<u32> = None;
    for t in [DNS_TYPE_A, DNS_TYPE_AAAA] {
        let mut list: *mut DNS_RECORDA = std::ptr::null_mut();
        // SAFETY: a NUL-terminated name; the list is freed below with the
        // function its documentation names.
        let rc = unsafe { DnsQuery_W(wide.as_ptr(), t, DNS_QUERY_NO_WIRE_QUERY, std::ptr::null_mut(), &mut list, std::ptr::null_mut()) };
        if rc != 0 || list.is_null() {
            continue;
        }
        // DnsQuery_W fills DNS_RECORDW records.
        let mut cur = list as *const DNS_RECORDW;
        let mut guard = 0;
        while !cur.is_null() && guard < 256 {
            guard += 1;
            // SAFETY: a record of the list DnsQuery_W returned, still alive.
            let r = unsafe { &*cur };
            if r.wType == t {
                least = Some(least.map_or(r.dwTtl, |l| l.min(r.dwTtl)));
            }
            cur = r.pNext;
        }
        // SAFETY: the list DnsQuery_W allocated, freed once.
        unsafe { DnsFree(list as *const core::ffi::c_void, DnsFreeRecordList) };
    }
    least.map(|s| Duration::from_secs(u64::from(s)))
}

#[cfg(not(windows))]
fn cached_ttl(_host: &str) -> Option<Duration> {
    None
}

/// `host` asked of `iface`'s own DNS servers.
async fn on_adapter(iface: &NetInterface, host: &str) -> std::result::Result<(Vec<IpAddr>, Duration), String> {
    let servers = adapter_servers(iface);
    if servers.is_empty() {
        return Err("the adapter has no DNS servers of its own".into());
    }
    let mut last = String::new();
    for server in servers.into_iter().take(MAX_SERVERS) {
        match ask(iface, server, host).await {
            Ok((addrs, ttl)) if !addrs.is_empty() => return Ok((addrs, ttl)),
            Ok(_) => last = format!("{server} has no address for it"),
            Err(e) => last = format!("{server}: {e}"),
        }
    }
    Err(last)
}

#[cfg(not(feature = "test-dns-faults"))]
fn adapter_servers(iface: &NetInterface) -> Vec<SocketAddr> {
    crate::interfaces::dns_servers(iface.id.if_index).into_iter().map(|ip| SocketAddr::new(ip, 53)).collect()
}

/// Under the test feature the servers are the test's: a machine's own never
/// answer a test.
#[cfg(feature = "test-dns-faults")]
fn adapter_servers(iface: &NetInterface) -> Vec<SocketAddr> {
    super::client::test_dns::servers_for(iface.id.if_index)
}

/// One server asked for `host`'s IPv4 and IPv6 addresses at once, from a
/// socket bound to `iface`. Only an answer from that server, to the id and
/// the question asked, counts.
async fn ask(iface: &NetInterface, server: SocketAddr, host: &str) -> std::result::Result<(Vec<IpAddr>, Duration), String> {
    let (socket, _, _) = super::quic::bound_udp_socket(iface, &server).map_err(|e| e.to_string())?;
    socket.set_nonblocking(true).map_err(|e| e.to_string())?;
    let socket = tokio::net::UdpSocket::from_std(socket).map_err(|e| e.to_string())?;
    let questions = [(wire::TYPE_A, rand::random::<u16>()), (wire::TYPE_AAAA, rand::random::<u16>())];
    for (qtype, id) in questions {
        let q = wire::query(id, host, qtype).ok_or("not a name that can be asked")?;
        socket.send_to(&q, server).await.map_err(|e| e.to_string())?;
    }
    let deadline = tokio::time::Instant::now() + QUERY_TIMEOUT;
    let mut answered = [false; 2];
    let (mut addrs, mut ttl) = (Vec::new(), u32::MAX);
    let mut buf = vec![0u8; wire::MAX_PACKET];
    while !answered.iter().all(|a| *a) {
        let Ok(got) = tokio::time::timeout_at(deadline, socket.recv_from(&mut buf)).await else { break };
        let (n, from) = got.map_err(|e| e.to_string())?;
        if from != server {
            continue;
        }
        for (i, (qtype, id)) in questions.iter().enumerate() {
            if answered[i] {
                continue;
            }
            if let Some(a) = wire::answer(&buf[..n], *id, host, *qtype) {
                answered[i] = true;
                for ip in a.addrs {
                    if !addrs.contains(&ip) {
                        addrs.push(ip);
                    }
                }
                if let Some(t) = a.ttl {
                    ttl = ttl.min(t);
                }
            }
        }
    }
    if !answered.iter().any(|a| *a) {
        return Err("no answer".into());
    }
    let ttl = if ttl == u32::MAX { Duration::ZERO } else { Duration::from_secs(u64::from(ttl)) };
    Ok((addrs, ttl))
}

/// The DNS message format (RFC 1035 section 4), as much as asking for one
/// name's addresses needs. Everything read is bounded: a hostile or broken
/// answer is ignored, never followed.
pub(crate) mod wire {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    pub const TYPE_A: u16 = 1;
    pub const TYPE_AAAA: u16 = 28;
    const TYPE_CNAME: u16 = 5;
    const CLASS_IN: u16 = 1;
    /// The largest answer read; a larger one arrives cut and is not used.
    pub const MAX_PACKET: usize = 4096;
    const MAX_RECORDS: usize = 64;
    const MAX_POINTERS: usize = 16;

    /// The addresses an answer gives the name asked, through the aliases it
    /// gives on the way; and their least TTL (`None` with none).
    #[derive(Debug, PartialEq, Eq)]
    pub struct Answer {
        pub addrs: Vec<IpAddr>,
        pub ttl: Option<u32>,
    }

    /// A query for `name`'s records of `qtype`, recursion desired.
    pub fn query(id: u16, name: &str, qtype: u16) -> Option<Vec<u8>> {
        let mut q = Vec::with_capacity(32 + name.len());
        q.extend_from_slice(&id.to_be_bytes());
        q.extend_from_slice(&0x0100u16.to_be_bytes()); // RD
        q.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT
        q.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        let name = name.trim_end_matches('.');
        if name.is_empty() || name.len() > 253 {
            return None;
        }
        for label in name.split('.') {
            if label.is_empty() || label.len() > 63 || !label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
                return None;
            }
            q.push(label.len() as u8);
            q.extend_from_slice(label.as_bytes());
        }
        q.push(0);
        q.extend_from_slice(&qtype.to_be_bytes());
        q.extend_from_slice(&CLASS_IN.to_be_bytes());
        Some(q)
    }

    fn u16_at(p: &[u8], at: usize) -> Option<u16> {
        Some(u16::from_be_bytes([*p.get(at)?, *p.get(at + 1)?]))
    }

    fn u32_at(p: &[u8], at: usize) -> Option<u32> {
        Some(u32::from_be_bytes([*p.get(at)?, *p.get(at + 1)?, *p.get(at + 2)?, *p.get(at + 3)?]))
    }

    /// The name at `at`, lowercase, and where the record goes on after it.
    fn name_at(p: &[u8], mut at: usize) -> Option<(String, usize)> {
        let mut out = String::new();
        let mut after = None;
        let mut jumps = 0;
        loop {
            let len = *p.get(at)? as usize;
            match len & 0xc0 {
                0x00 if len == 0 => {
                    return Some((out, after.unwrap_or(at + 1)));
                }
                0x00 => {
                    let label = p.get(at + 1..at + 1 + len)?;
                    if !out.is_empty() {
                        out.push('.');
                    }
                    out.extend(label.iter().map(|b| b.to_ascii_lowercase() as char));
                    if out.len() > 255 {
                        return None;
                    }
                    at += 1 + len;
                }
                0xc0 => {
                    jumps += 1;
                    if jumps > MAX_POINTERS {
                        return None;
                    }
                    let to = (u16_at(p, at)? & 0x3fff) as usize;
                    after.get_or_insert(at + 2);
                    // Only backwards: a pointer forward or to itself loops.
                    if to >= at {
                        return None;
                    }
                    at = to;
                }
                _ => return None,
            }
        }
    }

    /// What `packet` answers to the query `id` for `name`'s `qtype`
    /// records; `None` when it is not that answer or cannot be read. A
    /// refusal or "no such name" is an answer with no addresses.
    pub fn answer(packet: &[u8], id: u16, name: &str, qtype: u16) -> Option<Answer> {
        if packet.len() > MAX_PACKET || u16_at(packet, 0)? != id {
            return None;
        }
        let flags = u16_at(packet, 2)?;
        // A response, a standard query, not cut short.
        if flags & 0x8000 == 0 || flags & 0x7800 != 0 || flags & 0x0200 != 0 {
            return None;
        }
        let (qd, an) = (u16_at(packet, 4)?, u16_at(packet, 6)? as usize);
        if qd != 1 || an > MAX_RECORDS {
            return None;
        }
        let want = name.trim_end_matches('.').to_ascii_lowercase();
        let (qname, at) = name_at(packet, 12)?;
        if qname != want || u16_at(packet, at)? != qtype || u16_at(packet, at + 2)? != CLASS_IN {
            return None;
        }
        if flags & 0x000f != 0 {
            return Some(Answer { addrs: Vec::new(), ttl: None });
        }
        let mut at = at + 4;
        let mut owners = vec![want];
        let mut addrs = Vec::new();
        let mut ttl: Option<u32> = None;
        for _ in 0..an {
            let (owner, next) = name_at(packet, at)?;
            let rtype = u16_at(packet, next)?;
            let class = u16_at(packet, next + 2)?;
            let rttl = u32_at(packet, next + 4)?;
            let len = u16_at(packet, next + 8)? as usize;
            let data_at = next + 10;
            let data = packet.get(data_at..data_at + len)?;
            at = data_at + len;
            // Records about other names are not this answer's to give.
            if class != CLASS_IN || !owners.contains(&owner) {
                continue;
            }
            match rtype {
                TYPE_CNAME => {
                    let (alias, _) = name_at(packet, data_at)?;
                    if owners.len() < 8 && !owners.contains(&alias) {
                        owners.push(alias);
                    }
                    ttl = Some(ttl.map_or(rttl, |t| t.min(rttl)));
                }
                TYPE_A if qtype == TYPE_A && len == 4 => {
                    addrs.push(IpAddr::V4(Ipv4Addr::new(data[0], data[1], data[2], data[3])));
                    ttl = Some(ttl.map_or(rttl, |t| t.min(rttl)));
                }
                TYPE_AAAA if qtype == TYPE_AAAA && len == 16 => {
                    let mut b = [0u8; 16];
                    b.copy_from_slice(data);
                    addrs.push(IpAddr::V6(Ipv6Addr::from(b)));
                    ttl = Some(ttl.map_or(rttl, |t| t.min(rttl)));
                }
                _ => {}
            }
        }
        let ttl = ttl.filter(|_| !addrs.is_empty());
        Some(Answer { addrs, ttl })
    }

    #[cfg(test)]
    pub(crate) mod build {
        //! Answers to put on the wire in tests.
        use super::*;

        pub enum Rec<'a> {
            A(&'a str, Ipv4Addr, u32),
            Aaaa(&'a str, Ipv6Addr, u32),
            Cname(&'a str, &'a str, u32),
        }

        fn name(out: &mut Vec<u8>, n: &str) {
            for l in n.split('.') {
                out.push(l.len() as u8);
                out.extend_from_slice(l.as_bytes());
            }
            out.push(0);
        }

        pub fn response(id: u16, qname: &str, qtype: u16, rcode: u16, recs: &[Rec]) -> Vec<u8> {
            let mut p = Vec::new();
            p.extend_from_slice(&id.to_be_bytes());
            p.extend_from_slice(&(0x8180u16 | rcode).to_be_bytes());
            p.extend_from_slice(&1u16.to_be_bytes());
            p.extend_from_slice(&(recs.len() as u16).to_be_bytes());
            p.extend_from_slice(&[0, 0, 0, 0]);
            name(&mut p, qname);
            p.extend_from_slice(&qtype.to_be_bytes());
            p.extend_from_slice(&CLASS_IN.to_be_bytes());
            for r in recs {
                let (owner, t, ttl, data): (&str, u16, u32, Vec<u8>) = match r {
                    Rec::A(o, ip, ttl) => (o, TYPE_A, *ttl, ip.octets().to_vec()),
                    Rec::Aaaa(o, ip, ttl) => (o, TYPE_AAAA, *ttl, ip.octets().to_vec()),
                    Rec::Cname(o, to, ttl) => {
                        let mut d = Vec::new();
                        name(&mut d, to);
                        (o, TYPE_CNAME, *ttl, d)
                    }
                };
                name(&mut p, owner);
                p.extend_from_slice(&t.to_be_bytes());
                p.extend_from_slice(&CLASS_IN.to_be_bytes());
                p.extend_from_slice(&ttl.to_be_bytes());
                p.extend_from_slice(&(data.len() as u16).to_be_bytes());
                p.extend_from_slice(&data);
            }
            p
        }
    }

    #[cfg(test)]
    mod tests {
        use super::build::{response, Rec};
        use super::*;

        const N: &str = "dl.example.com";

        #[test]
        fn a_query_is_well_formed_and_odd_names_are_not_asked() {
            let q = query(0xbeef, "Dl.Example.com.", TYPE_AAAA).unwrap();
            assert_eq!(&q[..4], &[0xbe, 0xef, 0x01, 0x00]);
            assert_eq!(&q[12..], b"\x02Dl\x07Example\x03com\x00\x00\x1c\x00\x01");
            for bad in ["", ".", "a..b", &"x".repeat(64), "sp ace.com", "quote\".com", &format!("{}.com", "a.".repeat(130))] {
                assert_eq!(query(1, bad, TYPE_A), None, "{bad:?}");
            }
        }

        #[test]
        fn addresses_are_read_through_an_alias_with_the_least_ttl() {
            let p = response(7, N, TYPE_A, 0, &[Rec::Cname(N, "edge.cdn.net", 300), Rec::A("edge.cdn.net", Ipv4Addr::new(192, 0, 2, 8), 40), Rec::A("edge.cdn.net", Ipv4Addr::new(192, 0, 2, 9), 50)]);
            let a = answer(&p, 7, "DL.example.com", TYPE_A).unwrap();
            assert_eq!(a.addrs, vec![IpAddr::from([192, 0, 2, 8]), IpAddr::from([192, 0, 2, 9])]);
            assert_eq!(a.ttl, Some(40));
            let p = response(8, N, TYPE_AAAA, 0, &[Rec::Aaaa(N, "2001:db8::1".parse().unwrap(), 30)]);
            assert_eq!(answer(&p, 8, N, TYPE_AAAA).unwrap().addrs, vec!["2001:db8::1".parse::<IpAddr>().unwrap()]);
        }

        #[test]
        fn an_answer_to_something_else_is_not_this_answer() {
            let p = response(7, N, TYPE_A, 0, &[Rec::A(N, Ipv4Addr::new(192, 0, 2, 8), 40)]);
            assert_eq!(answer(&p, 8, N, TYPE_A), None, "another id");
            assert_eq!(answer(&p, 7, "other.example.com", TYPE_A), None, "another question");
            assert_eq!(answer(&p, 7, N, TYPE_AAAA), None, "another type");
            let mut q = p.clone();
            q[2] &= 0x7f;
            assert_eq!(answer(&q, 7, N, TYPE_A), None, "a query, not a response");
            let mut tc = p.clone();
            tc[2] |= 0x02;
            assert_eq!(answer(&tc, 7, N, TYPE_A), None, "cut short");
        }

        #[test]
        fn records_for_other_names_are_never_taken() {
            // A poisoning attempt: an address for a name nobody asked about,
            // and an alias's address given before the alias.
            let p = response(9, N, TYPE_A, 0, &[Rec::A("bank.example", Ipv4Addr::new(203, 0, 113, 1), 999), Rec::A("later.alias", Ipv4Addr::new(203, 0, 113, 2), 999), Rec::Cname(N, "later.alias", 60)]);
            let a = answer(&p, 9, N, TYPE_A).unwrap();
            assert!(a.addrs.is_empty(), "{:?}", a.addrs);
            assert_eq!(a.ttl, None);
        }

        #[test]
        fn no_such_name_is_an_answer_without_addresses() {
            let p = response(3, N, TYPE_A, 3, &[]);
            assert_eq!(answer(&p, 3, N, TYPE_A), Some(Answer { addrs: vec![], ttl: None }));
        }

        #[test]
        fn broken_and_hostile_packets_are_ignored() {
            let good = response(5, N, TYPE_A, 0, &[Rec::A(N, Ipv4Addr::new(192, 0, 2, 1), 10)]);
            // Every truncation of a good answer.
            for cut in 0..good.len() {
                let _ = answer(&good[..cut], 5, N, TYPE_A);
            }
            // A pointer to itself, and one forward.
            let mut looped = good.clone();
            let at = 12 + N.len() + 2 + 4;
            looped[at] = 0xc0;
            looped[at + 1] = at as u8;
            assert_eq!(answer(&looped, 5, N, TYPE_A), None);
            looped[at + 1] = (at + 4) as u8;
            assert_eq!(answer(&looped, 5, N, TYPE_A), None);
            // A record length past the end.
            let mut long = good.clone();
            let len_at = good.len() - 6;
            long[len_at] = 0xff;
            assert_eq!(answer(&long, 5, N, TYPE_A), None);
            // An A record that is not four bytes is not an address.
            let mut odd = good[..good.len() - 6].to_vec();
            odd.extend_from_slice(&[0, 5, 1, 2, 3, 4, 5]);
            assert!(answer(&odd, 5, N, TYPE_A).is_none_or(|a| a.addrs.is_empty()));
            // Too many records, and too large.
            let mut many = good.clone();
            many[6] = 0xff;
            assert_eq!(answer(&many, 5, N, TYPE_A), None);
            assert_eq!(answer(&vec![0u8; MAX_PACKET + 1], 0, N, TYPE_A), None);
            // Random bytes.
            let mut x: u32 = 0x9e37_79b9;
            for _ in 0..2000 {
                let len = (x % 600) as usize;
                let mut p = Vec::with_capacity(len);
                for _ in 0..len {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    p.push(x as u8);
                }
                let _ = answer(&p, u16::from_be_bytes([p.first().copied().unwrap_or(0), p.get(1).copied().unwrap_or(0)]), N, TYPE_A);
            }
        }
    }
}
