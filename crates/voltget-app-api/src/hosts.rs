// SPDX-License-Identifier: AGPL-3.0-only
//! One meaning for "this host" and "these hosts" (IDM-REA feature 5).
//!
//! A host is compared in one form: lower case, international names in their
//! ASCII (punycode) form, no trailing dot, an IPv6 address without brackets,
//! never a port. A *pattern* names one site:
//!
//! * `example.com`, `*.example.com` or `.example.com`: that host and every
//!   host under it (`dl.example.com`), never one that merely ends the same
//!   way (`badexample.com`). The meaning Rules' domain condition has always
//!   had; `*.` and `.` are accepted for the habit other programs taught.
//! * An IPv4 or IPv6 address: that address only. Never a suffix: `1.5` is not
//!   a pattern, and does not match `192.168.1.5`.
//!
//! The most specific pattern that matches wins: an address over a name, more
//! labels over fewer. Nothing here widens anything: a pattern only selects
//! hosts for a setting that limits them.

use std::net::IpAddr;

use crate::dto::{ServerLimit, MAX_SERVER_LIMITS};

/// `host` in its one form, or `None` when it is not a host name or address.
pub fn normalise_host(host: &str) -> Option<String> {
    let h = host.trim();
    let h = h.strip_prefix('[').and_then(|x| x.strip_suffix(']')).unwrap_or(h);
    let h = h.trim_end_matches('.');
    if h.is_empty() || h.contains(['/', '\\', ' ', '@', '?', '#', '*']) {
        return None;
    }
    if let Ok(ip) = h.parse::<IpAddr>() {
        return Some(ip.to_string());
    }
    if h.contains(':') {
        return None;
    }
    match url::Host::parse(h).ok()? {
        url::Host::Domain(d) => {
            let d = d.trim_end_matches('.').to_string();
            (!d.is_empty()).then_some(d)
        }
        // The URL standard reads `1.5` or `0x7f.1` as an address; written by a
        // person they are not one, and not a name either.
        url::Host::Ipv4(_) | url::Host::Ipv6(_) => None,
    }
}

/// A site, as a user names one for a setting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostPattern {
    /// One address.
    Address(String),
    /// A name and every host under it.
    Domain(String),
}

impl HostPattern {
    /// Read a pattern, or say why it is not one.
    pub fn parse(pattern: &str) -> Result<Self, &'static str> {
        let p = pattern.trim();
        let p = p.strip_prefix("*.").or_else(|| p.strip_prefix('.')).unwrap_or(p);
        if p.is_empty() {
            return Err("a site is a host name such as example.com, or an address");
        }
        let host = normalise_host(p).ok_or("a site is a host name such as example.com, or an address")?;
        Ok(if host.parse::<IpAddr>().is_ok() { HostPattern::Address(host) } else { HostPattern::Domain(host) })
    }

    /// The pattern in its one form, as it is kept.
    pub fn as_str(&self) -> &str {
        match self {
            HostPattern::Address(a) | HostPattern::Domain(a) => a,
        }
    }

    /// Whether `host` (any form) is this site.
    pub fn matches(&self, host: &str) -> bool {
        normalise_host(host).is_some_and(|h| self.matches_normalised(&h))
    }

    /// [`Self::matches`] for a host already in the one form
    /// ([`normalise_host`]): for matching many patterns against one host.
    pub fn matches_normalised(&self, h: &str) -> bool {
        match self {
            HostPattern::Address(a) => h == a,
            HostPattern::Domain(d) => h == d || h.strip_suffix(d.as_str()).is_some_and(|rest| rest.ends_with('.')),
        }
    }

    /// How specific the pattern is: an address beats any name, and a name
    /// with more labels beats one with fewer.
    pub fn specificity(&self) -> usize {
        match self {
            HostPattern::Address(_) => usize::MAX,
            HostPattern::Domain(d) => d.split('.').count(),
        }
    }
}

/// The most specific of `patterns` that matches `host`, with its index.
pub fn most_specific<'a, I>(patterns: I, host: &str) -> Option<(usize, &'a HostPattern)>
where
    I: IntoIterator<Item = &'a HostPattern>,
{
    patterns
        .into_iter()
        .enumerate()
        .filter(|(_, p)| p.matches(host))
        .max_by_key(|(i, p)| (p.specificity(), std::cmp::Reverse(*i)))
}

/// A site as kept: folded, without `*.`, a leading or a trailing dot, so it
/// reads as typed; `None` when it is no site.
fn kept_site(site: &str) -> Option<String> {
    let s = site.trim().to_lowercase();
    let s = s.trim_start_matches("*.").trim_start_matches('.').trim_end_matches('.').to_string();
    (!s.is_empty() && HostPattern::parse(&s).is_ok()).then_some(s)
}

/// `limits` as a user may set them, or why not: each site a host name or an
/// address, each cap 1 to 64, at most [`MAX_SERVER_LIMITS`], no site twice.
pub fn cleaned_server_limits(limits: Vec<ServerLimit>) -> Result<Vec<ServerLimit>, String> {
    if limits.len() > MAX_SERVER_LIMITS {
        return Err(format!("at most {MAX_SERVER_LIMITS} sites can have a connection limit of their own"));
    }
    let mut out: Vec<ServerLimit> = Vec::with_capacity(limits.len());
    let mut seen: Vec<HostPattern> = Vec::new();
    for l in limits {
        let site = kept_site(&l.site).ok_or_else(|| format!("{} is not a site: write a host name such as example.com, or an address", l.site.trim()))?;
        if !(1..=64).contains(&l.max_connections) {
            return Err(format!("{site}: a server can be limited to 1 to 64 connections"));
        }
        let p = HostPattern::parse(&site).expect("kept sites parse");
        if seen.contains(&p) {
            return Err(format!("{site} is listed twice"));
        }
        seen.push(p);
        out.push(ServerLimit { site, max_connections: l.max_connections });
    }
    Ok(out)
}

/// What was saved, made usable: an entry [`cleaned_server_limits`] would
/// refuse is dropped (an unreadable site, a cap out of range, a later
/// duplicate), and no more than [`MAX_SERVER_LIMITS`] are kept.
pub fn repaired_server_limits(limits: Vec<ServerLimit>) -> Vec<ServerLimit> {
    let mut seen: Vec<HostPattern> = Vec::new();
    let mut out = Vec::new();
    for l in limits {
        let Some(site) = kept_site(&l.site) else { continue };
        let p = HostPattern::parse(&site).expect("kept sites parse");
        if (1..=64).contains(&l.max_connections) && !seen.contains(&p) && out.len() < MAX_SERVER_LIMITS {
            seen.push(p);
            out.push(ServerLimit { site, max_connections: l.max_connections });
        }
    }
    out
}

/// The sites' caps, parsed once for [`cap_for`].
pub fn caps_of(limits: &[ServerLimit]) -> Vec<(HostPattern, u32)> {
    limits.iter().filter_map(|l| HostPattern::parse(&l.site).ok().map(|p| (p, l.max_connections))).collect()
}

/// The cap the most specific of `caps` puts on connections to `url`'s server.
pub fn cap_for(caps: &[(HostPattern, u32)], url: &str) -> Option<usize> {
    let host = url::Url::parse(url).ok()?.host_str()?.to_string();
    let (i, _) = most_specific(caps.iter().map(|(p, _)| p), &host)?;
    Some(caps[i].1 as usize)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limit(site: &str, n: u32) -> ServerLimit {
        ServerLimit { site: site.into(), max_connections: n }
    }

    #[test]
    fn server_limits_are_checked_and_kept_as_typed() {
        let ok = cleaned_server_limits(vec![limit(" *.Example.COM. ", 2), limit("bücher.de", 4), limit("[2001:db8::1]", 1)]).unwrap();
        assert_eq!(ok, vec![limit("example.com", 2), limit("bücher.de", 4), limit("[2001:db8::1]", 1)]);
        assert!(cleaned_server_limits(vec![limit("example.com", 0)]).is_err());
        assert!(cleaned_server_limits(vec![limit("example.com", 65)]).is_err());
        assert!(cleaned_server_limits(vec![limit("https://x.com/", 2)]).is_err());
        assert!(cleaned_server_limits(vec![limit("1.5", 2)]).is_err());
        let twice = cleaned_server_limits(vec![limit("example.com", 2), limit("*.EXAMPLE.com", 3)]).unwrap_err();
        assert!(twice.contains("twice"), "{twice}");
        assert!(cleaned_server_limits((0..=MAX_SERVER_LIMITS as u32).map(|i| limit(&format!("s{i}.example"), 2)).collect()).is_err());
        assert_eq!(cleaned_server_limits(vec![]).unwrap(), vec![]);
    }

    #[test]
    fn a_saved_list_is_repaired_not_refused() {
        let got = repaired_server_limits(vec![limit("example.com", 2), limit("not a site", 2), limit("x.org", 99), limit("Example.com", 5), limit("y.org", 3)]);
        assert_eq!(got, vec![limit("example.com", 2), limit("y.org", 3)]);
    }

    #[test]
    fn the_cap_is_the_most_specific_sites() {
        let caps = caps_of(&[limit("example.com", 4), limit("dl.example.com", 2), limit("127.0.0.1", 1)]);
        assert_eq!(cap_for(&caps, "https://cdn.example.com/a"), Some(4));
        assert_eq!(cap_for(&caps, "https://a.dl.example.com:8443/a"), Some(2));
        assert_eq!(cap_for(&caps, "http://127.0.0.1:9000/a"), Some(1));
        assert_eq!(cap_for(&caps, "https://example.org/a"), None);
        assert_eq!(cap_for(&caps, "not a url"), None);
        assert_eq!(cap_for(&caps_of(&[limit("bücher.de", 3)]), "https://xn--bcher-kva.de/f"), Some(3));
    }

    #[test]
    fn hosts_have_one_form() {
        assert_eq!(normalise_host("Dl.EXAMPLE.com."), Some("dl.example.com".into()));
        assert_eq!(normalise_host("bücher.de"), Some("xn--bcher-kva.de".into()), "international names in ASCII");
        assert_eq!(normalise_host("xn--bcher-kva.de"), Some("xn--bcher-kva.de".into()));
        assert_eq!(normalise_host("[2001:DB8::1]"), Some("2001:db8::1".into()));
        assert_eq!(normalise_host("2001:db8:0:0:0:0:0:1"), Some("2001:db8::1".into()));
        assert_eq!(normalise_host("192.168.1.5"), Some("192.168.1.5".into()));
        for bad in ["", ".", "1.5", "0x7f.1", "example.com:8080", "https://x.com/", "a b.com", "user@host", "*"] {
            assert_eq!(normalise_host(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_name_is_itself_and_everything_under_it() {
        for written in ["example.com", "*.example.com", ".example.com", "EXAMPLE.com."] {
            let p = HostPattern::parse(written).unwrap();
            assert_eq!(p, HostPattern::Domain("example.com".into()), "{written}");
            assert!(p.matches("example.com"));
            assert!(p.matches("dl.Example.COM"));
            assert!(p.matches("a.b.example.com."));
            assert!(!p.matches("badexample.com"));
            assert!(!p.matches("example.com.evil.net"));
        }
        let idn = HostPattern::parse("bücher.de").unwrap();
        assert!(idn.matches("xn--bcher-kva.de"), "a name typed in Unicode matches the host a browser sends");
        assert!(idn.matches("dl.bücher.de"));
    }

    #[test]
    fn an_address_is_that_address_only() {
        let v4 = HostPattern::parse("192.168.1.5").unwrap();
        assert_eq!(v4, HostPattern::Address("192.168.1.5".into()));
        assert!(v4.matches("192.168.1.5"));
        assert!(!v4.matches("10.192.168.1.5"));
        assert!(HostPattern::parse("1.5").is_err(), "not a suffix of addresses");
        let v6 = HostPattern::parse("[2001:db8::1]").unwrap();
        assert!(v6.matches("2001:DB8:0::1"));
        assert!(!v6.matches("2001:db8::2"));
        for bad in ["", "*.", "*", "https://x.com/", "x.com:80", "a/b"] {
            assert!(HostPattern::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_most_specific_pattern_wins() {
        let ps: Vec<HostPattern> = ["example.com", "dl.example.com", "other.net", "example.com"]
            .iter()
            .map(|p| HostPattern::parse(p).unwrap())
            .collect();
        assert_eq!(most_specific(&ps, "a.dl.example.com").map(|(i, _)| i), Some(1));
        assert_eq!(most_specific(&ps, "www.example.com").map(|(i, _)| i), Some(0), "the first of equals");
        assert_eq!(most_specific(&ps, "nowhere.org"), None);
        let with_ip = vec![HostPattern::parse("10.0.0.1").unwrap(), HostPattern::parse("example.com").unwrap()];
        assert_eq!(most_specific(&with_ip, "10.0.0.1").map(|(i, _)| i), Some(0));
    }
}
