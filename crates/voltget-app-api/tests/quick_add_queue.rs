// SPDX-License-Identifier: AGPL-3.0-only
//! Smart Quick Add and the queue rules (GUI-005, owner-approved wording): a
//! Quick Add download sends no queue, so a rule that targets queue X puts it
//! in X; with no matching rule it gets the automatic choice (Main); a queue
//! the user chose under Show Details is kept, whatever a rule says.

use std::path::PathBuf;
use std::time::Duration;

use voltget_app_api::queues::QueueId;
use voltget_app_api::rules::{Action, Condition, RuleInput};
use voltget_app_api::{CoreConfig, CreateDownloadRequest, DownloadId, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};

fn adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(977),
        ipv6_if_index: 977,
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

async fn start(tag: &str) -> (VoltGetCore, PathBuf) {
    let dir = std::env::temp_dir().join(format!("voltget-quickq-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
    cfg.interfaces = InterfaceSource::Fixed(vec![adapter()]);
    cfg.progress_interval = Duration::from_millis(50);
    cfg.schedule_ticks = false;
    tokio::fs::create_dir_all(&cfg.default_download_dir).await.unwrap();
    (VoltGetCore::start(cfg).await.unwrap(), dir)
}

/// What Quick Add's Download Later sends: the link and its name, no queue.
async fn quick_add(core: &VoltGetCore, name: &str, queue: Option<QueueId>) -> DownloadId {
    let mut req = CreateDownloadRequest::new(format!("https://files.example/{name}"), "");
    req.file_name = Some(name.into());
    req.queue = queue;
    req.start_immediately = false;
    core.create_download(req).await.unwrap()
}

async fn queue_of(core: &VoltGetCore, id: DownloadId) -> QueueId {
    core.get_download(id).await.unwrap().summary.queue_id
}

#[tokio::test]
async fn a_rule_puts_a_quick_add_download_in_its_queue_and_the_users_choice_is_kept() {
    let (core, dir) = start("rule").await;
    let night = core.create_queue("Night", 1).await.unwrap();
    core.add_rule(RuleInput {
        name: "ISOs at night".into(),
        enabled: true,
        priority: 1,
        match_all: true,
        conditions: vec![Condition::Extension { values: vec!["iso".into()] }],
        actions: vec![Action::SetQueue { value: night }],
        stop: false,
    })
    .await
    .unwrap();

    // Quick Add sends no queue: the rule decides, with no step of its own.
    let iso = quick_add(&core, "distro.iso", None).await;
    assert_eq!(queue_of(&core, iso).await, night, "the rule's queue");
    // No rule matches: the automatic choice.
    let zip = quick_add(&core, "photos.zip", None).await;
    assert_eq!(queue_of(&core, zip).await, QueueId::MAIN, "the automatic choice");
    // Chosen under Show Details: the user's queue, whatever the rule says.
    let chosen = quick_add(&core, "other.iso", Some(QueueId::MAIN)).await;
    assert_eq!(queue_of(&core, chosen).await, QueueId::MAIN, "the user's choice is kept");

    core.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}
