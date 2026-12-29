// SPDX-License-Identifier: AGPL-3.0-only
//! A file fetch that ends in an error has written what it was given before it
//! returns. `tokio::fs::File` finishes a write on a thread of its own, and a
//! file dropped with one under way went on growing after the error: the
//! updater, which resumes from the file's length, saw 96 KiB and then resumed
//! from 100 KiB (Linux run r19, `an_interrupted_package_download_resumes_over_https`).
//!
//! This guards the property; it does not show the old fault on a fast disk.
//! There the last write is done long before the cut reaches the reader: 3 of 3
//! passed on the old code on Windows. The race needs a write still under way
//! when the error arrives, as on the slow Linux test machine, where the
//! updater's test showed it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_core::limiter::RateLimits;
use voltget_core::net::context::{LocalDestinations, RequestContext};
use voltget_core::net::fetch::{fetch_to_file_observed, fetch_to_file_resumable, FetchLimits};
use voltget_core::net::InterfaceClient;
use voltget_testserver::{scratch, Behaviour, TestOrigin};

fn client() -> InterfaceClient {
    let link = Arc::new(NetInterface {
        id: InterfaceId::new(1004),
        ipv6_if_index: 1004,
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
    });
    InterfaceClient::new(link, voltget_core::net::tls::client_config().unwrap(), Default::default(), Arc::new(AtomicU64::new(0)))
}

/// Cut after `cut` bytes, many times: each time the file holds, the moment
/// the error is back, every byte the fetch said it wrote, and it does not
/// grow afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cut_fetch_has_written_its_bytes_when_it_returns() {
    let cut = 100 * 1024;
    let mut b = Behaviour::serving(Behaviour::pseudo_random(512 * 1024));
    b.fail_after_bytes = Some(cut);
    let origin = TestOrigin::start(b).await.unwrap();
    let url = origin.file_url();
    let mut ctx = RequestContext::for_url(&url).unwrap();
    ctx.local_destinations = LocalDestinations::Allow;
    let limits = FetchLimits { max_bytes: 1 << 20, idle: Duration::from_secs(10) };
    let (c, none) = (client(), RateLimits::none());
    let dir = std::env::temp_dir().join(format!("voltget-fetch-to-file-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let uri = url.parse().unwrap();
    for i in 0..40 {
        let path = dir.join(format!("{i}.part"));
        let seen = AtomicU64::new(0);
        let observe = |n: u64| seen.store(n, Ordering::Relaxed);
        let got = if i % 2 == 0 {
            fetch_to_file_resumable(&c, &ctx, &uri, None, limits, &path, &none, &|_, _| {}, &observe).await.map(drop)
        } else {
            fetch_to_file_observed(&c, &ctx, &uri, None, limits, &path, &none, &observe).await.map(drop)
        };
        assert!(got.is_err(), "{i}: the server cut it");
        let said = seen.load(Ordering::Relaxed);
        let now = std::fs::metadata(&path).unwrap().len();
        tokio::time::sleep(Duration::from_millis(30)).await;
        let later = std::fs::metadata(&path).unwrap().len();
        assert!(said > 0, "{i}: something was written before the cut");
        assert_eq!((now, later), (said, said), "{i}: the file held {now} bytes when the error came back, {later} a moment later; {said} were written");
    }
    scratch::remove_dir(&dir);
}
