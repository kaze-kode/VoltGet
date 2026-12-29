// SPDX-License-Identifier: AGPL-3.0-only
//! A small seeded mutation fuzzer for the Final Proof Pack (phase C), shared by
//! each crate's `tests/proof_fuzz.rs` through `#[path]`, with no dependency.
//!
//! Why not cargo-fuzz: libFuzzer needs a nightly toolchain and sanitizer
//! support this Windows/MSVC build does not have. This is the documented
//! fallback the proof pack allows: generated input from real seeds, many
//! mutations, every case reproducible from `FUZZ_SEED` and its iteration.
//!
//! Each case runs on one worker thread under a watchdog:
//! * a panic is a failure (the input is saved and printed);
//! * a case that takes longer than `FUZZ_CASE_SECS` (default 5) is a hang;
//! * the target's own assertions are failures like any panic.
//!
//! `FUZZ_ITERS` sets the cases per target (default 3000).

#![allow(dead_code)]

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Deterministic xorshift64*.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

const INTERESTING: &[u8] = &[0, 1, 0x7f, 0x80, 0xff, b'\n', b'\r', b'"', b'\'', b'<', b'>', b'/', b'\\', b':', b'%', b'-', b'0', b'9', b'.', b' ', b'=', b'&', b'#', b'?', b'e', b'i', b'l', b'd'];
const NUMBERS: &[&[u8]] = &[
    b"0",
    b"-1",
    b"4294967295",
    b"4294967296",
    b"9223372036854775807",
    b"18446744073709551615",
    b"18446744073709551616",
    b"99999999999999999999999",
    b"1e309",
    b"NaN",
];

fn mutate(rng: &mut Rng, input: &mut Vec<u8>, corpus: &[Vec<u8>], dict: &[&[u8]], max_len: usize) {
    let rounds = 1 + rng.below(8);
    for _ in 0..rounds {
        let len = input.len();
        match rng.below(11) {
            0 if len > 0 => {
                let i = rng.below(len);
                input[i] ^= 1 << rng.below(8);
            }
            1 if len > 0 => {
                let i = rng.below(len);
                input[i] = INTERESTING[rng.below(INTERESTING.len())];
            }
            2 if !dict.is_empty() => {
                let t = dict[rng.below(dict.len())];
                let at = rng.below(len + 1);
                input.splice(at..at, t.iter().copied());
            }
            3 if len > 1 => {
                let a = rng.below(len);
                let b = (a + 1 + rng.below(64)).min(len);
                input.drain(a..b);
            }
            4 if len > 0 => {
                let a = rng.below(len);
                let b = (a + 1 + rng.below(256)).min(len);
                let span = input[a..b].to_vec();
                let at = rng.below(input.len() + 1);
                input.splice(at..at, span);
            }
            5 if !corpus.is_empty() => {
                let other = &corpus[rng.below(corpus.len())];
                if !other.is_empty() {
                    let a = rng.below(other.len());
                    let b = (a + 1 + rng.below(512)).min(other.len());
                    let at = rng.below(len + 1);
                    input.splice(at..at, other[a..b].iter().copied());
                }
            }
            6 if len > 0 => input.truncate(rng.below(len)),
            7 => {
                let at = rng.below(len + 1);
                let n = 1 + rng.below(16);
                let bytes: Vec<u8> = (0..n).map(|_| rng.next() as u8).collect();
                input.splice(at..at, bytes);
            }
            8 => {
                // A number where a number was, or anywhere.
                let at = (0..len).find(|&i| input[i].is_ascii_digit() && rng.below(4) == 0).unwrap_or_else(|| rng.below(len + 1));
                let end = (at..len).find(|&i| !input[i].is_ascii_digit()).unwrap_or(len).max(at);
                input.splice(at..end, NUMBERS[rng.below(NUMBERS.len())].iter().copied());
            }
            9 if len > 0 => {
                // Nesting and repetition bombs: one short span many times.
                let a = rng.below(len);
                let b = (a + 1 + rng.below(8)).min(len);
                let span = input[a..b].to_vec();
                let times = 1 + rng.below(4000);
                let at = rng.below(input.len() + 1);
                let rep: Vec<u8> = span.iter().copied().cycle().take(span.len() * times).collect();
                input.splice(at..at, rep);
            }
            _ => {
                if len > 0 {
                    let i = rng.below(len);
                    input[i] = rng.next() as u8;
                }
            }
        }
        if input.len() > max_len {
            input.truncate(max_len);
        }
    }
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| (h ^ b as u64).wrapping_mul(0x100_0000_01b3))
}

fn show(input: &[u8]) -> String {
    let shown: String = String::from_utf8_lossy(&input[..input.len().min(400)]).chars().map(|c| if c.is_control() { '·' } else { c }).collect();
    format!("{} bytes: {shown}", input.len())
}

/// What a campaign did, for the report.
#[derive(Debug, Clone, Copy)]
pub struct Stats {
    pub cases: u64,
    pub accepted: u64,
    pub corpus: usize,
    pub slowest_ms: u128,
    pub secs: f64,
}

/// Run `target` on mutations of `seeds`. The target returns whether it
/// accepted the input (accepted inputs join the corpus, a cheap stand-in for
/// coverage feedback) and asserts its own invariants.
pub fn fuzz<F>(name: &str, seeds: &[&[u8]], dict: &[&[u8]], max_len: usize, target: F) -> Stats
where
    F: Fn(&[u8]) -> bool + Send + 'static,
{
    let iters = env_u64("FUZZ_ITERS", 3000);
    let base = env_u64("FUZZ_SEED", fnv(name));
    let limit = Duration::from_secs(env_u64("FUZZ_CASE_SECS", 5));
    let (to_worker, cases) = mpsc::channel::<(u64, Vec<u8>)>();
    let (to_main, results) = mpsc::channel::<(u64, Result<bool, String>, u128)>();
    let worker = std::thread::Builder::new()
        .name(format!("fuzz-{name}"))
        .stack_size(64 << 20)
        .spawn(move || {
            for (i, input) in cases {
                let t = Instant::now();
                let r = catch_unwind(AssertUnwindSafe(|| target(&input))).map_err(|e| {
                    e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| s.to_string())).unwrap_or_else(|| "panic".into())
                });
                if to_main.send((i, r, t.elapsed().as_millis())).is_err() {
                    break;
                }
            }
        })
        .unwrap();
    let mut corpus: Vec<Vec<u8>> = seeds.iter().map(|s| s.to_vec()).collect();
    let started = Instant::now();
    let mut stats = Stats { cases: 0, accepted: 0, corpus: corpus.len(), slowest_ms: 0, secs: 0.0 };
    // Every seed as it is first, then mutations.
    let total = corpus.len() as u64 + iters;
    for i in 0..total {
        let input = if (i as usize) < seeds.len() {
            corpus[i as usize].clone()
        } else {
            let mut rng = Rng::new(base ^ i.wrapping_mul(0xA24B_AED4_963E_E407));
            let mut input = corpus[rng.below(corpus.len())].clone();
            mutate(&mut rng, &mut input, &corpus, dict, max_len);
            input
        };
        to_worker.send((i, input.clone())).unwrap();
        let fail = |why: String| -> ! {
            let path = std::env::temp_dir().join(format!("voltget-fuzz-{name}-{base}-{i}.bin"));
            let _ = std::fs::write(&path, &input);
            panic!("FUZZ {name} case {i} (FUZZ_SEED={base}): {why}\n  saved: {}\n  input {}", path.display(), show(&input));
        };
        match results.recv_timeout(limit) {
            Ok((_, Ok(accepted), ms)) => {
                stats.cases += 1;
                stats.slowest_ms = stats.slowest_ms.max(ms);
                if accepted {
                    stats.accepted += 1;
                    if corpus.len() < 256 && (i as usize) >= seeds.len() {
                        corpus.push(input);
                    }
                }
            }
            Ok((_, Err(msg), _)) => fail(format!("panicked: {msg}")),
            Err(_) => fail(format!("no answer within {limit:?}: a hang or a super-linear case")),
        }
    }
    drop(to_worker);
    let _ = worker.join();
    stats.corpus = corpus.len();
    stats.secs = started.elapsed().as_secs_f64();
    println!("FUZZ {name}: {} cases ({} seeds), {} accepted, corpus {}, slowest {} ms, {:.1} s, FUZZ_SEED={base}", stats.cases, seeds.len(), stats.accepted, stats.corpus, stats.slowest_ms, stats.secs);
    stats
}
