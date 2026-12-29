// SPDX-License-Identifier: AGPL-3.0-only
//! What a refusal counts as served (81).
//!
//! An origin that takes three responses at once and refuses a fourth, naming
//! a wait (`max_concurrent`). The opening's burst is refused as a cooldown,
//! the wait is honoured, and the two requests asked again at its end are
//! refused while the origin serves three: the answer about connections, and
//! the ceiling it sets is what the origin was serving then.
//!
//! The two refusals of that re-ask are judged a moment apart. Until 81 the
//! first stayed among the link's open connections after its gate ticket was
//! settled, until its worker got round to letting its connection go; the
//! second, judged in between, counted it as served. Under load (one run in
//! four to twelve of `acceleration::an_origin_that_refused_is_not_asked_for_
//! more_again`, c19 as well as the integration) the ceiling was set, and
//! remembered, at four: the next requests asked for four, and the next
//! download started at four. `test_hooks::set_linger_after_refusal` holds
//! every refused request's worker 200 ms between the two, which the busy
//! machine only sometimes did, so the old count meets it every time.
#![cfg(feature = "test-session-hooks")]

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::scheduler::boost::BoostMode;
use voltget_core::session::{test_hooks, ConnectionPermits, DownloadRequest, DownloadSession, SessionConfig};
use voltget_testserver::{Behaviour, TestOrigin};

const MIB: u64 = 1024 * 1024;
const LINK: u32 = 981;
const TAKES: usize = 3;

fn iface() -> Arc<NetInterface> {
    Arc::new(NetInterface {
        id: InterfaceId::new(LINK),
        ipv6_if_index: LINK,
        name: "CountEthernet".to_string(),
        description: "synthetic test adapter".to_string(),
        kind: InterfaceKind::Ethernet,
        oper_state: OperState::Up,
        ipv4: vec!["127.0.0.1".parse().unwrap()],
        ipv6: vec![],
        has_gateway: true,
        link_speed_bps: Some(1_000_000_000),
        mtu: Some(1500),
        metered_hint: MeteredHint::Unmetered,
    })
}

struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(voltget_core::partial::part_path(&self.0));
        for p in voltget_core::resume::ResumeStore::for_destination(&self.0).written_paths() {
            let _ = std::fs::remove_file(p);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_refused_beside_another_refusal_is_not_counted_as_served() {
    test_hooks::set_linger_after_refusal(Duration::from_millis(200));
    // The acceleration test's origin: a 24 MiB file at 2 MiB/s a response.
    let mut b = Behaviour::serving(Behaviour::pseudo_random((24 * MIB) as usize));
    b.throttle_bps = Some(2 * MIB);
    b.max_concurrent = Some(TAKES);
    b.retry_after_secs = Some(1);
    let origin = TestOrigin::start(b).await.unwrap();
    let out = TempFile(std::env::temp_dir().join(format!("voltget-refusal-count-{}.bin", std::process::id())));
    let mut cfg = SessionConfig { boost: BoostMode::Auto, ..SessionConfig::default() };
    cfg.permits = ConnectionPermits::new(cfg.limits);
    let req = DownloadRequest::new(origin.file_url(), &out.0).unwrap();
    let summary = DownloadSession::prepare(req, cfg, vec![iface()]).await.unwrap().run(|_| {}).await.expect("the download");
    assert!(std::fs::read(&out.0).unwrap() == origin.body().as_ref(), "not the origin's bytes");

    let boost = &summary.boost;
    let learned = boost.learned.get(&InterfaceId::new(LINK)).copied();
    let refused = origin.stats().throttled_responses.load(Ordering::Relaxed);
    println!("conn refusals {}, cooldown {}, refused at the origin {refused}, learned {learned:?}", boost.conn_refusals, boost.cooldown_refusals);
    assert!(boost.conn_refusals >= 1, "the scenario needs a refusal about connections: {learned:?}");
    let ceiling = learned.and_then(|l| l.refused_above).expect("a connection refusal sets a ceiling");
    assert!(ceiling <= TAKES, "held, and remembered, at {ceiling}: above the {TAKES} the origin was serving");
    // The opening's two, and the two asked again when the wait ended; none
    // after, under a ceiling of three.
    assert!(refused <= 4, "{refused} refused: asked above the ceiling after the answer");
}
