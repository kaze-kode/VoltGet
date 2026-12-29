// SPDX-License-Identifier: AGPL-3.0-only
//! What leaves VoltGet about a torrent: a magnet link to copy, a `.torrent`
//! to export, the metadata kept on disk for a magnet.
//!
//! The rule is that no address carrying a secret is copied out by default or
//! written to disk by these: a private tracker's passkey sits in its announce
//! address, a web seed may be a signed or tokenised URL, either may carry a
//! login. Such addresses are left out — only how many is ever reported, never
//! which or what. A private torrent's trackers (BEP 27) are its members' own,
//! so every one of them counts as carrying a secret.
//!
//! The info dictionary is never touched: it is copied byte for byte, so the
//! torrent's identity cannot change. Only the top-level address lists
//! (`announce`, `announce-list`, `url-list`, `httpseeds`) are written again;
//! everything else at the top level (piece layers, comment, dates) is copied
//! as it was.

use std::collections::BTreeMap;

use crate::bencode::{decode, write, Limits, Value};
use crate::input::{InfoHashes, TorrentInfo};
use crate::{TorrentError, TorrentResult};

/// Whether an address may carry a secret: a login, a query or fragment
/// (passkeys, signatures and tokens travel there), or a path segment that
/// looks like a key rather than a name. An address that cannot be read
/// counts as carrying one.
pub fn carries_secret(addr: &str) -> bool {
    let Ok(u) = url::Url::parse(addr.trim()) else { return true };
    if !u.username().is_empty() || u.password().is_some() || u.query().is_some() || u.fragment().is_some() {
        return true;
    }
    u.path_segments().into_iter().flatten().any(token_like)
}

/// An address as it may be shown: its scheme, host, port and the parts of
/// its path that are names, with every part that may carry a secret (a
/// login, a query, a fragment, a key-like path segment) shown as `•••`. An
/// address that cannot be read is not shown at all.
pub fn masked(addr: &str) -> String {
    const HIDDEN: &str = "\u{2022}\u{2022}\u{2022}";
    let Ok(u) = url::Url::parse(addr.trim()) else { return format!("({HIDDEN})") };
    let mut out = format!("{}://", u.scheme());
    if !u.username().is_empty() || u.password().is_some() {
        out.push_str(HIDDEN);
        out.push('@');
    }
    out.push_str(u.host_str().unwrap_or_default());
    if let Some(p) = u.port() {
        out.push_str(&format!(":{p}"));
    }
    for seg in u.path_segments().into_iter().flatten() {
        out.push('/');
        out.push_str(if token_like(seg) { HIDDEN } else { seg });
    }
    if u.query().is_some() {
        out.push('?');
        out.push_str(HIDDEN);
    }
    out
}

/// A path segment that looks like a key: long and made of key characters
/// only (no dots, dashes or spaces, which names have), with digits among the
/// letters; or very long whatever it is made of.
fn token_like(seg: &str) -> bool {
    let seg = percent_decoded(seg);
    let keyish = seg.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    let digits = seg.chars().any(|c| c.is_ascii_digit());
    let letters = seg.chars().any(|c| c.is_ascii_alphabetic());
    (seg.len() >= 16 && keyish && digits && letters) || (seg.len() >= 12 && keyish && digits && letters && seg.chars().filter(char::is_ascii_digit).count() >= 4) || seg.len() >= 64
}

fn percent_decoded(s: &str) -> String {
    url::form_urlencoded::parse(format!("x={s}").as_bytes()).next().map(|(_, v)| v.into_owned()).unwrap_or_else(|| s.to_string())
}

/// The addresses that may leave, and how many were held back.
pub fn without_secrets(addrs: &[String], private: bool) -> (Vec<String>, usize) {
    let mut kept = Vec::new();
    let mut omitted = 0;
    for a in addrs {
        let a = a.trim();
        if a.is_empty() {
            continue;
        }
        if private || carries_secret(a) {
            omitted += 1;
        } else if !kept.iter().any(|k: &String| k == a) {
            kept.push(a.to_string());
        }
    }
    (kept, omitted)
}

/// A `.torrent` cleaned for writing out.
#[derive(Debug, Clone)]
pub struct Cleaned {
    pub bytes: Vec<u8>,
    /// Addresses left out because they may carry a secret.
    pub omitted: usize,
}

/// The torrent's own addresses: tracker tiers (`announce-list`, else
/// `announce`) and web seeds (`url-list`, `httpseeds`).
pub fn addresses(torrent: &[u8]) -> TorrentResult<(Vec<Vec<String>>, Vec<String>)> {
    let top = decode(torrent, Limits::default()).map_err(|e| TorrentError::InvalidTorrentFile(e.to_string()))?;
    let strs = |v: &Value<'_>| -> Vec<String> {
        match v.list() {
            Some(l) => l.iter().filter_map(|x| x.str().map(str::to_string)).collect(),
            None => v.str().map(|s| vec![s.to_string()]).unwrap_or_default(),
        }
    };
    let mut tiers: Vec<Vec<String>> = top.get("announce-list").and_then(|l| l.list()).map(|l| l.iter().map(strs).filter(|t| !t.is_empty()).collect()).unwrap_or_default();
    if tiers.is_empty() {
        if let Some(a) = top.get("announce").and_then(|a| a.str()) {
            tiers.push(vec![a.to_string()]);
        }
    }
    let mut seeds = top.get("url-list").map(strs).unwrap_or_default();
    seeds.extend(top.get("httpseeds").map(strs).unwrap_or_default());
    Ok((tiers, seeds))
}

/// `torrent` with its top-level address lists replaced by `trackers` and
/// `web_seeds` (each without any address that may carry a secret), and
/// every other key — the info dictionary first of all — exactly as it was.
/// The result is read back and must have the same identities.
pub fn clean_torrent(torrent: &[u8], trackers: &[Vec<String>], web_seeds: &[String]) -> TorrentResult<Cleaned> {
    rebuild(torrent, trackers, web_seeds, true)
}

/// `torrent` with `web_seeds` added to its own, in memory, for the engine:
/// the copy kept on disk holds no address that may carry a secret, and the
/// web seeds of the link the user gave (kept with the job) go back in here.
/// Nothing is left out.
pub fn with_web_seeds(torrent: &[u8], web_seeds: &[String]) -> TorrentResult<Vec<u8>> {
    let (tiers, mut seeds) = addresses(torrent)?;
    for w in web_seeds {
        if !seeds.contains(w) {
            seeds.push(w.clone());
        }
    }
    rebuild(torrent, &tiers, &seeds, false).map(|c| c.bytes)
}

fn rebuild(torrent: &[u8], trackers: &[Vec<String>], web_seeds: &[String], clean: bool) -> TorrentResult<Cleaned> {
    let info = TorrentInfo::from_bytes(torrent)?;
    let top = decode(torrent, Limits::default()).map_err(|e| TorrentError::InvalidTorrentFile(e.to_string()))?;
    let entries = top.dict().ok_or_else(|| TorrentError::InvalidTorrentFile("not a dictionary".into()))?;
    let keep_all = |addrs: &[String]| -> (Vec<String>, usize) {
        let mut kept: Vec<String> = Vec::new();
        for a in addrs.iter().map(|a| a.trim()).filter(|a| !a.is_empty()) {
            if !kept.iter().any(|k| k == a) {
                kept.push(a.to_string());
            }
        }
        (kept, 0)
    };
    let mut omitted = 0;
    let mut tiers: Vec<Vec<String>> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for tier in trackers {
        let (kept, out) = if clean { without_secrets(tier, info.private) } else { keep_all(tier) };
        omitted += out;
        let kept: Vec<String> = kept.into_iter().filter(|t| !seen.contains(t)).collect();
        seen.extend(kept.iter().cloned());
        if !kept.is_empty() {
            tiers.push(kept);
        }
    }
    let (seeds, out) = if clean { without_secrets(web_seeds, false) } else { keep_all(web_seeds) };
    omitted += out;

    let mut out_map: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    for (k, v) in entries {
        if matches!(*k, b"announce" | b"announce-list" | b"url-list" | b"httpseeds") {
            continue;
        }
        out_map.insert(k.to_vec(), torrent[v.span.clone()].to_vec());
    }
    if let Some(first) = tiers.first().and_then(|t| t.first()) {
        let mut v = Vec::new();
        write::bytes(&mut v, first.as_bytes());
        out_map.insert(b"announce".to_vec(), v);
        let mut v = vec![b'l'];
        for tier in &tiers {
            v.push(b'l');
            for t in tier {
                write::bytes(&mut v, t.as_bytes());
            }
            v.push(b'e');
        }
        v.push(b'e');
        out_map.insert(b"announce-list".to_vec(), v);
    }
    if !seeds.is_empty() {
        let mut v = vec![b'l'];
        for s in &seeds {
            write::bytes(&mut v, s.as_bytes());
        }
        v.push(b'e');
        out_map.insert(b"url-list".to_vec(), v);
    }
    let mut bytes = vec![b'd'];
    for (k, v) in &out_map {
        write::bytes(&mut bytes, k);
        bytes.extend_from_slice(v);
    }
    bytes.push(b'e');
    let again = TorrentInfo::from_bytes(&bytes)?;
    if again.hashes() != info.hashes() {
        return Err(TorrentError::Engine("cleaning the torrent changed its identity".into()));
    }
    Ok(Cleaned { bytes, omitted })
}

/// A bencoded dictionary (libtorrent's resume data) without its top-level
/// address lists (`trackers`, `url-list`, `httpseeds`), every other key as it
/// was. The engine is given the addresses again on every add, so nothing is
/// lost; on disk none of them is ever written, secret or not. `None` when it
/// cannot be read: then nothing may be written.
pub fn without_addresses(dict: &[u8]) -> Option<Vec<u8>> {
    let top = decode(dict, Limits::default()).ok()?;
    let entries = top.dict()?;
    let mut out = vec![b'd'];
    for (k, v) in entries {
        if matches!(*k, b"trackers" | b"url-list" | b"httpseeds" | b"announce" | b"announce-list") {
            continue;
        }
        write::bytes(&mut out, k);
        out.extend_from_slice(&dict[v.span.clone()]);
    }
    out.push(b'e');
    Some(out)
}

/// A magnet link for a torrent: every identity it has, its name, and the
/// addresses given — those that may carry a secret only when `with_secrets`.
pub fn magnet_link(hashes: &InfoHashes, name: &str, trackers: &[String], web_seeds: &[String], private: bool, with_secrets: bool) -> (String, usize) {
    let mut q = url::form_urlencoded::Serializer::new(String::new());
    if let Some(v1) = hashes.v1 {
        q.append_pair("xt", &format!("urn:btih:{}", hex::encode(v1)));
    }
    if let Some(v2) = hashes.v2 {
        q.append_pair("xt", &format!("urn:btmh:1220{}", hex::encode(v2)));
    }
    if !name.is_empty() {
        q.append_pair("dn", name);
    }
    let (tr, ws, omitted) = if with_secrets {
        (trackers.to_vec(), web_seeds.to_vec(), 0)
    } else {
        let (tr, a) = without_secrets(trackers, private);
        let (ws, b) = without_secrets(web_seeds, false);
        (tr, ws, a + b)
    };
    for t in &tr {
        q.append_pair("tr", t);
    }
    for w in &ws {
        q.append_pair("ws", w);
    }
    // The serializer writes `urn:btih:` with its colons escaped; clients read
    // either, but the plain form is what every other client writes.
    (format!("magnet:?{}", q.finish().replace("%3A", ":")), omitted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_that_may_carry_a_secret_are_told_apart() {
        for secret in [
            "https://tracker.example/a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6/announce",
            "https://tracker.example/announce.php?passkey=abc",
            "udp://user:pw@tracker.example:6969/announce",
            "http://tracker.example/PASSKEY1234567890/announce",
            "http://t.example/a/K9x2Lm4Q7r8T/announce",
            "https://cdn.example/file.iso?Signature=abc&Expires=1",
            "https://cdn.example/file.iso#token",
            "not a url",
        ] {
            assert!(carries_secret(secret), "{secret}");
        }
        for clean in [
            "udp://tracker.opentrackr.example:1337/announce",
            "http://tracker.example/announce.php",
            "https://mirror.example/pub/ubuntu-24.04.1-desktop-amd64.iso",
            "https://mirror.example/files/",
            "http://bt2.example:80/announce",
        ] {
            assert!(!carries_secret(clean), "{clean}");
        }
    }

    /// A small v1 torrent with the given top-level addresses.
    fn torrent(announce: &[&str], seeds: &[&str]) -> Vec<u8> {
        let mut t = vec![b'd'];
        if let Some(first) = announce.first() {
            write::bytes(&mut t, b"announce");
            write::bytes(&mut t, first.as_bytes());
            write::bytes(&mut t, b"announce-list");
            t.push(b'l');
            for a in announce {
                t.push(b'l');
                write::bytes(&mut t, a.as_bytes());
                t.push(b'e');
            }
            t.push(b'e');
        }
        write::bytes(&mut t, b"comment");
        write::bytes(&mut t, b"kept as it was");
        write::bytes(&mut t, b"info");
        t.extend_from_slice(b"d6:lengthi5e4:name1:x12:piece lengthi16384e6:pieces20:aaaaaaaaaaaaaaaaaaaae");
        if !seeds.is_empty() {
            write::bytes(&mut t, b"url-list");
            t.push(b'l');
            for s in seeds {
                write::bytes(&mut t, s.as_bytes());
            }
            t.push(b'e');
        }
        t.push(b'e');
        t
    }

    fn holds(b: &[u8], s: &str) -> bool {
        b.windows(s.len()).any(|w| w == s.as_bytes())
    }

    #[test]
    fn a_cleaned_torrent_keeps_its_identity_and_loses_only_its_secrets() {
        let t = torrent(&["udp://open.example:1/announce", "https://p.example/a1b2c3d4e5f6a7b8c9d0/announce"], &["https://m.example/x/", "https://c.example/x?sig=Q"]);
        let (tiers, seeds) = addresses(&t).unwrap();
        let c = clean_torrent(&t, &tiers, &seeds).unwrap();
        assert_eq!(c.omitted, 2);
        assert!(!holds(&c.bytes, "a1b2c3d4") && !holds(&c.bytes, "sig=Q"));
        assert!(holds(&c.bytes, "open.example") && holds(&c.bytes, "m.example") && holds(&c.bytes, "kept as it was"));
        assert_eq!(TorrentInfo::from_bytes(&c.bytes).unwrap().hashes(), TorrentInfo::from_bytes(&t).unwrap().hashes());
        // Nothing left: no address keys at all.
        let none = clean_torrent(&torrent(&["https://p.example/x?passkey=1"], &[]), &[vec!["https://p.example/x?passkey=1".into()]], &[]).unwrap();
        assert!(!holds(&none.bytes, "announce") && none.omitted == 1);
    }

    #[test]
    fn an_address_is_shown_with_every_secret_part_hidden() {
        let h = "\u{2022}\u{2022}\u{2022}";
        assert_eq!(masked("http://tracker.example:6969/announce"), "http://tracker.example:6969/announce", "nothing to hide");
        assert_eq!(masked("https://t.example/a1b2c3d4e5f6a7b8c9d0/announce"), format!("https://t.example/{h}/announce"));
        assert_eq!(masked("http://user:pa55@seed.example/pub/f.bin"), format!("http://{h}@seed.example/pub/f.bin"));
        assert_eq!(masked("https://cdn.example/f.bin?Signature=abc&Expires=1"), format!("https://cdn.example/f.bin?{h}"));
        assert_eq!(masked("udp://tracker.example:80/announce?passkey=x"), format!("udp://tracker.example:80/announce?{h}"));
        for secret in ["a1b2c3d4e5f6a7b8c9d0", "pa55", "Signature", "abc", "passkey"] {
            for a in ["https://t.example/a1b2c3d4e5f6a7b8c9d0/announce", "http://user:pa55@seed.example/pub/f.bin", "https://cdn.example/f.bin?Signature=abc&Expires=1", "udp://tracker.example:80/announce?passkey=x"] {
                assert!(!masked(a).contains(secret), "{a} shows {secret}");
            }
        }
        assert_eq!(masked("not a url"), format!("({h})"));
    }

    #[test]
    fn web_seeds_go_back_in_memory_untouched() {
        let t = torrent(&[], &["https://m.example/x/"]);
        let with = with_web_seeds(&t, &["https://c.example/x?sig=Q".to_string()]).unwrap();
        assert!(holds(&with, "sig=Q") && holds(&with, "m.example"));
        assert_eq!(TorrentInfo::from_bytes(&with).unwrap().web_seeds.len(), 2);
        assert_eq!(TorrentInfo::from_bytes(&with).unwrap().hashes(), TorrentInfo::from_bytes(&t).unwrap().hashes());
    }

    #[test]
    fn a_private_torrents_trackers_are_all_left_out() {
        let (kept, out) = without_secrets(&["udp://open.example:1/announce".to_string(), "".to_string()], true);
        assert!(kept.is_empty());
        assert_eq!(out, 1);
    }
}
