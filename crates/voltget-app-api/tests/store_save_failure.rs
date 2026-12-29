// SPDX-License-Identifier: AGPL-3.0-only
//! A job store that stops being written says so.
//!
//! Most callers drop a failed save, so without a log line a store that has
//! stopped being written is silent until the next start finds the downloads
//! gone. This is its own test binary, with one test and a global subscriber:
//! a thread-local one in a binary whose other tests reach the same log line
//! on other threads loses the event to tracing's per-call-site cache.

use std::sync::{Arc, Mutex};

use tracing_subscriber::prelude::*;
use voltget_app_api::{CoreApiError, CoreConfig, CreateDownloadRequest, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

/// What the layer below saw: level, message and fields as text.
#[derive(Debug, Clone)]
struct Seen {
    level: tracing::Level,
    message: String,
    fields: String,
}

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<Seen>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Capture {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Fields<'a>(&'a mut String, &'a mut String);
        impl tracing::field::Visit for Fields<'_> {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    *self.0 = format!("{value:?}");
                } else {
                    self.1.push_str(&format!("{}={value:?} ", field.name()));
                }
            }
        }
        let (mut message, mut fields) = (String::new(), String::new());
        event.record(&mut Fields(&mut message, &mut fields));
        self.0.lock().unwrap().push(Seen { level: *event.metadata().level(), message, fields });
    }
}

impl Capture {
    fn store_warnings(&self) -> Vec<Seen> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .filter(|s| s.level == tracing::Level::WARN && s.message.contains("job store could not be saved"))
            .cloned()
            .collect()
    }
}

fn loopback_adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(901),
        ipv6_if_index: 901,
        name: "TestLink".into(),
        description: "synthetic loopback adapter".into(),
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

/// A save that fails is said once, at WARN, with the kind of failure and
/// without the path (a user's profile folder carries their name); once saves
/// work again, the next failure is said again.
#[tokio::test]
async fn a_failed_save_is_logged_once_with_its_kind_and_again_after_it_recovers() {
    let capture = Capture::default();
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(capture.clone())).unwrap();

    let origin = TestOrigin::start(Behaviour::serving(Behaviour::pseudo_random(1024))).await.unwrap();
    let dir = std::env::temp_dir().join(format!("voltget-store-save-failure-{}", std::process::id()));
    voltget_testserver::scratch::remove_dir(&dir);
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
    std::fs::create_dir_all(&cfg.default_download_dir).unwrap();
    let core = VoltGetCore::start(cfg).await.expect("core starts");
    let create = || core.create_download(CreateDownloadRequest { start_immediately: false, ..CreateDownloadRequest::new(origin.file_url(), "") });

    // A folder where the store should be: the temp file is written, and the
    // rename over the store is what fails.
    let store = dir.join("state").join("voltget-jobs.json");
    let _ = std::fs::remove_file(&store);
    std::fs::create_dir(&store).unwrap();
    for _ in 0..2 {
        let err = create().await.unwrap_err();
        assert!(matches!(err, CoreApiError::Store(_)), "{err:?}");
    }
    let warned = capture.store_warnings();
    assert_eq!(warned.len(), 1, "one failure streak, one warning: {warned:?}");
    assert!(warned[0].fields.contains("kind="), "the kind of failure is given: {warned:?}");
    let scratch = dir.to_string_lossy().into_owned();
    assert!(!warned[0].fields.contains(&scratch) && !warned[0].message.contains(&scratch), "no path: {warned:?}");

    // Saving again ends the streak, so the next failure is said again.
    std::fs::remove_dir(&store).unwrap();
    create().await.expect("the store is writable again");
    std::fs::remove_file(&store).unwrap();
    std::fs::create_dir(&store).unwrap();
    assert!(create().await.is_err());
    assert_eq!(capture.store_warnings().len(), 2, "{:?}", capture.store_warnings());

    std::fs::remove_dir(&store).unwrap();
    drop(core);
    voltget_testserver::scratch::remove_dir(&dir);
}
