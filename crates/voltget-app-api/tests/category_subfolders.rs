// SPDX-License-Identifier: AGPL-3.0-only
//! "All in subfolders" (GUI-079) is one Core change saved once: every
//! category's folder and the category-folders switch change together or not
//! at all, in memory and on disk, across a restart, a failed save and a crash
//! mid-write. It moves no files.

use std::path::{Path, PathBuf};
use std::time::Duration;

use voltget_app_api::categories::{CategoryInput, FolderChange};
use voltget_app_api::{CoreApiError, CoreConfig, CreateDownloadRequest, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};
use voltget_testserver::{Behaviour, TestOrigin};

const STORE: &str = "voltget-jobs.json";

fn loopback_adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(979),
        ipv6_if_index: 979,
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

struct Harness {
    core: VoltGetCore,
    dir: PathBuf,
}

impl Harness {
    async fn start(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("voltget-subfolders-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Self::at(dir).await
    }

    async fn at(dir: PathBuf) -> Self {
        let mut cfg = CoreConfig::new(dir.join("state"), dir.join("downloads"));
        cfg.interfaces = InterfaceSource::Fixed(vec![loopback_adapter()]);
        cfg.progress_interval = Duration::from_millis(50);
        cfg.schedule_ticks = false;
        tokio::fs::create_dir_all(&cfg.default_download_dir).await.unwrap();
        Self { core: VoltGetCore::start(cfg).await.unwrap(), dir }
    }

    /// Shut down and start a new Core over the same state.
    async fn restart(self) -> Self {
        self.core.shutdown().await.unwrap();
        let dir = self.dir.clone();
        drop(self.core);
        Self::at(dir).await
    }

    fn store(&self) -> PathBuf {
        self.dir.join("state").join(STORE)
    }

    /// Each category's folder, and the switch.
    async fn folders(&self) -> (Vec<(String, Option<String>)>, bool) {
        let snap = self.core.snapshot().await;
        let mut f: Vec<_> = snap.categories.iter().map(|c| (c.id.clone(), c.folder.clone())).collect();
        f.sort();
        (f, self.core.settings().await.category_folders)
    }

    /// Categories with folders of the user's own (a custom one among them),
    /// category folders off.
    async fn customised(&self) {
        self.core.add_category(CategoryInput { name: "Books".into(), extensions: vec!["epub".into()], folder: Some("Library/Books".into()) }).await.unwrap();
        self.core.update_category("video", CategoryInput { name: "Video".into(), extensions: vec!["mkv".into()], folder: Some("My Films".into()) }).await.unwrap();
        self.core.update_category("documents", CategoryInput { name: "Documents".into(), extensions: vec!["pdf".into()], folder: None }).await.unwrap();
        self.core.set_category_folders(false).await.unwrap();
    }

    /// Each category's own automatic folder.
    async fn automatic(&self) -> Vec<(String, Option<String>)> {
        let mut f: Vec<_> = self.core.snapshot().await.categories.iter().map(|c| (c.id.clone(), c.default_folder.clone())).collect();
        f.sort();
        f
    }
}

/// Opened as a sync tool or a scanner might, refusing to let it be replaced.
// Windows only: Linux has no share modes, so another program holding a
// file open never stops a rename or a move there (Linux port plan, L1).
#[cfg(windows)]
fn lock(path: &Path) -> std::fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    // FILE_SHARE_READ only: no write, no delete, so no rename over it.
    std::fs::OpenOptions::new().read(true).share_mode(0x1).open(path).unwrap()
}

#[tokio::test]
async fn applied_together_said_and_kept_across_a_restart() {
    let h = Harness::start("applied").await;
    h.customised().await;
    let automatic = h.automatic().await;

    let applied = h.core.put_categories_in_subfolders().await.unwrap();
    assert!(!applied.category_folders_were_on);
    assert!(applied.changed.contains(&FolderChange { id: "video".into(), before: Some("My Films".into()), after: Some("Video".into()) }), "{:?}", applied.changed);
    assert!(applied.changed.contains(&FolderChange { id: "documents".into(), before: None, after: Some("Documents".into()) }), "{:?}", applied.changed);
    assert_eq!(h.folders().await, (automatic.clone(), true));

    let books = automatic.iter().find(|(id, _)| id.starts_with("custom-")).cloned().unwrap();
    assert_eq!(books.1.as_deref(), Some("Books"));
    let h = h.restart().await;
    assert_eq!(h.folders().await, (automatic, true), "all of it is what the store says after a restart");
    h.core.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&h.dir);
}

#[cfg(windows)]
#[tokio::test]
async fn a_locked_store_changes_nothing_in_memory_or_on_disk() {
    let h = Harness::start("locked").await;
    h.customised().await;
    let before = h.folders().await;

    let held = lock(&h.store());
    let err = h.core.put_categories_in_subfolders().await.unwrap_err();
    assert!(matches!(err, CoreApiError::Store(_)), "{err:?}");
    assert_eq!(h.folders().await, before, "a failed save left part of the change in memory");
    drop(held);

    let h = h.restart().await;
    assert_eq!(h.folders().await, before, "a failed save left part of the change on disk");
    h.core.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&h.dir);
}

#[tokio::test]
async fn a_store_that_cannot_be_replaced_at_all_changes_nothing_either() {
    let h = Harness::start("folder").await;
    h.customised().await;
    let before = h.folders().await;
    // A folder where the store should be: the temporary file is written and
    // synced, and the rename over the store is what fails.
    let saved = std::fs::read(h.store()).unwrap();
    std::fs::remove_file(h.store()).unwrap();
    std::fs::create_dir(h.store()).unwrap();
    assert!(matches!(h.core.put_categories_in_subfolders().await, Err(CoreApiError::Store(_))));
    assert_eq!(h.folders().await, before);
    std::fs::remove_dir(h.store()).unwrap();
    std::fs::write(h.store(), saved).unwrap();
    // Nothing of the change was left behind for the next start.
    let leftovers: Vec<_> = std::fs::read_dir(h.dir.join("state")).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    let h = h.restart().await;
    assert_eq!(h.folders().await, before);
    h.core.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&h.dir);
}

/// A crash mid-write leaves the new store in its temporary file, never in the
/// store: the next start has the old state, whole, and sweeps the rest away.
#[tokio::test]
async fn a_crash_mid_write_leaves_the_old_state_whole() {
    let h = Harness::start("crash").await;
    h.customised().await;
    let before = h.folders().await;
    let old = std::fs::read(h.store()).unwrap();
    h.core.put_categories_in_subfolders().await.unwrap();
    let new = std::fs::read(h.store()).unwrap();
    assert_ne!(old, new);
    h.core.shutdown().await.unwrap();
    // The moment before the rename: the old store in place, the new one only
    // in a temporary file (as an old one from a crash days ago would be).
    std::fs::write(h.store(), &old).unwrap();
    let tmp = h.dir.join("state").join(format!("{STORE}.4242.7.tmp"));
    std::fs::write(&tmp, &new).unwrap();
    let stale = std::time::SystemTime::now() - Duration::from_secs(3 * 24 * 3600);
    std::fs::File::options().write(true).open(&tmp).unwrap().set_modified(stale).unwrap();
    let dir = h.dir.clone();
    drop(h.core);

    let h = Harness::at(dir).await;
    assert_eq!(h.folders().await, before, "the old state, whole");
    assert!(!tmp.exists(), "the unfinished save is swept away");
    h.core.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&h.dir);
}

/// Downloads already made keep their destinations: only new ones use the new
/// folders.
#[tokio::test]
async fn existing_downloads_are_not_moved() {
    let origin = TestOrigin::start(Behaviour::serving(vec![7u8; 4096])).await.unwrap();
    let h = Harness::start("existing").await;
    h.customised().await;
    let mut req = CreateDownloadRequest::new(format!("{}?film.mkv", origin.file_url()), "");
    req.file_name = Some("film.mkv".into());
    req.start_immediately = false;
    let id = h.core.create_download(req).await.unwrap();
    let before = h.core.get_download(id).await.unwrap().summary.destination;
    h.core.put_categories_in_subfolders().await.unwrap();
    assert_eq!(h.core.get_download(id).await.unwrap().summary.destination, before);
    h.core.shutdown().await.unwrap();
    let _ = std::fs::remove_dir_all(&h.dir);
}
