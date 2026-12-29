// SPDX-License-Identifier: AGPL-3.0-only
//! RC2 issue 11 review: what the durable checkpoint's cadence costs a Pause,
//! a cancel and the Core's shutdown. Each ends with a final sync of whatever
//! Windows has not yet written back (`Session::run`: the checkpoint in
//! flight, then the final one), and with a checkpoint by time only (10 s)
//! that can be up to an interval of transfer, where 2 s or 64 MiB left
//! little. The app's shutdown waits 10 s for its downloads before it aborts
//! them (`VoltGetCore::shutdown`).
//!
//! One download from a loopback origin, unthrottled unless asked, of a
//! virtual file (`Behaviour::virtual_len`, nothing held in memory) to
//! `STOP_DIR`, is stopped `STOP_AFTER_S` seconds after it was created (just
//! before a 10 s checkpoint is due), or once `STOP_MAX_FRAC` of it is
//! committed if that comes first. The stop is a Pause, a cancel or the
//! Core's shutdown, and what is recorded is: how long the call took; when
//! the state became Paused or Cancelled; when the last manifest written
//! after the call was seen on disk (polled every 10 ms); for a shutdown,
//! how long it took and whether it reached its 10 s deadline; what the
//! manifest alone and the manifest with the written journal hold once it is
//! over. A paused or shut-down download is then resumed (after a shutdown,
//! by a new Core on the same data folder) and finished, and the file is
//! checked by SHA-256 against the origin's bytes.
//!
//! Ignored: a measurement, not a gate. One JSON line per trial to
//! `$STOP_OUT` (appended) and stdout. Knobs, all optional:
//! - `STOP_DIR`: where each trial makes (and at its end removes) its own
//!   folder; default the temp folder. `STOP_DISK`: a label for it.
//! - `STOP_MIB` (2048), `STOP_AFTER_S` (8), `STOP_MAX_FRAC` (0.8),
//!   `STOP_CONN_MIBPS` (a per-connection throttle; none by default).
//! - `STOP_ACTION`: `pause`, `cancel`, `shutdown`, or several, comma
//!   separated (default `pause`). `STOP_TRIALS` (3).
//! - `STOP_ARMS`: `old,time,new` (any of them) interleaves checkpoint
//!   cadences trial by trial in one process: `old` sets
//!   `VOLTGET_EXP_CKPT_MS=2000`, `VOLTGET_EXP_CKPT_BYTES=67108864` and
//!   `VOLTGET_EXP_FLUSH_BUDGET_MS=0` (before e3dcbae); `time` only
//!   `VOLTGET_EXP_FLUSH_BUDGET_MS=0` (e3dcbae: every 10 s, by time only);
//!   `new` removes every checkpoint knob (the product's defaults: 10 s or
//!   the flush budget). Each arm removes the knobs it does not set. They
//!   act only in a build with `voltget-core/exp-knobs`. Unset: the
//!   environment as inherited, labelled `STOP_ARM`.
//!
//!   cargo test -p voltget-app-api --features voltget-core/exp-knobs --test slow_disk_stop -- --ignored --nocapture --test-threads 1

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use sha2::{Digest, Sha256};
use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::resume::{BootStamp, ResumeStore};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;
/// `VoltGetCore::shutdown`'s wait for its downloads.
const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(10);

fn wired() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(931),
        ipv6_if_index: 931,
        name: "Ethernet".into(),
        description: "synthetic loopback adapter for the stop latency measurement".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec!["127.0.0.1".parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    }
}

fn env_or<T: std::str::FromStr>(k: &str, d: T) -> T {
    std::env::var(k).ok().and_then(|v| v.trim().parse().ok()).unwrap_or(d)
}

fn emit(line: &str) {
    println!("{line}");
    if let Ok(p) = std::env::var("STOP_OUT") {
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(p).unwrap();
        writeln!(f, "{line}").unwrap();
    }
}

fn config(dir: &Path) -> CoreConfig {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![wired()]);
    cfg.progress_interval = Duration::from_millis(100);
    cfg
}

/// Where the download's resume state may be: staged (its metadata folder in
/// the data folder) or, failing a staging folder, beside the destination.
fn stores(dir: &Path, id: DownloadId, destination: &str) -> Vec<ResumeStore> {
    let mut v = vec![ResumeStore::in_dir(voltget_app_api::staging::meta_dir(&dir.join("state"), id))];
    if !destination.is_empty() {
        v.push(ResumeStore::for_destination(destination));
    }
    v
}

/// The manifest as it is on disk now: its modification time and length.
fn manifest_sig(stores: &[ResumeStore]) -> Option<(SystemTime, u64)> {
    stores.iter().find_map(|s| {
        let m = std::fs::metadata(s.manifest_path()).ok()?;
        Some((m.modified().ok()?, m.len()))
    })
}

/// What the manifest alone commits (a power loss's view), and with the
/// written journal of this boot (a crash of VoltGet's).
async fn committed(stores: &[ResumeStore]) -> (i64, i64) {
    for s in stores {
        if s.manifest_path().is_file() {
            let alone = s.load().await.ok().flatten().map_or(-1, |m| m.bytes_committed as i64);
            let with = s.load_with_written(BootStamp::current()).await.ok().flatten().map_or(-1, |m| m.bytes_committed as i64);
            return (alone, with);
        }
    }
    (-1, -1)
}

fn sha_of_file(path: PathBuf) -> Option<Vec<u8>> {
    let mut f = std::fs::File::open(path).ok()?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 8 * MIB as usize];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Some(h.finalize().to_vec())
}

/// The origin's bytes' SHA-256, computed once per size.
fn sha_of_virtual(len: u64) -> Vec<u8> {
    static DONE: Mutex<Option<(u64, Vec<u8>)>> = Mutex::new(None);
    let mut done = DONE.lock().unwrap();
    if let Some((l, h)) = done.as_ref() {
        if *l == len {
            return h.clone();
        }
    }
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 8 * MIB as usize];
    let mut at = 0u64;
    while at < len {
        let n = (len - at).min(buf.len() as u64) as usize;
        for (i, b) in buf[..n].iter_mut().enumerate() {
            *b = voltget_testserver::virtual_byte(at + i as u64);
        }
        h.update(&buf[..n]);
        at += n as u64;
    }
    let out = h.finalize().to_vec();
    *done = Some((len, out.clone()));
    out
}

/// The checkpoint knobs an arm may set.
const ARM_KNOBS: [&str; 4] = ["VOLTGET_EXP_CKPT_MS", "VOLTGET_EXP_CKPT_BYTES", "VOLTGET_EXP_FLUSH_BUDGET_MS", "VOLTGET_EXP_PROBE_BYTES"];

/// Set the checkpoint knobs for an arm, removing the others; `None` leaves
/// the environment as it is.
fn set_arm(arm: Option<&str>) {
    let set: &[(&str, &str)] = match arm {
        None => return,
        Some("old") => &[("VOLTGET_EXP_CKPT_MS", "2000"), ("VOLTGET_EXP_CKPT_BYTES", "67108864"), ("VOLTGET_EXP_FLUSH_BUDGET_MS", "0")],
        Some("time") => &[("VOLTGET_EXP_FLUSH_BUDGET_MS", "0")],
        Some("new") => &[],
        Some(other) => panic!("unknown arm {other:?}: old, time or new"),
    };
    for k in ARM_KNOBS {
        match set.iter().find(|(n, _)| *n == k) {
            Some((_, v)) => std::env::set_var(k, v),
            None => std::env::remove_var(k),
        }
    }
}

async fn wait_terminal(core: &VoltGetCore, id: DownloadId, limit: Duration) -> Option<voltget_app_api::DownloadDetails> {
    let t = Instant::now();
    loop {
        let d = core.get_download(id).await;
        match &d {
            Some(d) if d.summary.state.is_terminal() => return Some(d.clone()),
            _ if t.elapsed() > limit => return d,
            _ => {}
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn one(action: &str, arm: Option<&str>, trial: u32) {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    set_arm(arm);
    let arm_label = arm.map(str::to_string).unwrap_or_else(|| std::env::var("STOP_ARM").unwrap_or_else(|_| "env".into()));
    let ckpt_env = ARM_KNOBS.iter().map(|k| std::env::var(k).unwrap_or_else(|_| "-".into())).collect::<Vec<_>>().join("/");
    let size = env_or("STOP_MIB", 2048u64) * MIB;
    let after = Duration::from_secs_f64(env_or("STOP_AFTER_S", 8.0f64));
    let max_frac = env_or("STOP_MAX_FRAC", 0.8f64);
    let disk = std::env::var("STOP_DISK").unwrap_or_else(|_| "?".into());

    let mut b = Behaviour::serving(bytes::Bytes::new());
    b.virtual_len = Some(size);
    if let Some(r) = std::env::var("STOP_CONN_MIBPS").ok().and_then(|v| v.trim().parse::<u64>().ok()) {
        b.throttle_bps = Some(r * MIB);
    }
    let origin = TestOrigin::start(b).await.unwrap();
    let st = origin.stats();

    let base = std::env::var_os("STOP_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir);
    let dir = base.join(format!("voltget-stop-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    assert!(!dir.exists(), "{} is not this trial's", dir.display());
    std::fs::create_dir_all(dir.join("downloads")).unwrap();

    let core = VoltGetCore::start(config(&dir)).await.unwrap();
    let created = Instant::now();
    let id = core.create_download(CreateDownloadRequest::new(origin.file_url(), "")).await.unwrap();

    // Run until the stop is due, watching the manifest the periodic
    // checkpoints write.
    let (mut destination, mut sig, mut changed_at, mut manifests_before) = (String::new(), None, None::<Instant>, 0u32);
    let mut finished_early = false;
    let mut bytes_at_call: u64;
    loop {
        let d = core.get_download(id).await.unwrap();
        if destination.is_empty() {
            destination = d.summary.destination.clone();
        }
        let now_sig = manifest_sig(&stores(&dir, id, &destination));
        if now_sig.is_some() && now_sig != sig {
            sig = now_sig;
            changed_at = Some(Instant::now());
            manifests_before += 1;
        }
        bytes_at_call = d.summary.downloaded_bytes;
        if d.summary.state.is_terminal() {
            finished_early = true;
            break;
        }
        if created.elapsed() >= after || bytes_at_call as f64 >= max_frac * size as f64 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let stores = stores(&dir, id, &destination);
    let at_ms = created.elapsed().as_millis();
    let since_manifest_ms = changed_at.map_or(-1, |t| t.elapsed().as_millis() as i64);
    let sent_at_call = st.body_bytes_sent.load(Ordering::Relaxed);

    let asked = Instant::now();
    let (mut call_ms, mut state_ms, mut shutdown_ms) = (-1i64, -1i64, -1i64);
    let (mut last_manifest_ms, mut manifests_after) = (-1i64, 0u32);
    let mut call_error = String::new();
    let quiet = Duration::from_millis(1500);
    let watch_limit = Duration::from_secs(env_or("STOP_WATCH_S", 90u64));
    let target = match action {
        "cancel" => DownloadState::Cancelled,
        _ => DownloadState::Paused,
    };

    let mut core = Some(core);
    if !finished_early {
        let c = core.as_ref().unwrap();
        let done = AtomicBool::new(false);
        let call = async {
            let r = match action {
                "pause" => c.pause(id).await,
                "cancel" => c.cancel(id).await,
                "shutdown" => c.shutdown().await,
                other => panic!("unknown action {other:?}: pause, cancel or shutdown"),
            };
            done.store(true, Ordering::Relaxed);
            (r, asked.elapsed())
        };
        let watch = async {
            let mut ended_at: Option<Duration> = None;
            while asked.elapsed() < watch_limit {
                tokio::time::sleep(Duration::from_millis(10)).await;
                let s = manifest_sig(&stores);
                if s.is_some() && s != sig {
                    sig = s;
                    last_manifest_ms = asked.elapsed().as_millis() as i64;
                    manifests_after += 1;
                }
                if state_ms < 0 {
                    if let Some(d) = c.get_download(id).await {
                        if d.summary.state == target {
                            state_ms = asked.elapsed().as_millis() as i64;
                        }
                    }
                }
                // Over once the call has returned (and for a pause or a cancel the
                // state is reached) and the manifest has been quiet a while.
                let finished = done.load(Ordering::Relaxed) && (action == "shutdown" || state_ms >= 0);
                if finished && ended_at.is_none() {
                    ended_at = Some(asked.elapsed());
                }
                if let Some(e) = ended_at {
                    let last = Duration::from_millis(last_manifest_ms.max(0) as u64).max(e);
                    if asked.elapsed() > last + quiet {
                        break;
                    }
                }
            }
        };
        let ((r, took), ()) = tokio::join!(call, watch);
        if let Err(e) = r {
            call_error = format!("{e:?}");
        }
        if action == "shutdown" {
            shutdown_ms = took.as_millis() as i64;
        } else {
            call_ms = took.as_millis() as i64;
        }
    }
    let deadline_hit = shutdown_ms >= SHUTDOWN_DEADLINE.as_millis() as i64;
    let (manifest_committed, journal_committed) = committed(&stores).await;
    let shown_after = match core.as_ref() {
        Some(c) if action != "shutdown" => c.get_download(id).await.map_or(-1, |d| d.summary.downloaded_bytes as i64),
        _ => -1,
    };

    // Resume (a shutdown: a new Core on the same data folder) and finish.
    let mut restart_state = String::new();
    let (mut resumed_bytes, mut completed_exact, mut resume_ms, mut verify_ms) = (-1i64, None::<bool>, -1i64, -1i64);
    if action != "cancel" && !finished_early {
        if action == "shutdown" {
            drop(core.take());
            core = Some(VoltGetCore::start(config(&dir)).await.unwrap());
        }
        let c = core.as_ref().unwrap();
        let resumed = Instant::now();
        if let Some(d) = c.get_download(id).await {
            restart_state = format!("{:?}", d.summary.state);
            if matches!(d.summary.state, DownloadState::Paused | DownloadState::Failed) {
                if let Err(e) = c.resume(id).await {
                    call_error.push_str(&format!(" resume: {e:?}"));
                }
            }
        }
        if let Some(d) = wait_terminal(c, id, Duration::from_secs(600)).await {
            resume_ms = resumed.elapsed().as_millis() as i64;
            resumed_bytes = d.resumed_bytes as i64;
            let verified = Instant::now();
            let exact = d.summary.state == DownloadState::Completed && {
                let path = PathBuf::from(&d.summary.destination);
                let got = tokio::task::spawn_blocking(move || sha_of_file(path)).await.unwrap();
                let want = tokio::task::spawn_blocking(move || sha_of_virtual(size)).await.unwrap();
                got.as_deref() == Some(want.as_slice())
            };
            verify_ms = verified.elapsed().as_millis() as i64;
            completed_exact = Some(exact);
            if !exact {
                call_error.push_str(&format!(" final state {:?}", d.summary.state));
            }
        }
    }
    let rate_mibps = bytes_at_call as f64 / MIB as f64 / (at_ms.max(1) as f64 / 1000.0);
    emit(&format!(
        r#"{{"disk":{disk:?},"arm":{arm_label:?},"ckpt_env":{ckpt_env:?},"action":{action:?},"trial":{trial},"size_mib":{},"finished_early":{finished_early},"at_ms":{at_ms},"bytes_at_call":{bytes_at_call},"origin_sent_at_call":{sent_at_call},"rate_mibps":{rate_mibps:.1},"manifests_before":{manifests_before},"since_manifest_ms":{since_manifest_ms},"call_ms":{call_ms},"state_ms":{state_ms},"last_manifest_ms":{last_manifest_ms},"manifests_after":{manifests_after},"shutdown_ms":{shutdown_ms},"deadline_hit":{deadline_hit},"manifest_committed":{manifest_committed},"journal_committed":{journal_committed},"shown_after":{shown_after},"restart_state":{restart_state:?},"resumed_bytes":{resumed_bytes},"resume_ms":{resume_ms},"verify_ms":{verify_ms},"completed_exact":{},"error":{:?}}}"#,
        size / MIB,
        completed_exact.map_or("null".to_string(), |e| e.to_string()),
        call_error.trim(),
    ));
    if let Some(c) = core.take() {
        let _ = c.shutdown().await;
    }
    drop(origin);
    voltget_testserver::scratch::remove_dir(&dir);
    // Let the disk settle before the next trial.
    tokio::time::sleep(Duration::from_secs(env_or("STOP_SETTLE_S", 3u64))).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "RC2 issue 11 stop latency measurement; run with --ignored"]
async fn slow_disk_stop_runs() {
    let trials: u32 = env_or("STOP_TRIALS", 3u32);
    let actions: Vec<String> = std::env::var("STOP_ACTION").unwrap_or_else(|_| "pause".into()).split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    let arms: Vec<Option<String>> = match std::env::var("STOP_ARMS") {
        Ok(v) if !v.trim().is_empty() => v.split(',').map(|s| Some(s.trim().to_string())).collect(),
        _ => vec![None],
    };
    for trial in 1..=trials {
        for action in &actions {
            for arm in &arms {
                one(action, arm.as_deref(), trial).await;
            }
        }
    }
}
