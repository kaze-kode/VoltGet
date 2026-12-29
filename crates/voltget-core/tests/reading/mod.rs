// SPDX-License-Identifier: AGPL-3.0-only
//! The time a timed test does not judge: reading the finished file again
//! before it takes its name.
//!
//! Where other programs cannot be shut out of a file while it downloads
//! (Linux), every block is read once more before publishing (ENG-062). That
//! costs what reading and hashing the file costs on the machine: nothing to
//! notice on a processor with SHA instructions, seconds on an emulated one.
//! The limits of the timed tests are about the transfer, so they are held to
//! the time without it. What is taken off is never more than this machine
//! needs to read and hash the same bytes itself: anything slower than that
//! in finishing still counts against the limit.

use std::io::Read;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use voltget_core::session::DownloadSummary;

/// What the second reading of this download's file may be excused, 0 where
/// it was not read again.
pub fn at_publish(s: &DownloadSummary) -> Duration {
    let bytes = s.integrity.read_at_publish;
    if bytes == 0 {
        return Duration::ZERO;
    }
    let started = Instant::now();
    let mut file = std::fs::File::open(&s.destination).expect("the finished file").take(bytes);
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf).expect("the finished file reads");
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    std::hint::black_box(hash.finalize());
    started.elapsed().min(Duration::from_millis(s.finishing_ms))
}
