// SPDX-License-Identifier: AGPL-3.0-only
//! The torrent IP filter: addresses no peer connection, tracker or web seed
//! may use (Torrent program S11 row 7).
//!
//! Lists come as text in the formats blocklists are published in, read here
//! in Rust and merged into as few ranges as they cover, then handed to
//! libtorrent whole. What it covers: peers, outgoing and incoming, however
//! they were found (tracker, DHT, PEX, local discovery, a magnet link, resume
//! data); trackers and web seeds by address. What it cannot cover: a host
//! name a SOCKS5 proxy resolves (the address is never known here). It is a
//! list of addresses, not anonymity.
//!
//! Formats, one rule per line (blank lines and `#`, `//`, `;` comments
//! skipped):
//! * an address: `203.0.113.7`, `2001:db8::1`
//! * a CIDR block: `203.0.113.0/24`, `2001:db8::/32`
//! * a range: `203.0.113.0-203.0.113.255` (spaces allowed around `-`)
//! * P2P (PeerGuardian): `description:203.0.113.0-203.0.113.255`
//! * DAT (eMule): `203.000.113.000 - 203.000.113.255 , 000 , description`;
//!   access level 128 and above means "allowed", so such a line blocks nothing.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;

use voltget_torrent_lt::IpRange;

/// A list read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IpFilter {
    /// Blocked ranges, merged: sorted, none overlapping or touching.
    pub ranges: Vec<IpRange>,
    /// Lines that gave a blocking rule.
    pub rules: usize,
    /// Lines that could not be read (not comments or blank).
    pub rejected: usize,
    /// The first few of them, by line number (1-based), to say where.
    pub first_rejected: Vec<usize>,
}

impl IpFilter {
    /// Read a list. Never fails: what cannot be read is counted.
    pub fn parse(text: &str) -> Self {
        let mut v4: Vec<(u32, u32)> = Vec::new();
        let mut v6: Vec<(u128, u128)> = Vec::new();
        let mut out = Self::default();
        for (n, raw) in text.lines().enumerate() {
            let line = raw.trim().trim_start_matches('\u{feff}');
            if line.is_empty() || line.starts_with('#') || line.starts_with("//") || line.starts_with(';') {
                continue;
            }
            match rule(line) {
                Some(Rule::Block(a, b)) => {
                    out.rules += 1;
                    match (a, b) {
                        (IpAddr::V4(a), IpAddr::V4(b)) => v4.push((u32::from(a), u32::from(b))),
                        (IpAddr::V6(a), IpAddr::V6(b)) => v6.push((u128::from(a), u128::from(b))),
                        _ => unreachable!("rule() never mixes families"),
                    }
                }
                Some(Rule::Allowed) => {}
                None => {
                    out.rejected += 1;
                    if out.first_rejected.len() < 10 {
                        out.first_rejected.push(n + 1);
                    }
                }
            }
        }
        out.ranges = merge(v4).into_iter().map(|(a, b)| range(IpAddr::V4(Ipv4Addr::from(a)), IpAddr::V4(Ipv4Addr::from(b)))).collect();
        out.ranges.extend(merge(v6).into_iter().map(|(a, b)| range(IpAddr::V6(Ipv6Addr::from(a)), IpAddr::V6(Ipv6Addr::from(b)))));
        out
    }

    /// Whether `ip` is blocked (a binary search over the merged ranges).
    pub fn blocks(&self, ip: IpAddr) -> bool {
        let i = self.ranges.partition_point(|r| key(r.last) < key(ip));
        self.ranges.get(i).is_some_and(|r| key(r.first) <= key(ip) && key(ip) <= key(r.last))
    }

    /// The compiled list as VoltGet keeps it on disk: a header, the ranges,
    /// and a SHA-256 of all of it, so a damaged file is told from a list.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(16 + self.ranges.len() * 33 + 32);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&(self.ranges.len() as u64).to_le_bytes());
        out.extend_from_slice(&(self.rules as u64).to_le_bytes());
        out.extend_from_slice(&(self.rejected as u64).to_le_bytes());
        for r in &self.ranges {
            match (r.first, r.last) {
                (IpAddr::V4(a), IpAddr::V4(b)) => {
                    out.push(4);
                    out.extend_from_slice(&a.octets());
                    out.extend_from_slice(&b.octets());
                }
                (IpAddr::V6(a), IpAddr::V6(b)) => {
                    out.push(6);
                    out.extend_from_slice(&a.octets());
                    out.extend_from_slice(&b.octets());
                }
                _ => unreachable!("ranges never mix families"),
            }
        }
        let digest = ring::digest::digest(&ring::digest::SHA256, &out);
        out.extend_from_slice(digest.as_ref());
        out
    }

    /// Read what [`Self::to_bytes`] wrote. `None` for anything else, a
    /// damaged or cut-short file included: the caller then fails closed.
    pub fn from_bytes(b: &[u8]) -> Option<Self> {
        if b.len() < MAGIC.len() + 24 + 32 {
            return None;
        }
        let (body, sum) = b.split_at(b.len() - 32);
        if ring::digest::digest(&ring::digest::SHA256, body).as_ref() != sum || !body.starts_with(MAGIC) {
            return None;
        }
        let u64_at = |at: usize| body.get(at..at + 8).map(|x| u64::from_le_bytes(x.try_into().unwrap()));
        let at = MAGIC.len();
        let count = usize::try_from(u64_at(at)?).ok()?;
        let rules = usize::try_from(u64_at(at + 8)?).ok()?;
        let rejected = usize::try_from(u64_at(at + 16)?).ok()?;
        let mut i = at + 24;
        let mut ranges = Vec::with_capacity(count.min(4_000_000));
        for _ in 0..count {
            match *body.get(i)? {
                4 => {
                    let a: [u8; 4] = body.get(i + 1..i + 5)?.try_into().ok()?;
                    let z: [u8; 4] = body.get(i + 5..i + 9)?.try_into().ok()?;
                    ranges.push(range(IpAddr::V4(a.into()), IpAddr::V4(z.into())));
                    i += 9;
                }
                6 => {
                    let a: [u8; 16] = body.get(i + 1..i + 17)?.try_into().ok()?;
                    let z: [u8; 16] = body.get(i + 17..i + 33)?.try_into().ok()?;
                    ranges.push(range(IpAddr::V6(a.into()), IpAddr::V6(z.into())));
                    i += 33;
                }
                _ => return None,
            }
        }
        (i == body.len()).then_some(Self { ranges, rules, rejected, first_rejected: Vec::new() })
    }

    /// Read the kept list at `path`.
    pub fn load(path: &Path) -> std::io::Result<Self> {
        let b = std::fs::read(path)?;
        Self::from_bytes(&b).ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidData, "the IP filter file is damaged"))
    }

    /// Keep it at `path` (written whole, then renamed into place).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        crate::resume::write_atomic(path, &self.to_bytes())
    }
}

const MAGIC: &[u8] = b"VGIPFILTER1\n";

fn range(first: IpAddr, last: IpAddr) -> IpRange {
    IpRange { first, last, blocked: true }
}

/// An address as one ordered number, IPv4 before IPv6.
fn key(ip: IpAddr) -> (u8, u128) {
    match ip {
        IpAddr::V4(a) => (4, u128::from(u32::from(a))),
        IpAddr::V6(a) => (6, u128::from(a)),
    }
}

enum Rule {
    Block(IpAddr, IpAddr),
    /// A DAT line with an access level that allows.
    Allowed,
}

fn rule(line: &str) -> Option<Rule> {
    // DAT: "first - last , level , description" (a P2P description may hold
    // commas too: only a line whose first two fields read as DAT is DAT).
    if let Some((span, rest)) = line.split_once(',') {
        let level = rest.split(',').next().and_then(|l| l.trim().parse::<u32>().ok());
        if let (Some(level), Some((a, b))) = (level, span_of(span)) {
            return Some(if level >= 128 { Rule::Allowed } else { Rule::Block(a, b) });
        }
    }
    if let Some((a, b)) = span_of(line) {
        return Some(Rule::Block(a, b));
    }
    // P2P: "description:first-last" (the description may hold ':' itself).
    let (_, span) = line.rsplit_once(':')?;
    let (a, b) = span_of(span)?;
    a.is_ipv4().then_some(Rule::Block(a, b))
}

/// `first-last`, `ip/len` or one address: the range it covers, first ≤ last,
/// both of one family.
fn span_of(s: &str) -> Option<(IpAddr, IpAddr)> {
    let s = s.trim();
    if let Some((ip, len)) = s.split_once('/') {
        let ip = addr(ip)?;
        let len: u32 = len.trim().parse().ok()?;
        return match ip {
            IpAddr::V4(a) if len <= 32 => {
                let mask = if len == 0 { 0 } else { u32::MAX << (32 - len) };
                let first = u32::from(a) & mask;
                Some((IpAddr::V4(first.into()), IpAddr::V4((first | !mask).into())))
            }
            IpAddr::V6(a) if len <= 128 => {
                let mask = if len == 0 { 0 } else { u128::MAX << (128 - len) };
                let first = u128::from(a) & mask;
                Some((IpAddr::V6(first.into()), IpAddr::V6((first | !mask).into())))
            }
            _ => None,
        };
    }
    if let Some((a, b)) = s.split_once('-') {
        let (a, b) = (addr(a)?, addr(b)?);
        return (a.is_ipv4() == b.is_ipv4() && key(a) <= key(b)).then_some((a, b));
    }
    let a = addr(s)?;
    Some((a, a))
}

/// One address; IPv4 octets may carry leading zeros (DAT lists write them).
fn addr(s: &str) -> Option<IpAddr> {
    let s = s.trim();
    if s.contains(':') {
        return s.parse::<Ipv6Addr>().ok().map(IpAddr::V6);
    }
    let mut o = [0u8; 4];
    let mut parts = s.split('.');
    for x in &mut o {
        let p = parts.next()?;
        if p.is_empty() || p.len() > 3 || !p.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        *x = p.parse::<u16>().ok().and_then(|v| u8::try_from(v).ok())?;
    }
    parts.next().is_none().then_some(IpAddr::V4(Ipv4Addr::from(o)))
}

/// Sort and merge ranges that overlap or touch.
fn merge<T: Copy + Ord + num_like::Succ>(mut v: Vec<(T, T)>) -> Vec<(T, T)> {
    v.sort_unstable();
    let mut out: Vec<(T, T)> = Vec::with_capacity(v.len());
    for (a, b) in v {
        match out.last_mut() {
            Some(last) if a <= last.1.succ_or_max() => {
                if b > last.1 {
                    last.1 = b;
                }
            }
            _ => out.push((a, b)),
        }
    }
    out
}

mod num_like {
    pub trait Succ {
        fn succ_or_max(self) -> Self;
    }
    impl Succ for u32 {
        fn succ_or_max(self) -> Self {
            self.saturating_add(1)
        }
    }
    impl Succ for u128 {
        fn succ_or_max(self) -> Self {
            self.saturating_add(1)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn every_format_is_read_and_overlaps_are_merged() {
        let text = "\u{feff}# a comment\n\
            // another\n\
            ; and another\n\
            \n\
            203.0.113.7\n\
            198.51.100.0/24\n\
            198.51.100.128-198.51.101.10\n\
            Some Corp, Inc.:192.0.2.0-192.0.2.255\n\
            010.000.000.000 - 010.255.255.255 , 000 , private range\n\
            172.016.000.000 - 172.031.255.255 , 200 , allowed by its level\n\
            2001:db8::/32\n\
            2001:db9::1 - 2001:db9::ff\n\
            not an address\n\
            300.1.1.1\n\
            10.0.0.9-10.0.0.1\n";
        let f = IpFilter::parse(text);
        assert_eq!(f.rules, 7, "{f:?}");
        assert_eq!(f.rejected, 3, "{f:?}");
        assert_eq!(f.first_rejected, vec![13, 14, 15]);
        for blocked in ["203.0.113.7", "198.51.100.0", "198.51.101.10", "192.0.2.77", "10.200.3.4", "2001:db8:ffff::1", "2001:db9::80"] {
            assert!(f.blocks(ip(blocked)), "{blocked}");
        }
        for allowed in ["203.0.113.8", "198.51.101.11", "172.20.0.1", "2001:db9::100", "127.0.0.1", "::1"] {
            assert!(!f.blocks(ip(allowed)), "{allowed}");
        }
        // 198.51.100.0/24 and 198.51.100.128-198.51.101.10 overlap: one range.
        assert!(f.ranges.iter().any(|r| r.first == ip("198.51.100.0") && r.last == ip("198.51.101.10")), "{:?}", f.ranges);
        assert!(f.ranges.iter().all(|r| r.blocked));
    }

    #[test]
    fn touching_ranges_merge_and_the_ends_of_the_space_are_safe() {
        let f = IpFilter::parse("1.0.0.0-1.0.0.9\n1.0.0.10-1.0.0.20\n255.255.255.255\n0.0.0.0/0\n::/0\n");
        assert_eq!(f.ranges.len(), 2, "all of IPv4 and all of IPv6: {:?}", f.ranges);
        assert!(f.blocks(ip("255.255.255.255")) && f.blocks(ip("0.0.0.0")) && f.blocks(ip("ffff::1")));
    }

    #[test]
    fn the_kept_file_reads_back_and_a_damaged_one_never_does() {
        let f = IpFilter::parse("203.0.113.0/24\n2001:db8::/48\n");
        let b = f.to_bytes();
        let back = IpFilter::from_bytes(&b).unwrap();
        assert_eq!((back.ranges.clone(), back.rules), (f.ranges.clone(), f.rules));
        for cut in [1, 10, b.len() / 2, b.len() - 1] {
            assert!(IpFilter::from_bytes(&b[..cut]).is_none(), "cut at {cut}");
        }
        for i in [0, 20, b.len() / 2, b.len() - 1] {
            let mut d = b.clone();
            d[i] ^= 0x40;
            assert!(IpFilter::from_bytes(&d).is_none(), "byte {i} flipped");
        }
        assert!(IpFilter::from_bytes(b"").is_none());
    }

    #[test]
    fn a_million_ranges_load_quickly() {
        let mut text = String::with_capacity(40_000_000);
        for i in 0..1_000_000u32 {
            let a = Ipv4Addr::from(i.wrapping_mul(4096));
            let z = Ipv4Addr::from(i.wrapping_mul(4096) + 1000);
            text.push_str(&format!("list entry {i}:{a}-{z}\n"));
        }
        let t = std::time::Instant::now();
        let f = IpFilter::parse(&text);
        let parse = t.elapsed();
        let t = std::time::Instant::now();
        let back = IpFilter::from_bytes(&f.to_bytes()).unwrap();
        let reload = t.elapsed();
        eprintln!("1M ranges: parsed in {parse:?}, kept file read back in {reload:?}, {} ranges, {} bytes", f.ranges.len(), f.to_bytes().len());
        assert_eq!(f.rules, 1_000_000);
        assert_eq!(back.ranges.len(), f.ranges.len());
        // Generous for an unoptimised test build; release is far faster.
        assert!(parse < std::time::Duration::from_secs(60) && reload < std::time::Duration::from_secs(20), "{parse:?} {reload:?}");
    }
}
