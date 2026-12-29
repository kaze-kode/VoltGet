// SPDX-License-Identifier: AGPL-3.0-only
//! A large FTP download is fetched over several sessions at once, each from
//! `REST` to the end of its own segment (ENG-055). The test server paces each
//! data connection on its own, as servers that cap a session's rate do.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::resume::ResumeStore;
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{DownloadRequest, DownloadSession, DownloadSummary, SessionConfig, SessionHandle};
use voltget_testserver::ftp::{FtpBehaviour, FtpSilence, FtpTls, TestFtp};
use voltget_testserver::Behaviour;

const MIB: usize = 1024 * 1024;

fn link() -> Vec<Arc<NetInterface>> {
    vec![Arc::new(NetInterface {
        id: InterfaceId::new(1055),
        ipv6_if_index: 1055,
        name: "OnlyLink".into(),
        description: "synthetic test adapter".into(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec!["127.0.0.1".parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    })]
}

struct Out(PathBuf);

impl Drop for Out {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        for p in ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn out(tag: &str) -> Out {
    Out(std::env::temp_dir().join(format!("voltget-ftp-split-{tag}-{}.bin", std::process::id())))
}

fn cfg(boost: BoostMode) -> SessionConfig {
    SessionConfig { boost, telemetry_interval: Duration::from_millis(50), checkpoint_interval: Duration::from_millis(250), ..SessionConfig::default() }
}

fn url(ftp: &TestFtp, scheme: &str) -> String {
    ftp.url(scheme, "/f.bin", None).replace("localhost", "127.0.0.1")
}

async fn fetch(url: &str, out: &Out, boost: BoostMode) -> voltget_core::Result<DownloadSummary> {
    DownloadSession::prepare(DownloadRequest::new(url, &out.0).unwrap(), cfg(boost), link()).await?.run(|_| {}).await
}

fn serving(len: usize, bps: u64) -> (bytes::Bytes, FtpBehaviour) {
    let body = Behaviour::pseudo_random(len);
    let mut b = FtpBehaviour::serving("/f.bin", body.clone());
    b.throttle_bps = Some(bps);
    (body, b)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_large_file_is_fetched_over_four_sessions_at_once() {
    let (body, b) = serving(24 * MIB + 3, 8_000_000);
    let ftp = TestFtp::start_on("127.0.0.1".parse().unwrap(), b).await.unwrap();
    let o = out("four");
    let s = fetch(&url(&ftp, "ftp"), &o, BoostMode::Auto).await.expect("completes");
    assert!(std::fs::read(&o.0).unwrap() == body.as_ref(), "exact file");
    assert_eq!(ftp.stats.data_connections.load(Ordering::Relaxed), 4);
    assert_eq!(ftp.stats.peak_sessions.load(Ordering::Relaxed), 4, "four logins at once");
    let mut rest = ftp.stats.rest_offsets.lock().unwrap().clone();
    rest.sort();
    assert_eq!(rest.len(), 3, "the first segment needs no REST: {rest:?}");
    assert_eq!(s.boost.peak_connections, 4);
    // A session reads its segment and closes: what the server had already
    // put in the connection's buffers past the segment's end is all that is
    // sent twice, and never written.
    let over = ftp.stats.bytes_sent.load(Ordering::Relaxed) - body.len() as u64;
    println!("sent past segment ends: {over} bytes");
    assert!(over <= 3 * 512 * 1024, "{over} bytes sent past segment ends");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn four_sessions_are_at_least_three_times_one_on_a_per_session_cap() {
    // 2 MB/s a session: one session needs about 6.3 s for 12 MiB.
    let (body, b) = serving(12 * MIB, 2_000_000);
    let ftp = TestFtp::start_on("127.0.0.1".parse().unwrap(), b).await.unwrap();
    let o1 = out("one");
    let t = Instant::now();
    fetch(&url(&ftp, "ftp"), &o1, BoostMode::SingleConnection).await.expect("one session");
    let one = t.elapsed();
    assert_eq!(ftp.stats.data_connections.load(Ordering::Relaxed), 1, "Single Connection stays one session");
    let o4 = out("split");
    let t = Instant::now();
    fetch(&url(&ftp, "ftp"), &o4, BoostMode::Auto).await.expect("four sessions");
    let four = t.elapsed();
    assert!(std::fs::read(&o4.0).unwrap() == body.as_ref(), "exact file");
    let ratio = one.as_secs_f64() / four.as_secs_f64();
    println!("one session {one:?}, four sessions {four:?}: {ratio:.2}x");
    assert!(ratio >= 3.0, "four sessions only {ratio:.2}x one");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_server_that_takes_one_session_is_given_one() {
    let (body, mut b) = serving(10 * MIB, 40_000_000);
    b.max_sessions = Some(1);
    let ftp = TestFtp::start_on("127.0.0.1".parse().unwrap(), b).await.unwrap();
    let o = out("capped");
    fetch(&url(&ftp, "ftp"), &o, BoostMode::Auto).await.expect("completes on the one session it may have");
    assert!(std::fs::read(&o.0).unwrap() == body.as_ref(), "exact file");
    assert_eq!(ftp.stats.peak_sessions.load(Ordering::Relaxed), 1);
    assert!(ftp.stats.refused_sessions.load(Ordering::Relaxed) >= 1, "the others were refused (421)");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cut_session_resumes_its_own_segment() {
    let (body, mut b) = serving(16 * MIB, 20_000_000);
    b.drop_first_after = Some(MIB as u64);
    let ftp = TestFtp::start_on("127.0.0.1".parse().unwrap(), b).await.unwrap();
    let o = out("cut");
    fetch(&url(&ftp, "ftp"), &o, BoostMode::Auto).await.expect("completes");
    assert!(std::fs::read(&o.0).unwrap() == body.as_ref(), "exact file");
    assert!(ftp.stats.data_connections.load(Ordering::Relaxed) >= 5, "the cut segment was fetched again from where it stopped");
    // Bytes fetched twice are at most what the cut session had not synced.
    let over = ftp.stats.bytes_sent.load(Ordering::Relaxed) - body.len() as u64;
    assert!(over <= MIB as u64 + 64 * 1024, "{over} bytes fetched twice");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_paused_split_download_resumes_every_segment() {
    let (body, b) = serving(16 * MIB, 1_000_000);
    let ftp = TestFtp::start_on("127.0.0.1".parse().unwrap(), b).await.unwrap();
    let o = out("pause");
    let session = DownloadSession::prepare(DownloadRequest::new(url(&ftp, "ftp"), &o.0).unwrap(), cfg(BoostMode::Auto), link()).await.unwrap();
    let handle = session.handle();
    let run = tokio::spawn(session.run(|_| {}));
    tokio::time::sleep(Duration::from_millis(1500)).await;
    handle.cancel();
    let first = run.await.unwrap();
    assert!(matches!(first, Err(voltget_core::Error::Cancelled)), "{:?}", first.map(|s| s.total_bytes));
    let sent_first = ftp.stats.bytes_sent.load(Ordering::Relaxed);
    let again = DownloadSession::prepare(DownloadRequest::new(url(&ftp, "ftp"), &o.0).unwrap(), cfg(BoostMode::Auto), link()).await.unwrap();
    let restored = again.restored_bytes();
    assert!(restored > 0, "the segments' synced bytes are kept");
    again.run(|_| {}).await.expect("completes");
    assert!(std::fs::read(&o.0).unwrap() == body.as_ref(), "exact file");
    let fetched = ftp.stats.bytes_sent.load(Ordering::Relaxed) - sent_first;
    println!("first run sent {sent_first}, kept {restored}, second run fetched {fetched} of {}", body.len());
    assert!(fetched <= body.len() as u64 - restored + 4 * 512 * 1024, "only what was not kept is fetched again");
}

/// One FTP attempt with `config`, stopped after `after`: by `stop` on its
/// handle, or, with none, as a crash of VoltGet (the run dropped, nothing
/// more recorded). With `sent`, not before the server has sent that many
/// bytes either: its rate follows the machine's timer (it sleeps once per
/// 16 KiB chunk, and on Windows' 15.6 ms tick that is half the rate it is
/// set to), so what a fixed time finds on disk is the machine's, not
/// VoltGet's. Returns how it ended (`None` for a crash), the connections it
/// opened, and what a new attempt restores from the manifest.
async fn stopped_after(len: usize, bps: u64, tag: &str, config: SessionConfig, after: Duration, sent: u64, stop: Option<fn(&SessionHandle)>) -> (Option<voltget_core::Result<DownloadSummary>>, u64, u64) {
    let (_, b) = serving(len, bps);
    let ftp = TestFtp::start_on("127.0.0.1".parse().unwrap(), b).await.unwrap();
    let o = out(tag);
    let session = DownloadSession::prepare(DownloadRequest::new(url(&ftp, "ftp"), &o.0).unwrap(), config.clone(), link()).await.unwrap();
    let handle = session.handle();
    let began = Instant::now();
    let run = tokio::spawn(session.run(|_| {}));
    tokio::time::sleep(after).await;
    while ftp.stats.bytes_sent.load(Ordering::Relaxed) < sent {
        // Well inside the callers' 10 s checkpoint interval.
        assert!(began.elapsed() < Duration::from_secs(8), "{tag}: the server sent only {} of {sent} in 8 s", ftp.stats.bytes_sent.load(Ordering::Relaxed));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let ended = match stop {
        Some(stop) => {
            stop(&handle);
            Some(tokio::time::timeout(Duration::from_secs(20), run).await.expect("the run stopped").unwrap())
        }
        None => {
            run.abort();
            let _ = run.await;
            None
        }
    };
    let sessions = ftp.stats.data_connections.load(Ordering::Relaxed);
    let again = DownloadSession::prepare(DownloadRequest::new(url(&ftp, "ftp"), &o.0).unwrap(), config, link()).await.unwrap();
    (ended, sessions, again.restored_bytes())
}

/// RC2 issue 11 review: FTP on one session and on several takes the flush
/// budget's checkpoints too, not only the interval's. Before any sync is
/// measured that is the probe's bytes (1 MiB here; a sync of less than a
/// sample measures nothing, so every 1 MiB), counted over the whole file on
/// several sessions. A crash long before the 10 s interval then restores
/// what those checkpoints claimed; with the budget off, nothing. The crash
/// comes once the server has sent enough for 1 MiB to be claimed whichever
/// session took the checkpoints (each claims its own bytes): half of each
/// file, so no segment has ended and claimed its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_flush_budget_checkpoints_ftp_on_one_session_and_on_several() {
    let budget = |on: bool| SessionConfig {
        checkpoint_interval: Duration::from_secs(10),
        checkpoint_probe_bytes: MIB as u64,
        checkpoint_flush_budget: if on { Duration::from_millis(1500) } else { Duration::ZERO },
        ..cfg(BoostMode::Auto)
    };
    // 4 MiB is one session (below the split), 16 MiB four.
    for (len, bps, sessions, tag) in [(4 * MIB, 2_000_000, 1, "budget-one"), (16 * MIB, 1_000_000, 4, "budget-four")] {
        let (after, sent) = (Duration::from_millis(1500), len as u64 / 2);
        let (_, opened, restored) = stopped_after(len, bps, tag, budget(true), after, sent, None).await;
        println!("{tag}: {opened} sessions, a crash after {after:?} and {sent} bytes sent restores {restored}");
        assert_eq!(opened, sessions, "{tag}: sessions");
        assert!(restored >= MIB as u64, "{tag}: the crash restored {restored}: no checkpoint before the interval");
        let (_, _, restored) = stopped_after(len, bps, &format!("{tag}-off"), budget(false), after, sent, None).await;
        assert_eq!(restored, 0, "{tag}: with the budget off a checkpoint was taken before the interval");
    }
}

/// RC2 issue 11 review: a cancel whose files are deleted next
/// (`SessionHandle::cancel_discard`) claims nothing more on FTP either, on
/// one session or on several: the manifest is as the last periodic
/// checkpoint left it (none here: the budget off, the interval 10 s). A
/// plain cancel (a Pause) still takes its final checkpoint, and the next
/// attempt restores what it claimed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_that_discards_claims_nothing_on_ftp() {
    let config = SessionConfig { checkpoint_interval: Duration::from_secs(10), checkpoint_flush_budget: Duration::ZERO, ..cfg(BoostMode::Auto) };
    let after = Duration::from_millis(1000);
    for (len, bps, tag) in [(4 * MIB, 2_000_000, "discard-one"), (16 * MIB, 1_000_000, "discard-four")] {
        let (ended, _, restored) = stopped_after(len, bps, tag, config.clone(), after, 0, Some(SessionHandle::cancel_discard)).await;
        assert!(matches!(ended, Some(Err(voltget_core::Error::Cancelled))), "{tag}: {:?}", ended.map(|r| r.map(|s| s.total_bytes)));
        assert_eq!(restored, 0, "{tag}: the discarding cancel claimed {restored} bytes");
        let (ended, _, restored) = stopped_after(len, bps, &format!("{tag}-kept"), config.clone(), after, 0, Some(SessionHandle::cancel)).await;
        assert!(matches!(ended, Some(Err(voltget_core::Error::Cancelled))), "{tag}: {:?}", ended.map(|r| r.map(|s| s.total_bytes)));
        println!("{tag}: a plain cancel after {after:?} keeps {restored}");
        // About a second's transfer, less the login and the ramp: on one
        // session at 2 MB/s, 0.97 MiB was seen.
        assert!(restored >= 256 * 1024, "{tag}: the plain cancel kept only {restored}");
    }
}

/// A-08: stops a download while `waiting` of its connections wait on a
/// server that answered its probe and then fell silent at `at`. The stop ends
/// the run at once, not at the time limit of the wait (the product's 60 s).
/// Returns what a new attempt restores, the server answering again.
async fn stopped_in_silence(ftp: &TestFtp, u: &str, o: &Out, at: FtpSilence, waiting: u64, stop: fn(&SessionHandle)) -> u64 {
    // Nothing is claimed but by the stop's own checkpoint.
    let config = SessionConfig { checkpoint_interval: Duration::from_secs(10), checkpoint_flush_budget: Duration::ZERO, ..cfg(BoostMode::Auto) };
    let prepare = || DownloadSession::prepare(DownloadRequest::new(u, &o.0).unwrap(), config.clone(), link());
    let session = prepare().await.unwrap();
    let handle = session.handle();
    ftp.set(|b| b.silent_at = Some(at));
    let run = tokio::spawn(session.run(|_| {}));
    let began = Instant::now();
    while ftp.stats.silences.load(Ordering::Relaxed) < waiting {
        assert!(began.elapsed() < Duration::from_secs(10), "{at:?}: {} of {waiting} connections met the silence", ftp.stats.silences.load(Ordering::Relaxed));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // What was sent before the silence is read by then.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let asked = Instant::now();
    stop(&handle);
    let ended = tokio::time::timeout(Duration::from_secs(10), run).await.unwrap_or_else(|_| panic!("{at:?}: still waiting on the server 10 s after the stop")).unwrap();
    let took = asked.elapsed();
    assert!(matches!(ended, Err(voltget_core::Error::Cancelled)), "{at:?}: {:?}", ended.map(|s| s.total_bytes));
    assert!(took < Duration::from_secs(2), "{at:?}: the stop took {took:?}");
    ftp.set(|b| b.silent_at = None);
    prepare().await.unwrap().restored_bytes()
}

/// A-08: a Pause ends every wait on a server that stopped answering, on one
/// session and on several. Only the reading of the file looked at it: a
/// greeting, a login or a reply was waited for to its time limit first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_ends_every_wait_on_a_silent_server() {
    // 1 MiB is one session, 16 MiB four; only one session waits for the 226.
    for (at, len, waiting, tag) in [
        (FtpSilence::Greeting, MIB, 1, "greeting-one"),
        (FtpSilence::Greeting, 16 * MIB, 4, "greeting-four"),
        (FtpSilence::Retrieve, MIB, 1, "retrieve-one"),
        (FtpSilence::Retrieve, 16 * MIB, 4, "retrieve-four"),
        (FtpSilence::Completion, MIB, 1, "completion-one"),
    ] {
        let (body, mut b) = serving(len, 1);
        b.throttle_bps = None;
        let ftp = TestFtp::start_on("127.0.0.1".parse().unwrap(), b).await.unwrap();
        let (o, u) = (out(tag), url(&ftp, "ftp"));
        let restored = stopped_in_silence(&ftp, &u, &o, at, waiting, SessionHandle::cancel).await;
        assert_eq!(restored > 0, at == FtpSilence::Completion, "{tag}: the pause kept {restored} bytes");
        fetch(&u, &o, BoostMode::Auto).await.expect(tag);
        assert!(std::fs::read(&o.0).unwrap() == body.as_ref(), "{tag}: exact file");
    }
    // A cancel whose files are deleted next still claims nothing.
    let (_, mut b) = serving(MIB, 1);
    b.throttle_bps = None;
    let ftp = TestFtp::start_on("127.0.0.1".parse().unwrap(), b).await.unwrap();
    let restored = stopped_in_silence(&ftp, &url(&ftp, "ftp"), &out("completion-discard"), FtpSilence::Completion, 1, SessionHandle::cancel_discard).await;
    assert_eq!(restored, 0, "the discarding cancel claimed {restored} bytes");
}

/// A-08: a TLS handshake that is never answered ends at the time limit of a
/// reply, for a server found silent at the start (its probe), explicit and
/// implicit. It had no limit: the download waited for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_control_handshake_never_answered_ends_in_an_error() {
    for (scheme, tls, at) in [("ftpes", FtpTls::Explicit, FtpSilence::ControlTls), ("ftps", FtpTls::Implicit, FtpSilence::Greeting)] {
        let (_, mut b) = serving(MIB, 1);
        b.tls = tls;
        b.silent_at = Some(at);
        let ftp = TestFtp::start_on("127.0.0.1".parse().unwrap(), b).await.unwrap();
        let o = out(&format!("{scheme}-probe"));
        let mut config = cfg(BoostMode::Auto);
        config.client.request_timeout = Duration::from_millis(1500);
        let prepared = DownloadSession::prepare(DownloadRequest::new(url(&ftp, scheme), &o.0).unwrap(), config, link());
        let ended = tokio::time::timeout(Duration::from_secs(10), prepared).await.unwrap_or_else(|_| panic!("{scheme}: the handshake is still waited for after 10 s"));
        assert!(matches!(ended, Err(voltget_core::Error::Timeout(_))), "{scheme}: {:?}", ended.map(|_| ()));
        assert_eq!(ftp.stats.silences.load(Ordering::Relaxed), 1, "{scheme}: it was the handshake that ended");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_small_file_stays_one_session() {
    let (body, b) = serving(4 * MIB, 40_000_000);
    let ftp = TestFtp::start_on("127.0.0.1".parse().unwrap(), b).await.unwrap();
    let o = out("small");
    fetch(&url(&ftp, "ftp"), &o, BoostMode::Auto).await.expect("completes");
    assert!(std::fs::read(&o.0).unwrap() == body.as_ref());
    assert_eq!(ftp.stats.data_connections.load(Ordering::Relaxed), 1, "below the split threshold");
}

#[cfg(feature = "test-trust-roots")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tls_protects_every_session() {
    let (body, mut b) = serving(12 * MIB, 40_000_000);
    b.tls = voltget_testserver::ftp::FtpTls::Explicit;
    b.login = Some(("bob".into(), "split-secret".into()));
    let ftp = TestFtp::start(b).await.unwrap();
    voltget_core::net::tls::test_roots::add_der(ftp.cert_der());
    let o = out("tls");
    let u = ftp.url("ftpes", "/f.bin", Some(("bob", "split-secret")));
    fetch(&u, &o, BoostMode::Auto).await.expect("completes over TLS");
    assert!(std::fs::read(&o.0).unwrap() == body.as_ref());
    assert!(ftp.stats.data_connections.load(Ordering::Relaxed) >= 2, "split");
    assert!(ftp.stats.data_tls.load(Ordering::Relaxed));
    assert!(!ftp.stats.password_in_clear.load(Ordering::Relaxed), "no session sent the password in the clear");
}

/// A-08: a server that stops answering TLS handshakes while the download
/// runs, on the control connection or on the data connection: a Pause ends
/// the wait at once, on one session and on several, and without a Pause it
/// ends at the time limit of a reply.
#[cfg(feature = "test-trust-roots")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_handshake_never_answered_ends_with_a_stop_or_at_the_time_limit() {
    for (scheme, tls, at) in [
        ("ftpes", FtpTls::Explicit, FtpSilence::ControlTls),
        ("ftps", FtpTls::Implicit, FtpSilence::Greeting),
        ("ftpes", FtpTls::Explicit, FtpSilence::DataTls),
        ("ftps", FtpTls::Implicit, FtpSilence::DataTls),
    ] {
        for (len, waiting) in [(MIB, 1), (16 * MIB, 4)] {
            let (_, mut b) = serving(len, 1);
            b.throttle_bps = None;
            b.tls = tls;
            let ftp = TestFtp::start(b).await.unwrap();
            voltget_core::net::tls::test_roots::add_der(ftp.cert_der());
            let (o, u) = (out(&format!("{scheme}-{at:?}-{waiting}")), ftp.url(scheme, "/f.bin", None));
            let restored = stopped_in_silence(&ftp, &u, &o, at, waiting, SessionHandle::cancel).await;
            assert_eq!(restored, 0, "{scheme} {at:?}: no byte of the file had come");
        }
        let (_, mut b) = serving(MIB, 1);
        b.throttle_bps = None;
        b.tls = tls;
        let ftp = TestFtp::start(b).await.unwrap();
        voltget_core::net::tls::test_roots::add_der(ftp.cert_der());
        let (o, u) = (out(&format!("{scheme}-{at:?}-limit")), ftp.url(scheme, "/f.bin", None));
        let mut config = cfg(BoostMode::Auto);
        config.client.request_timeout = Duration::from_millis(1500);
        let session = DownloadSession::prepare(DownloadRequest::new(&u, &o.0).unwrap(), config, link()).await.unwrap();
        ftp.set(|b| b.silent_at = Some(at));
        let ended = tokio::time::timeout(Duration::from_secs(10), session.run(|_| {})).await.unwrap_or_else(|_| panic!("{scheme} {at:?}: the handshake is still waited for after 10 s"));
        assert!(matches!(ended, Err(voltget_core::Error::Timeout(_))), "{scheme} {at:?}: {:?}", ended.map(|s| s.total_bytes));
        assert_eq!(ftp.stats.silences.load(Ordering::Relaxed), 1, "{scheme} {at:?}: it was the handshake that ended");
    }
}

/// RC2 issue 11 review: a single-session download whose data connection
/// fails part way records what it read before the failure, so the retry
/// resumes from there and not from the last periodic checkpoint, up to
/// 10 s back by the product's cadence (FTP has no written journal). A TLS
/// data connection cut without its close_notify is such a failure; a clean
/// close ends at EOF, which always recorded it.
#[cfg(feature = "test-trust-roots")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_data_connection_keeps_what_it_read() {
    const CUT: u64 = MIB as u64;
    // Below the split threshold: one session.
    let (body, mut b) = serving(4 * MIB, 40_000_000);
    b.tls = voltget_testserver::ftp::FtpTls::Explicit;
    b.login = Some(("bob".into(), "cut-secret".into()));
    b.drop_first_after = Some(CUT);
    let ftp = TestFtp::start(b).await.unwrap();
    voltget_core::net::tls::test_roots::add_der(ftp.cert_der());
    let o = out("tlscut");
    let u = ftp.url("ftpes", "/f.bin", Some(("bob", "cut-secret")));
    // The product's checkpoint: none falls due in the 25 ms the cut takes.
    let config = SessionConfig { telemetry_interval: Duration::from_millis(50), ..SessionConfig::default() };
    assert_eq!(config.checkpoint_interval, Duration::from_secs(10));
    let attempt = |config: SessionConfig| {
        let u = u.clone();
        let path = o.0.clone();
        async move { DownloadSession::prepare(DownloadRequest::new(&u, &path).unwrap(), config, link()).await.unwrap() }
    };
    let first = attempt(config.clone()).await.run(|_| {}).await;
    assert!(first.is_err(), "the cut attempt ended: {:?}", first.map(|s| s.total_bytes));
    assert_eq!(ftp.stats.data_connections.load(Ordering::Relaxed), 1, "one session");
    let again = attempt(config.clone()).await;
    let restored = again.restored_bytes();
    println!("cut after {CUT} bytes sent: the retry restores {restored}");
    // What the server sent before the cut, less what TLS had not yet put
    // on the wire when the connection went.
    assert!(restored >= CUT / 2 && restored <= CUT, "restored {restored} of the {CUT} read before the cut");
    again.run(|_| {}).await.expect("the resumed download");
    assert!(std::fs::read(&o.0).unwrap() == body.as_ref(), "exact file");
    assert!(ftp.stats.rest_offsets.lock().unwrap().contains(&restored), "resumed with REST at {restored}");
}

/// F03: FTP's own finish, on one session and on several, leaves the receipt a
/// caller asked for, and the next start adopts the file from it without
/// logging in again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kept_receipt_adopts_a_finished_ftp_file() {
    for (tag, len) in [("receipt-one", 300_000), ("receipt-four", 24 * MIB + 3)] {
        let (body, b) = serving(len, 200_000_000);
        let ftp = TestFtp::start_on("127.0.0.1".parse().unwrap(), b).await.unwrap();
        let o = out(tag);
        let kept = || {
            let mut r = DownloadRequest::new(&url(&ftp, "ftp"), &o.0).unwrap();
            r.keep_receipt = true;
            r
        };
        let first = DownloadSession::prepare(kept(), cfg(BoostMode::Auto), link()).await.unwrap().run(|_| {}).await.expect("completes");
        assert_eq!(first.destination, o.0, "{tag}");
        let store = ResumeStore::for_destination(&o.0);
        let m = store.load().await.unwrap().unwrap_or_else(|| panic!("{tag}: no receipt"));
        assert!(m.published.is_some_and(|p| p.is(&o.0)), "{tag}: the receipt names the file");
        let asked = ftp.stats.data_connections.load(Ordering::Relaxed);
        let again = DownloadSession::prepare(kept(), cfg(BoostMode::Auto), link()).await.unwrap().run(|_| {}).await.expect("adopted");
        assert_eq!((again.destination, again.total_bytes), (o.0.clone(), body.len() as u64), "{tag}");
        assert_eq!(ftp.stats.data_connections.load(Ordering::Relaxed), asked, "{tag}: fetched again");
        assert!(!voltget_core::naming::numbered(&o.0, 1).exists(), "{tag}: a second copy was made");
        assert!(std::fs::read(&o.0).unwrap() == body.as_ref(), "{tag}");
    }
}
