// SPDX-License-Identifier: AGPL-3.0-only
//! Hostile input, fuzzed (Torrent program S15; prep 12). A mutation fuzzer
//! without coverage guidance (no new dependency; libFuzzer's guided runs are
//! not part of this build): a seed corpus of real torrents (v1 single/multi,
//! private with trackers, v2, hybrid), magnet links and bencode, mutated by bit
//! flips, byte sets, truncation, insertion, duplication and splicing.
//!
//! Properties, for every input:
//! * nothing panics, and nothing takes long (each parse under a second);
//! * a torrent VoltGet's reader accepts is consistent (its files add up, its
//!   paths are relative and safe, its piece length sane);
//! * differential: a torrent VoltGet's reader accepts, libtorrent reads too,
//!   to the same identities, the same number of files and the same size.
//!   (VoltGet's reader may refuse more: it is the stricter one by design.)
//!
//! `VOLTGET_FUZZ_ITERS` (default 20 000 per target) and `VOLTGET_FUZZ_SECS`
//! (a time box instead) make long runs; `VOLTGET_FUZZ_SEED` replays one.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_torrent::{MagnetLink, TorrentInfo};

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: usize) -> usize {
        if n == 0 { 0 } else { (self.next() % n as u64) as usize }
    }
}

fn budget() -> (u64, Option<Duration>, u64) {
    let iters = std::env::var("VOLTGET_FUZZ_ITERS").ok().and_then(|v| v.parse().ok()).unwrap_or(20_000);
    let secs = std::env::var("VOLTGET_FUZZ_SECS").ok().and_then(|v| v.parse().ok()).map(Duration::from_secs);
    let seed = std::env::var("VOLTGET_FUZZ_SEED").ok().and_then(|v| v.parse().ok()).unwrap_or(0x5EED_1234_ABCD_0001);
    (iters, secs, seed)
}

fn mutate(rng: &mut Rng, corpus: &[Vec<u8>]) -> Vec<u8> {
    let mut v = corpus[rng.below(corpus.len())].clone();
    for _ in 0..=rng.below(4) {
        match rng.below(8) {
            0 if !v.is_empty() => {
                let i = rng.below(v.len());
                v[i] ^= 1 << rng.below(8);
            }
            1 if !v.is_empty() => {
                let i = rng.below(v.len());
                v[i] = [b'0', b'9', b'-', b':', b'e', b'i', b'l', b'd', 0, 0xff][rng.below(10)];
            }
            2 if !v.is_empty() => {
                let n = rng.below(v.len());
                v.truncate(n);
            }
            3 => {
                let i = rng.below(v.len() + 1);
                let n = 1 + rng.below(16);
                let bytes: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
                v.splice(i..i, bytes);
            }
            4 if v.len() > 2 => {
                let a = rng.below(v.len());
                let b = (a + 1 + rng.below(64)).min(v.len());
                let chunk = v[a..b].to_vec();
                let at = rng.below(v.len() + 1);
                v.splice(at..at, chunk);
            }
            5 => {
                let other = &corpus[rng.below(corpus.len())];
                if !other.is_empty() && !v.is_empty() {
                    let cut = rng.below(v.len());
                    let from = rng.below(other.len());
                    v.truncate(cut);
                    v.extend_from_slice(&other[from..]);
                }
            }
            6 if !v.is_empty() => {
                // A number grown: lengths and counts at their edges.
                let i = rng.below(v.len());
                if v[i].is_ascii_digit() {
                    let digits: Vec<u8> = (0..1 + rng.below(20)).map(|_| b'0' + rng.below(10) as u8).collect();
                    v.splice(i..=i, digits);
                }
            }
            _ => {}
        }
    }
    v
}

fn body(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(13).wrapping_add(seed)).collect()
}

async fn torrent_corpus() -> Vec<Vec<u8>> {
    use voltget_torrent::testing::{write_v1, write_v1_with};
    let a = body(70_001, 1);
    let b = body(5_000, 2);
    let mut corpus = vec![
        write_v1("one.bin", &[(vec!["one.bin".into()], &a)], true, &[]).to_vec(),
        write_v1("Pack", &[(vec!["a.bin".into()], &a), (vec!["sub".into(), "b.txt".into()], &b)], false, &["http://t.example/announce".into()]).to_vec(),
        write_v1_with("Priv", &[(vec!["p.bin".into()], &a)], false, &["https://t.example/announce/0123456789abcdef0123".into()], true).to_vec(),
    ];
    // v2 and hybrid, made by the creator (libtorrent) over real files: in a
    // folder of this call's own, since the tests that build a corpus run at
    // the same time and one rewriting the other's files mid-read fails it.
    static CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let call = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("voltget-fuzz-corpus-{}-{call}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("src").join("sub")).unwrap();
    std::fs::write(dir.join("src").join("x.bin"), &a).unwrap();
    std::fs::write(dir.join("src").join("sub").join("y.bin"), &b).unwrap();
    for format in [voltget_torrent::create::TorrentFormat::V2, voltget_torrent::create::TorrentFormat::Hybrid] {
        let made = voltget_torrent::create::create_torrent(
            voltget_torrent::create::CreateOptions { source: dir.join("src"), format, ..Default::default() },
            Arc::new(voltget_torrent::create::CreateProgress::default()),
        )
        .await
        .unwrap();
        corpus.push(made.bytes.to_vec());
    }
    let _ = std::fs::remove_dir_all(&dir);
    corpus
}

/// `VOLTGET_FUZZ_DUMP`: a folder to keep every input that raised a problem in,
/// for diagnosis (and as regression seeds).
fn dump(seed: u64, n: u64, input: &[u8]) {
    if let Ok(d) = std::env::var("VOLTGET_FUZZ_DUMP") {
        let _ = std::fs::write(std::path::Path::new(&d).join(format!("problem-{seed}-{n}.torrent")), input);
    }
}

/// What VoltGet's reader accepted must hold together.
fn consistent(info: &TorrentInfo) -> Result<(), String> {
    let sum: u64 = info.files.iter().filter(|f| !f.pad).map(|f| f.length).sum();
    if sum != info.total_bytes {
        return Err(format!("files add up to {sum}, total says {}", info.total_bytes));
    }
    // The reader's rule (S15 decision, s15/README.md): v2 (and hybrid) pieces
    // are a power of two of at least 16 KiB (BEP 52); v1 pieces any size up to
    // libtorrent's largest (~512 MiB), as it reads them (legacy torrents use 4-8 KiB pieces and
    // the odd non-power of two; VoltGet's own creator makes up to 128 MiB).
    let v2 = info.info_hash_v2.is_some() || matches!(info.info_hash, voltget_torrent::InfoHash::V2(_));
    if info.piece_length == 0 || info.piece_length > ((1 << 15) - 1) * 0x4000 || (v2 && (!info.piece_length.is_power_of_two() || info.piece_length < 16 * 1024)) {
        return Err(format!("piece length {}", info.piece_length));
    }
    for f in &info.files {
        if voltget_torrent::safety::check_relative_path(&f.path).is_err() {
            return Err(format!("an unsafe path was accepted: {:?}", f.path));
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn torrents_never_panic_stay_consistent_and_agree_with_libtorrent() {
    let corpus = torrent_corpus().await;
    // Every seed itself is read the same by both.
    for t in &corpus {
        let info = TorrentInfo::from_bytes(t).expect("a seed is a valid torrent");
        consistent(&info).unwrap();
        voltget_torrent_lt::parse_torrent(t).expect("libtorrent reads every seed");
    }
    let (iters, secs, seed) = budget();
    let mut rng = Rng(seed);
    let started = Instant::now();
    let (mut n, mut accepted, mut slowest) = (0u64, 0u64, Duration::ZERO);
    let mut problems: Vec<String> = Vec::new();
    let mut dumped = 0;
    loop {
        if secs.map_or(n >= iters, |s| started.elapsed() >= s) {
            break;
        }
        n += 1;
        let input = mutate(&mut rng, &corpus);
        let t0 = Instant::now();
        let ours = catch_unwind(AssertUnwindSafe(|| TorrentInfo::from_bytes(&input)));
        slowest = slowest.max(t0.elapsed());
        let Ok(ours) = ours else {
            problems.push(format!("panic in the reader (iteration {n}, seed {seed})"));
            dump(seed, n, &input);
            dumped = problems.len();
            continue;
        };
        let Ok(info) = ours else { continue };
        accepted += 1;
        if let Err(why) = consistent(&info) {
            problems.push(format!("iteration {n}: {why}"));
            dump(seed, n, &input);
            dumped = problems.len();
            continue;
        }
        match voltget_torrent_lt::parse_torrent(&input) {
            Err(e) => problems.push(format!("iteration {n}: VoltGet accepted what libtorrent refuses ({e})")),
            Ok(lt) => {
                let files = info.files.iter().filter(|f| !f.pad).count() as u64;
                if lt.files != files || lt.total_bytes != info.total_bytes {
                    problems.push(format!("iteration {n}: files/size differ: VoltGet {files}/{}, libtorrent {}/{}", info.total_bytes, lt.files, lt.total_bytes));
                }
                let v1 = match info.info_hash {
                    voltget_torrent::InfoHash::V1(b) => Some(b),
                    voltget_torrent::InfoHash::V2(_) => None,
                };
                if v1.is_some() && lt.identities.0 != v1 {
                    problems.push(format!("iteration {n}: v1 identity differs"));
                }
                if info.info_hash_v2.is_some() && lt.identities.1 != info.info_hash_v2 {
                    problems.push(format!("iteration {n}: v2 identity differs"));
                }
            }
        }
        if problems.len() > dumped {
            dumped = problems.len();
            dump(seed, n, &input);
        }
        if problems.len() > 20 {
            break;
        }
    }
    println!("FUZZ torrents: {n} inputs, {accepted} accepted, slowest parse {slowest:?}, seed {seed}");
    assert!(slowest < Duration::from_secs(1), "a parse took {slowest:?}");
    assert!(problems.is_empty(), "{} problems:\n{}", problems.len(), problems.join("\n"));
}

#[test]
fn magnet_links_never_panic_and_stay_bounded() {
    let corpus: Vec<Vec<u8>> = [
        "magnet:?xt=urn:btih:4d479660992273955aa9d4dd047eb04f80164d9a&dn=Season%201&tr=udp%3A%2F%2Ft.example%3A80",
        "magnet:?xt=urn:btih:JVDZMYEZEJZZKWVE3VG4OXVAJ6ACWZU2&xt=urn:btmh:1220d8dd32ac93357c368556af3ac1d95c9d76bd0dff6fa9833ecdac3d53134efabb",
        "magnet:?xt=urn:btmh:1220d8dd32ac93357c368556af3ac1d95c9d76bd0dff6fa9833ecdac3d53134efabb&ws=https%3A%2F%2Fw.example%2Ff&x.pe=127.0.0.1%3A6881",
    ]
    .iter()
    .map(|s| s.as_bytes().to_vec())
    .collect();
    let (iters, secs, seed) = budget();
    let mut rng = Rng(seed ^ 0xA5A5);
    let started = Instant::now();
    let (mut n, mut slowest) = (0u64, Duration::ZERO);
    loop {
        if secs.map_or(n >= iters, |s| started.elapsed() >= s) {
            break;
        }
        n += 1;
        let input = String::from_utf8_lossy(&mutate(&mut rng, &corpus)).into_owned();
        let t0 = Instant::now();
        let r = catch_unwind(|| MagnetLink::parse(&input).map(|m| (m.trackers.len(), m.web_seeds.len())));
        slowest = slowest.max(t0.elapsed());
        assert!(r.is_ok(), "panic parsing a magnet link (iteration {n}, seed {seed}): {input:?}");
        if let Ok(Ok((trackers, seeds))) = r {
            assert!(trackers <= 10_000 && seeds <= 10_000, "unbounded lists from {input:?}");
        }
    }
    println!("FUZZ magnets: {n} inputs, slowest {slowest:?}");
    assert!(slowest < Duration::from_secs(1));
}

/// prep/12 fuzz targets 1 and 6: the bencode reader never panics on anything,
/// and the byte surgery done on untrusted torrents (keeping only trackers a
/// proxy can carry; adding the user's trackers) never changes the torrent's
/// identity: the info dictionary's bytes stay exactly as they were.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bencode_never_panics_and_tracker_surgery_keeps_the_identity() {
    use voltget_torrent::bencode::{decode, Limits};
    use voltget_torrent::strict::{proxyable_tracker, with_proxyable_trackers, with_trackers};
    let corpus = torrent_corpus().await;
    let (iters, secs, seed) = budget();
    let mut rng = Rng(seed ^ 0x5A5A);
    let started = Instant::now();
    let (mut n, mut surgeries) = (0u64, 0u64);
    let mut problems: Vec<String> = Vec::new();
    let extra = vec!["http://user.example/announce".to_string()];
    loop {
        if secs.map_or(n >= iters, |s| started.elapsed() >= s) {
            break;
        }
        n += 1;
        let input = mutate(&mut rng, &corpus);
        if catch_unwind(AssertUnwindSafe(|| decode(&input, Limits::default()).is_ok())).is_err() {
            problems.push(format!("panic in bencode::decode (iteration {n}, seed {seed})"));
            continue;
        }
        let Ok(Ok(info)) = catch_unwind(AssertUnwindSafe(|| TorrentInfo::from_bytes(&input))) else { continue };
        let same = |out: &[u8], what: &str, problems: &mut Vec<String>| match TorrentInfo::from_bytes(out) {
            Ok(o) if o.info_hash == info.info_hash && o.info_hash_v2 == info.info_hash_v2 => Some(o),
            Ok(_) => {
                problems.push(format!("iteration {n}: {what} changed the identity"));
                None
            }
            Err(e) => {
                problems.push(format!("iteration {n}: {what} made an unreadable torrent ({e})"));
                None
            }
        };
        match catch_unwind(AssertUnwindSafe(|| with_proxyable_trackers(&input))) {
            Err(_) => problems.push(format!("iteration {n}: panic in with_proxyable_trackers")),
            Ok(None) => {}
            Ok(Some((out, _))) => {
                surgeries += 1;
                if let Some(o) = same(&out, "keeping proxyable trackers", &mut problems) {
                    if let Some(t) = o.trackers.iter().find(|t| !proxyable_tracker(t)) {
                        problems.push(format!("iteration {n}: a tracker the proxy cannot carry was kept: {t:?}"));
                    }
                }
            }
        }
        match catch_unwind(AssertUnwindSafe(|| with_trackers(&input, &extra))) {
            Err(_) => problems.push(format!("iteration {n}: panic in with_trackers")),
            Ok(None) => {}
            Ok(Some(out)) => {
                surgeries += 1;
                let _ = same(&out, "adding trackers", &mut problems);
            }
        }
        if problems.len() > 20 {
            break;
        }
    }
    println!("FUZZ surgery: {n} inputs, {surgeries} surgeries, seed {seed}");
    assert!(surgeries > 0, "no input reached the surgery: the corpus or mutator is wrong");
    assert!(problems.is_empty(), "{} problems:\n{}", problems.len(), problems.join("\n"));
}
