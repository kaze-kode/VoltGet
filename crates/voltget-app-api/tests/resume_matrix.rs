// SPDX-License-Identifier: AGPL-3.0-only
//! Pause and Resume, proven by the bytes the origin sent.
//!
//! A download is paused at about 40 %, then resumed; the origin counts every
//! body byte it hands out. A resume that reuses the partial file sends about
//! the remaining 60 %; one that restarted sends the whole file again. The
//! progress bar cannot tell these apart — the origin can.
//!
//! The engine runs at its production timings here (durable checkpoints
//! every 10 s by time only, 100 ms written journal), not the shortened ones
//! other Core tests use, so
//! what is measured is what a user gets.

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, DownloadState, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;
const SIZE: u64 = 16 * MIB;

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(907),
        ipv6_if_index: 907,
        name: "TestLink".into(),
        description: "synthetic loopback adapter for resume tests".into(),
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

/// A test's own folder, removed with it: each run left a Core's state and
/// its download in TEMP before.
struct Scratch(PathBuf);

impl std::ops::Deref for Scratch {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        voltget_testserver::scratch::remove_dir(&self.0);
    }
}

fn scratch(tag: &str) -> Scratch {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let d = std::env::temp_dir().join(format!("voltget-resume-{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(d.join("downloads")).unwrap();
    Scratch(d)
}

async fn core(dir: &Path) -> VoltGetCore {
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.progress_interval = Duration::from_millis(50);
    VoltGetCore::start(cfg).await.expect("core starts")
}

async fn wait(core: &VoltGetCore, id: DownloadId, within: Duration, what: &str, pred: impl Fn(&voltget_app_api::DownloadDetails) -> bool) {
    let deadline = Instant::now() + within;
    loop {
        let d = core.get_download(id).await.expect("download exists");
        if pred(&d) {
            return;
        }
        assert!(Instant::now() < deadline, "{what}: state {:?}, {} bytes, error {:?}", d.summary.state, d.summary.downloaded_bytes, d.summary.error);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn sha(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

fn sent(o: &TestOrigin) -> u64 {
    o.stats().body_bytes_sent.load(Ordering::Relaxed)
}

/// Start a download of `body` from `origin`, pause it once it has `at` bytes,
/// and return its id and what it had when it stopped.
async fn start_and_pause(core: &VoltGetCore, origin: &TestOrigin, at: u64) -> (DownloadId, u64) {
    let mut req = CreateDownloadRequest::new(origin.file_url(), "");
    req.file_name = Some("resume.bin".into());
    let id = core.create_download(req).await.unwrap();
    wait(core, id, Duration::from_secs(60), "reaching the pause point", |d| d.summary.downloaded_bytes >= at).await;
    core.pause(id).await.expect("pause accepted");
    wait(core, id, Duration::from_secs(20), "pausing", |d| d.summary.state == DownloadState::Paused).await;
    let kept = core.get_download(id).await.unwrap().summary.downloaded_bytes;
    (id, kept)
}

/// What resuming cost.
struct Resumed {
    /// Body bytes the origin sent for it.
    sent: u64,
    /// Bytes covered by the ranges it was asked for, each byte once; not the
    /// one-byte probe nor a kept boundary's witness window (`asked_between`);
    /// `Err` when a window was asked twice or a request reached into one.
    asked: Result<u64, String>,
    /// Bytes the resume took back from what was on disk.
    restored: u64,
}

/// Resume, finish, and report what it cost.
async fn resume_and_finish(core: &VoltGetCore, dir: &Path, origin: &TestOrigin, id: DownloadId, expected: &[u8]) -> Resumed {
    // Whatever was in flight when the pause landed has arrived by now.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let kept = kept_ranges(core, dir, id).await;
    let before = sent(origin);
    let resumed_at = Instant::now();
    origin.set(|b| b.throttle_bps = None);
    core.resume(id).await.expect("resume accepted");
    wait(core, id, Duration::from_secs(60), "finishing", |d| d.summary.state.is_terminal()).await;
    let d = core.get_download(id).await.unwrap();
    assert_eq!(d.summary.state, DownloadState::Completed, "{:?}", d.summary.error);
    let got = std::fs::read(&d.summary.destination).unwrap();
    assert!(sha(&got) == sha(expected), "the finished file is not the origin's");
    Resumed { sent: sent(origin) - before, asked: asked_between(origin, resumed_at, None, &kept), restored: d.resumed_bytes }
}

/// The ranges the paused download kept: the committed ranges of its manifest.
async fn kept_ranges(core: &VoltGetCore, dir: &Path, id: DownloadId) -> Vec<(u64, u64)> {
    let destination = core.get_download(id).await.unwrap().summary.destination;
    let staged = voltget_core::resume::ResumeStore::in_dir(voltget_app_api::staging::meta_dir(&dir.join("state"), id));
    let beside = voltget_core::resume::ResumeStore::for_destination(&destination);
    [staged, beside]
        .iter()
        .find_map(|s| std::fs::read(s.manifest_path()).ok())
        .and_then(|b| serde_json::from_slice::<voltget_core::resume::ResumeManifest>(&b).ok())
        .map(|m| m.committed.iter().map(|r| (r.start, r.end)).collect())
        .unwrap_or_default()
}

/// The bytes covered by the ranges requested from `from` on (and before
/// `until`, if given), each byte once; not the one-byte probe, and not the
/// 16 KiB before each boundary of `kept` the resume went on from, each once
/// (B-28's witness of the bytes kept there; a window asked twice fails here).
fn asked_between(origin: &TestOrigin, from: Instant, until: Option<Instant>, kept: &[(u64, u64)]) -> Result<u64, String> {
    let spans: Vec<(u64, u64)> = origin
        .stats()
        .spans()
        .into_iter()
        .filter(|s| !(s.start == 0 && s.end <= 1) && s.requested.is_some_and(|t| t >= from && until.is_none_or(|u| t < u)))
        .map(|s| (s.start, s.end))
        .collect();
    // A resume on weak evidence compares whole sample windows inside what was
    // kept, wherever they fall: one can end inside a boundary's witness window
    // (two runs on 2026-12-18 did). Set aside here, and counted below.
    let sample = |(a, b): &(u64, u64)| b - a == voltget_core::source::SAMPLE_WINDOW && kept.iter().any(|(s, e)| s <= a && b <= e);
    let (samples, spans): (Vec<_>, Vec<_>) = spans.into_iter().partition(sample);
    let (mut spans, _) = voltget_testserver::without_resume_witnesses(&spans, kept, SIZE)?;
    spans.extend(samples);
    spans.sort();
    let (mut asked, mut cur) = (0u64, None::<(u64, u64)>);
    for (a, b) in spans {
        match cur {
            Some((s, e)) if a <= e => cur = Some((s, e.max(b))),
            Some((s, e)) => {
                asked += e - s;
                cur = Some((a, b));
            }
            None => cur = Some((a, b)),
        }
    }
    Ok(asked + cur.map_or(0, |(s, e)| e - s))
}

/// Resumed, not restarted: the resume took back at least the `kept` bytes
/// (the count read at Paused can trail the pause's own last checkpoint by a
/// progress interval), and after resuming the origin was asked again for
/// none of what it took back, bar the windows a resume on weak evidence
/// compares first.
///
/// Counted by the ranges asked for, each byte once, not by the bytes sent.
/// A range split while its response is open is sent twice in part, and how
/// much depends on how the connections' tails interleave: the old check,
/// "sent no more than what was missing plus 2 MiB", was missed by 64 KiB
/// once in a loaded suite (Advanced E resumes at eight connections). Those
/// bytes are bounded where they arise (`continuous_streams`).
fn assert_resumed(r: &Resumed, kept: u64) {
    assert_resumed_comparing(r, kept, 0);
}

/// [`assert_resumed`] for an origin nothing else tells versions apart in (a
/// weak ETag, or no validator): before the finished file takes its name it is
/// compared with the origin once more at spread windows (IDM-REA feature 1,
/// `source::verify_spread`), and requests that start after bytes already
/// written ask up to 16 KiB of them again as boundary witnesses (the Hybrid
/// Integrity Guard), at most their budget for the file in all: so many bytes
/// asked again, and no more. The bound still fails a restart (the whole file
/// asked again).
fn assert_resumed_and_spread_checked(r: &Resumed, kept: u64) {
    let spread = voltget_core::source::SPREAD_SAMPLES as u64 * voltget_core::source::SAMPLE_WINDOW;
    assert_resumed_comparing(r, kept, spread + voltget_core::session::witness_budget_for(SIZE));
}

fn assert_resumed_comparing(r: &Resumed, kept: u64, spread: u64) {
    assert!(r.restored >= kept, "the resume took back {} of the {kept} bytes kept: restarted", r.restored);
    let compared = voltget_core::source::SAMPLES as u64 * voltget_core::source::SAMPLE_WINDOW + spread;
    let asked = r.asked.clone().unwrap_or_else(|e| panic!("{e}"));
    let again = asked.saturating_sub(SIZE - r.restored);
    assert!(again <= compared, "asked again for {again} bytes it had restored; the comparisons take {compared}");
}

fn origin_body(seed: u8) -> bytes::Bytes {
    let mut v = Behaviour::pseudo_random(SIZE as usize).to_vec();
    for b in v.iter_mut().step_by(4096) {
        *b = b.wrapping_add(seed);
    }
    v.into()
}

async fn origin(etag: Option<&str>, last_modified: Option<&str>, body: bytes::Bytes) -> TestOrigin {
    let mut b = Behaviour::serving(body);
    b.etag = etag.map(str::to_string);
    b.last_modified = last_modified.map(str::to_string);
    // About 4 MiB/s at Automatic's opening connections: 40 % in under 2 s.
    b.throttle_bps = Some(MIB);
    TestOrigin::start(b).await.unwrap()
}

/// What a resume of a download paused with `kept` bytes may cost: the rest,
/// plus what was in flight or overlapped at the pause (well under a lease).
const LM: &str = "Tue, 01 Sep 2026 10:00:00 GMT";

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_strong_etag_resumes_from_where_it_paused() {
    let dir = scratch("strong");
    let body = origin_body(0);
    let o = origin(Some("\"v1\""), Some(LM), body.clone()).await;
    let c = core(&dir).await;
    let (id, kept) = start_and_pause(&c, &o, SIZE * 2 / 5).await;
    assert!(kept >= SIZE / 3, "paused with {kept} bytes");
    assert!(!c.get_download(id).await.unwrap().summary.restarts_on_resume, "a strong ETag resumes");
    let r = resume_and_finish(&c, &dir, &o, id, &body).await;
    eprintln!("strong ETag: kept {kept}, resumed asking for {:?} and sent {} of {SIZE}", r.asked, r.sent);
    assert_resumed(&r, kept);
    assert!(c.get_download(id).await.unwrap().resumed_bytes >= kept - MIB);
    c.shutdown().await.unwrap();
}

/// The files under `dir` a download keeps while unfinished: its part file
/// and its resume state.
fn partial_files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                todo.push(p);
                continue;
            }
            let name = p.file_name().unwrap_or_default().to_string_lossy().into_owned();
            if name.ends_with(".part") || name.ends_with(".voltget-part") || matches!(name.as_str(), "resume.json" | "resume.bak" | "written.json") {
                found.push(p);
            }
        }
    }
    found
}

/// RC2 issue 11 stop latency, through the Core: a cancel discards the
/// partial files, so the session makes nothing durable for it (no sync of
/// the part file is asked for after the cancel, no manifest published), and
/// once it reads Cancelled the part file and the resume state are gone. A
/// Pause still ends with its final checkpoint, a sync then the manifest,
/// and resumes to the exact file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_takes_no_final_sync_and_a_pause_still_does() {
    use voltget_core::session::test_hooks::{checkpoint_events, hold_syncs, CheckpointEvent};
    let dir = scratch("stopsync");
    // The part file is staged under this test's own folder: its name is in
    // the part file's path, and in no other test's.
    let marker = dir.file_name().unwrap().to_string_lossy().into_owned();
    hold_syncs(&marker, Duration::ZERO);
    let body = origin_body(3);
    let o = origin(Some("\"v1\""), Some(LM), body.clone()).await;
    let c = core(&dir).await;

    let mut req = CreateDownloadRequest::new(o.file_url(), "");
    req.file_name = Some("cancelled.bin".into());
    let id = c.create_download(req).await.unwrap();
    wait(&c, id, Duration::from_secs(60), "getting under way", |d| d.summary.downloaded_bytes >= SIZE / 4).await;
    let held = partial_files(&dir);
    assert!(held.iter().any(|p| p.to_string_lossy().ends_with(".part")), "no part file while it downloads: {held:?}");
    assert!(checkpoint_events(&marker).iter().any(|(_, e)| *e == CheckpointEvent::SyncAsked), "the seams see this download's syncs");
    let cancelled_at = Instant::now();
    c.cancel(id).await.expect("cancel accepted");
    wait(&c, id, Duration::from_secs(20), "cancelling", |d| d.summary.state == DownloadState::Cancelled).await;
    let after: Vec<CheckpointEvent> = checkpoint_events(&marker).iter().filter(|(t, _)| *t >= cancelled_at).map(|(_, e)| *e).collect();
    eprintln!("cancel: {:?} to Cancelled, checkpoint steps after it {after:?}", cancelled_at.elapsed());
    assert!(after.is_empty(), "the cancel made something durable: {after:?}");
    let left = partial_files(&dir);
    assert!(left.is_empty(), "the cancel left partial files: {left:?}");

    let mut req = CreateDownloadRequest::new(o.file_url(), "");
    req.file_name = Some("paused.bin".into());
    let id = c.create_download(req).await.unwrap();
    wait(&c, id, Duration::from_secs(60), "getting under way", |d| d.summary.downloaded_bytes >= SIZE / 4).await;
    let paused_at = Instant::now();
    c.pause(id).await.expect("pause accepted");
    wait(&c, id, Duration::from_secs(20), "pausing", |d| d.summary.state == DownloadState::Paused).await;
    let after: Vec<CheckpointEvent> = checkpoint_events(&marker).iter().filter(|(t, _)| *t >= paused_at).map(|(_, e)| *e).collect();
    hold_syncs(&marker, Duration::ZERO);
    eprintln!("pause: checkpoint steps after it {after:?}");
    assert!(after.contains(&CheckpointEvent::SyncAsked), "the Pause took no final sync: {after:?}");
    assert_eq!(after.last(), Some(&CheckpointEvent::ManifestSaved), "the Pause's last step is its manifest: {after:?}");
    let kept = c.get_download(id).await.unwrap().summary.downloaded_bytes;
    let r = resume_and_finish(&c, &dir, &o, id, &body).await;
    assert_resumed(&r, kept);
    c.shutdown().await.unwrap();
}

/// The defect: an origin that offers only `Last-Modified` (many do) made
/// every Pause a restart from zero, because resuming demanded a strong
/// `ETag`. The bytes on disk are now compared with the origin's first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn last_modified_alone_resumes_once_the_bytes_are_shown_to_match() {
    let dir = scratch("lm");
    let body = origin_body(0);
    let o = origin(None, Some(LM), body.clone()).await;
    let c = core(&dir).await;
    let (id, kept) = start_and_pause(&c, &o, SIZE * 2 / 5).await;
    assert!(!c.get_download(id).await.unwrap().summary.restarts_on_resume, "Last-Modified is not announced as a restart");
    let r = resume_and_finish(&c, &dir, &o, id, &body).await;
    eprintln!("Last-Modified only: kept {kept}, resumed asking for {:?} and sent {} of {SIZE}", r.asked, r.sent);
    assert_resumed(&r, kept);
    c.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_weak_etag_resumes_once_the_bytes_are_shown_to_match() {
    let dir = scratch("weak");
    let body = origin_body(0);
    let o = origin(Some("W/\"v1\""), None, body.clone()).await;
    let c = core(&dir).await;
    let (id, kept) = start_and_pause(&c, &o, SIZE * 2 / 5).await;
    let r = resume_and_finish(&c, &dir, &o, id, &body).await;
    assert_resumed_and_spread_checked(&r, kept);
    c.shutdown().await.unwrap();
}

/// Same size, same `Last-Modified`, different bytes: the samples differ, so
/// the download starts over instead of splicing two versions.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_file_replaced_under_the_same_date_starts_over_and_is_the_new_file() {
    let dir = scratch("replaced");
    let o = origin(None, Some(LM), origin_body(0)).await;
    let c = core(&dir).await;
    let (id, _) = start_and_pause(&c, &o, SIZE * 2 / 5).await;
    let replaced = origin_body(7);
    o.set(|b| b.body = replaced.clone());
    let extra = resume_and_finish(&c, &dir, &o, id, &replaced).await.sent;
    assert!(extra >= SIZE, "only {extra} bytes: old and new bytes were mixed");
    c.shutdown().await.unwrap();
}

/// A changed strong `ETag` is a new file: start over, end with the new file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_changed_etag_starts_over_and_is_the_new_file() {
    let dir = scratch("changed");
    let o = origin(Some("\"v1\""), None, origin_body(0)).await;
    let c = core(&dir).await;
    let (id, _) = start_and_pause(&c, &o, SIZE * 2 / 5).await;
    let replaced = origin_body(9);
    o.set(|b| {
        b.body = replaced.clone();
        b.etag = Some("\"v2\"".into());
    });
    let extra = resume_and_finish(&c, &dir, &o, id, &replaced).await.sent;
    assert!(extra >= SIZE, "only {extra} bytes: old and new versions were mixed");
    c.shutdown().await.unwrap();
}

/// No validator at all, but ranges and a length: file hosts such as
/// MediaFire send neither an `ETag` nor a `Last-Modified`. Every Pause used
/// to become a restart from zero (a 3.7 GB file paused at 1 % started over).
/// The bytes on disk are compared with the origin's first, as for weak
/// evidence, and the download carries on from where it stopped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_validator_resumes_once_the_bytes_are_shown_to_match() {
    let dir = scratch("none");
    let body = origin_body(0);
    let o = origin(None, None, body.clone()).await;
    let c = core(&dir).await;
    let (id, kept) = start_and_pause(&c, &o, SIZE * 2 / 5).await;
    assert!(!c.get_download(id).await.unwrap().summary.restarts_on_resume, "no validator is not announced as a restart");
    let r = resume_and_finish(&c, &dir, &o, id, &body).await;
    eprintln!("no validator: kept {kept}, resumed asking for {:?} and sent {} of {SIZE}", r.asked, r.sent);
    assert_resumed_and_spread_checked(&r, kept);
    c.shutdown().await.unwrap();
}

/// No validator, and the file replaced by another of the same size: the
/// samples differ, so the download starts over instead of splicing two
/// files, and ends as the new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_validator_and_a_replaced_file_starts_over_and_is_the_new_file() {
    let dir = scratch("none-replaced");
    let o = origin(None, None, origin_body(0)).await;
    let c = core(&dir).await;
    let (id, _) = start_and_pause(&c, &o, SIZE * 2 / 5).await;
    let replaced = origin_body(5);
    o.set(|b| b.body = replaced.clone());
    let extra = resume_and_finish(&c, &dir, &o, id, &replaced).await.sent;
    assert!(extra >= SIZE, "only {extra} bytes: old and new bytes were mixed");
    c.shutdown().await.unwrap();
}

/// A server that ignores ranges cannot be resumed by anyone: that restart
/// is still said while the download is paused, before Resume is pressed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_without_ranges_announces_the_restart() {
    let dir = scratch("noranges");
    let body = origin_body(0);
    let mut b = Behaviour::serving(body.clone());
    b.support_ranges = false;
    b.throttle_bps = Some(MIB);
    let o = TestOrigin::start(b).await.unwrap();
    let c = core(&dir).await;
    let (id, _) = start_and_pause(&c, &o, SIZE / 5).await;
    assert!(c.get_download(id).await.unwrap().summary.restarts_on_resume, "the restart is announced");
    let extra = resume_and_finish(&c, &dir, &o, id, &body).await.sent;
    assert!(extra >= SIZE, "{extra} bytes");
    c.shutdown().await.unwrap();
}

/// Pause three times: every resume takes back what its pause kept, and asks
/// the origin again for none of it.
///
/// Judged per resume on the ranges asked for, as `assert_resumed` judges one
/// resume. The old check, "the origin sent no more than the file plus
/// 6 MiB in all", counted bytes sent: each of the four legs can send part of
/// a split range twice (1–2.2 MB a resume was measured at eight
/// connections), so that sum depended on how the tails interleaved under
/// load, not on what a resume re-fetched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pausing_three_times_refetches_almost_nothing() {
    let dir = scratch("thrice");
    let body = origin_body(0);
    let o = origin(Some("\"v1\""), None, body.clone()).await;
    let c = core(&dir).await;
    let (id, mut kept) = start_and_pause(&c, &o, SIZE / 5).await;
    for at in [SIZE * 11 / 20, SIZE * 4 / 5] {
        // Whatever was in flight when the pause landed has arrived by now.
        tokio::time::sleep(Duration::from_millis(300)).await;
        o.set(|b| b.throttle_bps = Some(MIB));
        let resumed_at = Instant::now();
        c.resume(id).await.unwrap();
        wait(&c, id, Duration::from_secs(60), "reaching the next pause point", |d| d.summary.downloaded_bytes >= at).await;
        c.pause(id).await.unwrap();
        wait(&c, id, Duration::from_secs(20), "pausing again", |d| d.summary.state == DownloadState::Paused).await;
        let paused = c.get_download(id).await.unwrap();
        let r = Resumed { sent: 0, asked: asked_between(&o, resumed_at, Some(Instant::now()), &[]), restored: paused.resumed_bytes };
        assert_resumed(&r, kept);
        kept = paused.summary.downloaded_bytes;
    }
    let r = resume_and_finish(&c, &dir, &o, id, &body).await;
    assert_resumed(&r, kept);
    eprintln!("three pauses: {} bytes sent for a {SIZE}-byte file", sent(&o));
    c.shutdown().await.unwrap();
}

/// Pause, quit VoltGet, start it again, resume: the partial file and its
/// ranges survive the restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pause_survives_quitting_and_restarting() {
    let dir = scratch("restart");
    let body = origin_body(0);
    let o = origin(Some("\"v1\""), Some(LM), body.clone()).await;
    let c = core(&dir).await;
    let (id, kept) = start_and_pause(&c, &o, SIZE * 2 / 5).await;
    c.shutdown().await.unwrap();
    let c = core(&dir).await;
    let d = c.get_download(id).await.unwrap();
    assert_eq!(d.summary.state, DownloadState::Paused);
    let remembered = d.summary.downloaded_bytes;
    assert!(remembered >= kept - MIB, "{remembered} of {kept} bytes remembered");
    let r = resume_and_finish(&c, &dir, &o, id, &body).await;
    assert_resumed(&r, remembered);
    c.shutdown().await.unwrap();
}

/// A download the previous process was transferring when it ended (a
/// crash, a kill) comes back Paused, showing what its resume state holds,
/// not the job store's last count. Real-app QA saw one come back "paused at
/// 0 B" with 16 MB on disk. The store is put back as a crash leaves it: the
/// download recorded as transferring, its count from before its bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_download_interrupted_by_a_crash_comes_back_with_what_it_has() {
    let dir = scratch("crash");
    let body = origin_body(0);
    let o = origin(Some("\"v1\""), None, body.clone()).await;
    let c = core(&dir).await;
    let (id, kept) = start_and_pause(&c, &o, SIZE * 2 / 5).await;
    c.shutdown().await.unwrap();
    let store = dir.join("state").join("voltget-jobs.json");
    let mut v: serde_json::Value = serde_json::from_slice(&std::fs::read(&store).unwrap()).unwrap();
    let mut found = false;
    for j in v["jobs"].as_array_mut().unwrap() {
        if j["id"] == serde_json::json!(id.0) {
            j["state"] = "downloading".into();
            j["downloaded_bytes"] = 0.into();
            found = true;
        }
    }
    assert!(found, "the job is in the store");
    std::fs::write(&store, serde_json::to_vec(&v).unwrap()).unwrap();

    let c = core(&dir).await;
    let d = c.get_download(id).await.unwrap();
    assert_eq!(d.summary.state, DownloadState::Paused, "an interrupted download comes back paused");
    let shown = d.summary.downloaded_bytes;
    assert!(shown >= kept, "it shows {shown} bytes of the {kept} its resume state holds");
    let r = resume_and_finish(&c, &dir, &o, id, &body).await;
    assert_resumed(&r, shown);
    c.shutdown().await.unwrap();
}
