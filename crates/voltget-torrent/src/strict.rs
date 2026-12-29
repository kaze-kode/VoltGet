// SPDX-License-Identifier: AGPL-3.0-only
//! A torrent that must go through a SOCKS5 proxy, and only through it.
//!
//! A SOCKS5 proxy carries TCP connections: peers, web seeds and HTTP(S)
//! trackers, by host name (the proxy resolves it: nothing is looked up on
//! this computer). VoltGet does not send what BitTorrent also does over UDP
//! — the DHT, local discovery, uTP and UDP trackers — through it: many
//! proxies carry TCP only, and incoming connections never pass through a
//! proxy at all. With a proxy set, the engine turns the first three off and
//! does not listen; this module removes UDP trackers from a torrent's
//! announce list, so none of its traffic goes around the proxy.
//!
//! Only the announce list changes. The info dictionary — and so the info
//! hash, the torrent's identity — is copied byte for byte.

use bytes::Bytes;

/// A tracker the proxy can carry: HTTP or HTTPS, named by address or by host
/// name. libtorrent hands host names to the proxy (`proxy_hostnames`), and
/// follows a tracker's redirects through it the same way, so nothing is
/// looked up on this computer (proven in `tests/privacy.rs`, a name only the
/// proxy can resolve). A UDP tracker is skipped: it would need the proxy to
/// relay UDP, which VoltGet does not ask of it.
pub fn proxyable_tracker(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url.trim()) else { return false };
    matches!(u.scheme(), "http" | "https") && u.host().is_some()
}

/// The torrent with only trackers the proxy can carry, and how many it kept;
/// `None` if the bytes are not a bencoded dictionary.
pub fn with_proxyable_trackers(torrent: &[u8]) -> Option<(Bytes, usize)> {
    if torrent.first() != Some(&b'd') {
        return None;
    }
    let mut out = Vec::with_capacity(torrent.len());
    out.push(b'd');
    let mut pos = 1;
    let mut kept = 0;
    while *torrent.get(pos)? != b'e' {
        let key_end = skip(torrent, pos)?;
        let key = string_at(torrent, pos)?;
        let value_end = skip(torrent, key_end)?;
        let value = &torrent[key_end..value_end];
        match key {
            b"announce" => {
                if string_at(value, 0).is_some_and(|u| proxyable_tracker(&String::from_utf8_lossy(u))) {
                    out.extend_from_slice(&torrent[pos..value_end]);
                    kept += 1;
                }
            }
            b"announce-list" => {
                let tiers = filtered_tiers(value)?;
                kept += tiers.iter().map(Vec::len).sum::<usize>();
                if !tiers.is_empty() {
                    out.extend_from_slice(&torrent[pos..key_end]);
                    out.push(b'l');
                    for tier in tiers {
                        out.push(b'l');
                        for url in tier {
                            out.extend_from_slice(format!("{}:", url.len()).as_bytes());
                            out.extend_from_slice(url);
                        }
                        out.push(b'e');
                    }
                    out.push(b'e');
                }
            }
            _ => out.extend_from_slice(&torrent[pos..value_end]),
        }
        pos = value_end;
    }
    out.push(b'e');
    // Anything after the dictionary is not a torrent; keep it out.
    Some((Bytes::from(out), kept))
}

/// The torrent with `extra` trackers in its own announce list, as one more
/// tier after the ones it has; trackers it already names are not repeated.
/// `None` if the bytes are not a bencoded dictionary.
///
/// The engine keeps a torrent's `.torrent` bytes across restarts but not the
/// trackers it was given beside them (librqbit 9.0.1 restores a stored
/// torrent from its bytes alone), so a magnet's trackers have to be in the
/// bytes to outlive a restart. Only the announce keys change; every other
/// key, the info dictionary among them, is copied byte for byte, and the
/// keys stay in the sorted order bencode requires.
pub fn with_trackers(torrent: &[u8], extra: &[String]) -> Option<Bytes> {
    if torrent.first() != Some(&b'd') {
        return None;
    }
    let mut entries: Vec<(&[u8], Vec<u8>)> = Vec::new();
    let mut announce: Option<&[u8]> = None;
    let mut tiers: Vec<Vec<&[u8]>> = Vec::new();
    let mut pos = 1;
    while *torrent.get(pos)? != b'e' {
        let key_end = skip(torrent, pos)?;
        let key = string_at(torrent, pos)?;
        let value_end = skip(torrent, key_end)?;
        let value = &torrent[key_end..value_end];
        match key {
            b"announce" => announce = string_at(value, 0),
            b"announce-list" => tiers = all_tiers(value)?,
            _ => entries.push((key, value.to_vec())),
        }
        pos = value_end;
    }
    let known = |url: &[u8]| announce == Some(url) || tiers.iter().flatten().any(|t| *t == url);
    let mut added: Vec<&[u8]> = Vec::new();
    for url in extra {
        let url = url.trim().as_bytes();
        if !url.is_empty() && !known(url) && !added.contains(&url) {
            added.push(url);
        }
    }
    if added.is_empty() {
        return Some(Bytes::copy_from_slice(&torrent[..pos + 1]));
    }
    // A torrent with no tracker of its own had one list of none: the list
    // starts with what it already named, so its own trackers come first.
    if tiers.is_empty() {
        if let Some(a) = announce {
            tiers.push(vec![a]);
        }
    }
    tiers.push(added);
    let announce = announce.unwrap_or(tiers[0][0]);
    let mut list = vec![b'l'];
    for tier in &tiers {
        list.push(b'l');
        for url in tier {
            list.extend_from_slice(format!("{}:", url.len()).as_bytes());
            list.extend_from_slice(url);
        }
        list.push(b'e');
    }
    list.push(b'e');
    let mut a = format!("{}:", announce.len()).into_bytes();
    a.extend_from_slice(announce);
    entries.push((b"announce", a));
    entries.push((b"announce-list", list));
    entries.sort_by(|x, y| x.0.cmp(y.0));
    let mut out = Vec::with_capacity(torrent.len() + 64);
    out.push(b'd');
    for (key, value) in entries {
        out.extend_from_slice(format!("{}:", key.len()).as_bytes());
        out.extend_from_slice(key);
        out.extend_from_slice(&value);
    }
    out.push(b'e');
    Some(Bytes::from(out))
}

/// Every tier of an announce-list, as it is.
fn all_tiers(value: &[u8]) -> Option<Vec<Vec<&[u8]>>> {
    if value.first() != Some(&b'l') {
        return Some(Vec::new());
    }
    let mut tiers = Vec::new();
    let mut pos = 1;
    while *value.get(pos)? != b'e' {
        let tier_end = skip(value, pos)?;
        if value[pos] == b'l' {
            let mut urls = Vec::new();
            let mut p = pos + 1;
            while *value.get(p)? != b'e' {
                let end = skip(value, p)?;
                if let Some(u) = string_at(value, p) {
                    urls.push(u);
                }
                p = end;
            }
            if !urls.is_empty() {
                tiers.push(urls);
            }
        }
        pos = tier_end;
    }
    Some(tiers)
}

/// The announce-list's tiers, keeping only proxyable trackers and non-empty tiers.
fn filtered_tiers(value: &[u8]) -> Option<Vec<Vec<&[u8]>>> {
    if value.first() != Some(&b'l') {
        return Some(Vec::new());
    }
    let mut tiers = Vec::new();
    let mut pos = 1;
    while *value.get(pos)? != b'e' {
        let tier_end = skip(value, pos)?;
        if value[pos] == b'l' {
            let mut urls = Vec::new();
            let mut p = pos + 1;
            while *value.get(p)? != b'e' {
                let end = skip(value, p)?;
                if let Some(u) = string_at(value, p) {
                    if proxyable_tracker(&String::from_utf8_lossy(u)) {
                        urls.push(u);
                    }
                }
                p = end;
            }
            if !urls.is_empty() {
                tiers.push(urls);
            }
        }
        pos = tier_end;
    }
    Some(tiers)
}

/// The byte string at `pos`, if there is one.
fn string_at(buf: &[u8], pos: usize) -> Option<&[u8]> {
    let colon = pos + buf.get(pos..)?.iter().position(|b| *b == b':')?;
    let len: usize = std::str::from_utf8(&buf[pos..colon]).ok()?.parse().ok()?;
    buf.get(colon + 1..colon + 1 + len)
}

/// Where the bencoded value starting at `pos` ends.
fn skip(buf: &[u8], pos: usize) -> Option<usize> {
    match *buf.get(pos)? {
        b'i' => Some(pos + buf.get(pos..)?.iter().position(|b| *b == b'e')? + 1),
        b'l' | b'd' => {
            let mut p = pos + 1;
            while *buf.get(p)? != b'e' {
                p = skip(buf, p)?;
            }
            Some(p + 1)
        }
        b'0'..=b'9' => {
            let colon = pos + buf.get(pos..)?.iter().position(|b| *b == b':')?;
            let len: usize = std::str::from_utf8(&buf[pos..colon]).ok()?.parse().ok()?;
            let end = colon + 1 + len;
            (end <= buf.len()).then_some(end)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(x: &str) -> String {
        format!("{}:{x}", x.len())
    }

    #[test]
    fn only_trackers_the_proxy_carries_remain_and_the_identity_is_kept() {
        let info = "d6:lengthi5e4:name1:a12:piece lengthi16384e6:pieces20:aaaaaaaaaaaaaaaaaaaae";
        let torrent = format!(
            "d{}{}{}ll{}{}{}el{}ee{}{}e",
            s("announce"),
            s("udp://tracker.example:80/announce"),
            s("announce-list"),
            s("udp://a.example:80"),
            s("https://203.0.113.7/announce"),
            s("https://b.example/announce"),
            s("udp://c.example:6969"),
            s("info"),
            info
        );
        let (out, kept) = with_proxyable_trackers(torrent.as_bytes()).unwrap();
        let text = String::from_utf8(out.to_vec()).unwrap();
        assert!(!text.contains("udp://"), "{text}");
        assert!(text.contains("https://203.0.113.7/announce"), "an address the proxy reaches unaided is kept");
        assert!(text.contains("https://b.example/announce"), "a host name goes to the proxy, by name: {text}");
        assert_eq!(kept, 2);
        assert!(!text.contains("8:announcee"), "no empty announce left behind");
        // The info dictionary is untouched, so the info hash is the same.
        assert!(text.contains(&format!("{}{}", s("info"), info)));
        assert!(text.ends_with('e'));
        // A torrent with only UDP trackers keeps no tracker at all.
        let only_udp = format!("d{}{}{}{}e", s("announce"), s("udp://x:1"), s("info"), info);
        let (out, kept) = with_proxyable_trackers(only_udp.as_bytes()).unwrap();
        assert_eq!(String::from_utf8(out.to_vec()).unwrap(), format!("d{}{}e", s("info"), info));
        assert_eq!(kept, 0);
        // Not a dictionary: not a torrent.
        assert!(with_proxyable_trackers(b"le").is_none());
        assert!(with_proxyable_trackers(b"d8:announce").is_none());
    }

    #[test]
    fn a_magnets_trackers_go_into_the_torrent_and_its_identity_is_kept() {
        let info = "d6:lengthi5e4:name1:a12:piece lengthi16384e6:pieces20:aaaaaaaaaaaaaaaaaaaae";
        // No tracker of its own: both keys are made, sorted before "info".
        let bare = format!("d{}{}{}i1e{}{}e", s("comment"), s("x"), s("creation date"), s("info"), info);
        let extra = vec!["http://t1.example/a".to_string(), " http://t2.example/a ".into(), "http://t1.example/a".into(), String::new()];
        let out = String::from_utf8(with_trackers(bare.as_bytes(), &extra).unwrap().to_vec()).unwrap();
        assert_eq!(
            out,
            format!(
                "d{}{}{}ll{}{}ee{}{}{}i1e{}{}e",
                s("announce"),
                s("http://t1.example/a"),
                s("announce-list"),
                s("http://t1.example/a"),
                s("http://t2.example/a"),
                s("comment"),
                s("x"),
                s("creation date"),
                s("info"),
                info
            )
        );

        // Its own trackers stay first; a tracker it already names is not added again.
        let own = format!("d{}{}{}{}e", s("announce"), s("udp://own:1"), s("info"), info);
        let out = String::from_utf8(with_trackers(own.as_bytes(), &["udp://own:1".into(), "http://t1.example/a".into()]).unwrap().to_vec()).unwrap();
        assert_eq!(
            out,
            format!("d{}{}{}ll{}el{}ee{}{}e", s("announce"), s("udp://own:1"), s("announce-list"), s("udp://own:1"), s("http://t1.example/a"), s("info"), info)
        );
        let tiered = format!("d{}{}{}ll{}ee{}{}e", s("announce"), s("udp://a:1"), s("announce-list"), s("udp://b:1"), s("info"), info);
        let out = String::from_utf8(with_trackers(tiered.as_bytes(), &["udp://b:1".into(), "udp://c:1".into()]).unwrap().to_vec()).unwrap();
        assert!(out.contains(&format!("{}ll{}el{}ee", s("announce-list"), s("udp://b:1"), s("udp://c:1"))), "{out}");

        // Nothing new: the bytes are the torrent's own.
        assert_eq!(with_trackers(own.as_bytes(), &["udp://own:1".into()]).unwrap(), own.as_bytes());
        assert!(with_trackers(b"le", &extra).is_none());

        // The engine reads the result, with the same identity.
        let real = crate::input::TorrentInfo::from_bytes(bare.as_bytes()).unwrap();
        let added = crate::input::TorrentInfo::from_bytes(&with_trackers(bare.as_bytes(), &extra).unwrap()).unwrap();
        assert_eq!(real.info_hash, added.info_hash);
        assert_eq!(added.trackers, vec!["http://t1.example/a".to_string(), "http://t2.example/a".into()]);
    }

    #[test]
    fn http_and_https_trackers_are_the_ones_a_proxy_carries() {
        assert!(proxyable_tracker("https://203.0.113.7/announce"));
        assert!(proxyable_tracker("HTTP://198.51.100.2:8080/a"));
        assert!(proxyable_tracker("http://[2001:db8::1]:6969/announce"));
        // By name: the proxy resolves it.
        assert!(proxyable_tracker("https://tracker.example/announce"));
        assert!(proxyable_tracker("http://localhost:6969/announce"));
        // UDP is never asked of the proxy; other schemes are not trackers it carries.
        assert!(!proxyable_tracker("udp://tracker.example:80"));
        assert!(!proxyable_tracker("wss://tracker.example"));
        assert!(!proxyable_tracker("http://"));
    }
}
