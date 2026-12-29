// SPDX-License-Identifier: AGPL-3.0-only
//! Process counters for the soak, scale, endurance and benchmark tests on
//! Linux, read from `/proc/self`: what `GetProcessMemoryInfo`,
//! `GetProcessIoCounters`, `GetProcessHandleCount`, `GetProcessTimes` and the
//! thread count give the same tests on Windows.
//!
//! These are the nearest Linux counterparts, not the same quantities:
//! * private bytes are resident anonymous memory (`RssAnon`);
//! * handles are open file descriptors;
//! * bytes read and written are `rchar`/`wchar` (bytes passed to read and
//!   write calls, as the Windows transfer counts are bytes passed to I/O
//!   calls);
//! * CPU time is `utime + stime` at the usual 100 ticks a second.
//!
//! A test's thresholds were tuned on Windows and are UNVERIFIED on Linux.
#![cfg(target_os = "linux")]

fn status_field(name: &str) -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    status.lines().find_map(|l| l.strip_prefix(name)?.split_whitespace().next()?.parse().ok())
}

fn io_field(name: &str) -> u64 {
    std::fs::read_to_string("/proc/self/io")
        .ok()
        .and_then(|io| io.lines().find_map(|l| l.strip_prefix(name)?.trim().parse().ok()))
        .unwrap_or(0)
}

/// Resident anonymous memory, in bytes (`RssAnon`, else `VmRSS`).
pub fn private_bytes() -> u64 {
    status_field("RssAnon:").or_else(|| status_field("VmRSS:")).unwrap_or(0) * 1024
}

/// Bytes this process has passed to read and to write calls.
pub fn io_bytes() -> (u64, u64) {
    (io_field("rchar:"), io_field("wchar:"))
}

/// Open file descriptors, less the one this count itself holds.
pub fn handles() -> u32 {
    std::fs::read_dir("/proc/self/fd").map(|d| d.count().saturating_sub(1) as u32).unwrap_or(0)
}

/// Threads of this process.
pub fn threads() -> usize {
    status_field("Threads:").unwrap_or(0) as usize
}

/// User + kernel CPU time of the whole process, in seconds (`NaN` if unread).
pub fn cpu_seconds() -> f64 {
    const TICKS_PER_SECOND: f64 = 100.0;
    let Ok(stat) = std::fs::read_to_string("/proc/self/stat") else { return f64::NAN };
    // The command name may hold spaces; the fields after it are plain.
    let Some(rest) = stat.rsplit_once(')').map(|(_, r)| r) else { return f64::NAN };
    let f: Vec<&str> = rest.split_whitespace().collect();
    // After ")": state is field 3, so utime (14) and stime (15) are at 11 and 12.
    match (f.get(11).and_then(|v| v.parse::<u64>().ok()), f.get(12).and_then(|v| v.parse::<u64>().ok())) {
        (Some(u), Some(s)) => (u + s) as f64 / TICKS_PER_SECOND,
        _ => f64::NAN,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_counters_read_this_process() {
        assert!(super::private_bytes() > 0);
        assert!(super::handles() >= 3, "stdin, stdout and stderr at least");
        assert!(super::threads() >= 1);
        assert!(super::cpu_seconds() >= 0.0);
        let before = super::io_bytes().1;
        std::fs::write(std::env::temp_dir().join(format!("vg-proc-{}", std::process::id())), [0u8; 4096]).unwrap();
        assert!(super::io_bytes().1 >= before + 4096);
    }
}
