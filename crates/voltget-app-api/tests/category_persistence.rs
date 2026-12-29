// SPDX-License-Identifier: AGPL-3.0-only
//! The categories are settings the user made: what is saved is what the next
//! start has, built-ins included, and a change that could not be saved is not
//! made at all, in memory or later on disk (GUI-079 follow-up).

use std::path::{Path, PathBuf};
use std::time::Duration;

use voltget_app_api::categories::{Category, CategoryInput, TorrentCategoryPolicy};
use voltget_app_api::{CoreApiError, CoreConfig, CreateDownloadRequest, DownloadId, InterfaceSource, VoltGetCore};
use voltget_core::interfaces::{InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};

const STORE: &str = "voltget-jobs.json";

fn loopback_adapter() -> NetInterface {
    NetInterface {
        id: InterfaceId::new(978),
        ipv6_if_index: 978,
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
        let dir = std::env::temp_dir().join(format!("voltget-catstore-{tag}-{}", std::process::id()));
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

    async fn restart(self) -> Self {
        self.core.shutdown().await.unwrap();
        let dir = self.dir.clone();
        drop(self.core);
        Self::at(dir).await
    }

    async fn finish(self) {
        self.core.shutdown().await.unwrap();
        let _ = std::fs::remove_dir_all(&self.dir);
    }

    fn store(&self) -> PathBuf {
        self.dir.join("state").join(STORE)
    }

    /// Every category, in order, and the category-folders switch.
    async fn categories(&self) -> (Vec<Category>, bool) {
        (self.core.snapshot().await.categories, self.core.settings().await.category_folders)
    }

    /// Built-ins and a custom category changed as the Options window can.
    async fn customised(&self) {
        let c = &self.core;
        c.add_category(CategoryInput { name: "Books".into(), extensions: vec!["epub".into()], folder: Some("Library/Books".into()) }).await.unwrap();
        c.update_category("video", CategoryInput { name: "Films".into(), extensions: vec!["mkv".into(), "mp4".into()], folder: Some("Media/My Films".into()) }).await.unwrap();
        c.update_category("documents", CategoryInput { name: "Documents".into(), extensions: vec!["pdf".into()], folder: None }).await.unwrap();
        c.update_category("other", CategoryInput { name: "Everything else".into(), extensions: vec![], folder: Some("Misc".into()) }).await.unwrap();
        c.set_category_torrent_policy("audio", Some(TorrentCategoryPolicy { download_limit_bps: Some(2 << 20), ..Default::default() }), false).await.unwrap();
        c.set_category_folders(true).await.unwrap();
    }

    /// A download that is not started, named `name`.
    async fn queued(&self, name: &str) -> DownloadId {
        let mut req = CreateDownloadRequest::new(format!("https://example.invalid/{name}"), "");
        req.file_name = Some(name.into());
        req.start_immediately = false;
        self.core.create_download(req).await.unwrap()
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

fn custom_books(cats: &[Category]) -> String {
    cats.iter().find(|c| c.name == "Books").unwrap().id.clone()
}

/// The defect: a built-in's name, extensions and folder were rebuilt from
/// their defaults at every start, so "Video → My Films" lasted until the next
/// one.
#[tokio::test]
async fn built_in_edits_are_kept_across_a_restart() {
    let h = Harness::start("restart").await;
    h.customised().await;
    let before = h.categories().await;
    let video = before.0.iter().find(|c| c.id == "video").unwrap();
    assert_eq!((video.name.as_str(), video.folder.as_deref()), ("Films", Some("Media/My Films")));

    let h = h.restart().await;
    assert_eq!(h.categories().await, before, "the next start has what was saved");
    let h = h.restart().await;
    assert_eq!(h.categories().await, before, "and the one after it");

    // What the user sees it for: a new film goes to their folder.
    let id = h.queued("film.mkv").await;
    let film = h.core.get_download(id).await.unwrap().summary;
    assert_eq!(film.category, "video");
    assert!(Path::new(&film.destination).starts_with(h.dir.join("downloads").join("Media").join("My Films")), "{}", film.destination);
    // And an extension the user took out of Video is no longer one.
    let id = h.queued("clip.avi").await;
    assert_eq!(h.core.get_download(id).await.unwrap().summary.category, "other");
    h.finish().await;
}

/// A store an earlier build wrote (same schema, `mime_prefixes` absent as in
/// hand-edited or older stores): valid built-in edits are kept, each field
/// that would not pass an edit goes back to its default, a missing built-in
/// is its default.
#[tokio::test]
async fn an_earlier_store_keeps_its_built_in_edits_and_repairs_the_rest() {
    let h = Harness::start("migrate").await;
    h.core.set_category_folders(true).await.unwrap();
    h.core.shutdown().await.unwrap();
    let dir = h.dir.clone();
    drop(h.core);

    let path = dir.join("state").join(STORE);
    let mut store: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    store["categories"] = serde_json::json!({ "categories": [
        { "id": "custom-1", "name": "Books", "extensions": ["epub"], "folder": "Library", "builtin": false },
        { "id": "documents", "name": "Papers", "extensions": ["pdf", "docx"], "folder": "Office/Papers", "builtin": true },
        { "id": "video", "name": "books", "extensions": ["mkv"], "folder": "C:\\Windows", "builtin": true },
        { "id": "audio", "name": "Audio", "extensions": ["../mp3"], "folder": null, "builtin": true },
        { "id": "other", "name": "Other", "extensions": ["exe"], "folder": "Misc", "builtin": true }
    ]});
    std::fs::write(&path, serde_json::to_vec(&store).unwrap()).unwrap();

    let h = Harness::at(dir).await;
    let (cats, on) = h.categories().await;
    assert!(on);
    let get = |id: &str| cats.iter().find(|c| c.id == id).unwrap().clone();
    let fresh = voltget_app_api::categories::CategoryBook::default();
    let default = |id: &str| fresh.get(id).unwrap().clone();

    assert_eq!((get("documents").name.as_str(), get("documents").folder.as_deref()), ("Papers", Some("Office/Papers")));
    assert_eq!(get("documents").extensions, ["pdf", "docx"]);
    assert_eq!(get("documents").mime_prefixes, default("documents").mime_prefixes);
    // Another category's name and a folder outside the download folder go back.
    assert_eq!((get("video").name.as_str(), get("video").folder.as_deref(), get("video").extensions.clone()), ("Video", Some("Video"), vec!["mkv".to_string()]));
    // An extension that is not one goes back; "no folder" is kept.
    assert_eq!((get("audio").extensions.clone(), get("audio").folder.clone()), (default("audio").extensions, None));
    assert!(get("other").extensions.is_empty(), "Other has no rules");
    assert_eq!(get("other").folder.as_deref(), Some("Misc"));
    assert_eq!(get("archives").extensions, default("archives").extensions);
    assert_eq!(get("archives").folder, default("archives").folder);

    // The repaired form is what the next start has too.
    let repaired = h.categories().await;
    let h = h.restart().await;
    assert_eq!(h.categories().await, repaired);
    h.finish().await;
}

/// Each change to the categories, with the store held by another program:
/// refused, nothing changed in memory, and a later save that succeeds does
/// not write the refused change either.
#[cfg(windows)]
#[tokio::test]
async fn a_change_that_cannot_be_saved_is_not_made_in_memory_or_later_on_disk() {
    let h = Harness::start("refused").await;
    h.customised().await;
    let books = custom_books(&h.categories().await.0);
    let epub = h.queued("novel.epub").await;
    assert_eq!(h.core.get_download(epub).await.unwrap().summary.category, books);
    let before = h.categories().await;

    let held = lock(&h.store());
    let c = &h.core;
    let attempts: Vec<(&str, Result<(), CoreApiError>)> = vec![
        ("add", c.add_category(CategoryInput { name: "Games".into(), extensions: vec!["pak".into()], folder: None }).await.map(drop)),
        ("update a built-in", c.update_category("video", CategoryInput { name: "Movies".into(), extensions: vec!["avi".into()], folder: Some("Elsewhere".into()) }).await),
        ("update a custom one", c.update_category(&books, CategoryInput { name: "Novels".into(), extensions: vec!["epub".into()], folder: None }).await),
        ("remove", c.remove_category(&books).await),
        ("switch", c.set_category_folders(false).await),
        ("torrent rules", c.set_category_torrent_policy("video", Some(TorrentCategoryPolicy { upload_limit_bps: Some(65536), ..Default::default() }), true).await),
        ("all in subfolders", c.put_categories_in_subfolders().await.map(drop)),
    ];
    for (what, result) in &attempts {
        assert!(matches!(result, Err(CoreApiError::Store(_))), "{what}: {result:?}");
    }
    assert_eq!(h.categories().await, before, "a refused change was kept in memory");
    assert_eq!(h.core.get_download(epub).await.unwrap().summary.category, books, "a refused removal relabelled a download");
    drop(held);

    // Something else is saved now: the refused changes must not ride along.
    h.core.create_queue("Later", 1).await.unwrap();
    let h = h.restart().await;
    assert_eq!(h.categories().await, before, "a later save wrote a refused change");
    assert_eq!(h.core.get_download(epub).await.unwrap().summary.category, books);
    h.finish().await;
}

/// The same changes once the store can be written again: each is made, said
/// and kept (the refusal above is not a lasting state).
#[tokio::test]
async fn the_same_changes_are_made_and_kept_once_the_store_can_be_written() {
    let h = Harness::start("accepted").await;
    h.customised().await;
    let books = custom_books(&h.categories().await.0);
    let epub = h.queued("novel.epub").await;

    let c = &h.core;
    c.update_category("video", CategoryInput { name: "Movies".into(), extensions: vec!["avi".into()], folder: Some("Elsewhere".into()) }).await.unwrap();
    c.remove_category(&books).await.unwrap();
    c.set_category_torrent_policy("video", Some(TorrentCategoryPolicy { upload_limit_bps: Some(65536), ..Default::default() }), true).await.unwrap();
    c.set_category_folders(false).await.unwrap();
    let after = h.categories().await;
    let video = after.0.iter().find(|v| v.id == "video").unwrap();
    assert_eq!((video.name.as_str(), video.folder.as_deref()), ("Movies", Some("Elsewhere")));
    assert!(video.torrent.is_some_and(|p| p.upload_limit_bps == Some(65536)));
    assert!(!after.0.iter().any(|x| x.id == books));
    assert!(!after.1);
    // The removed category's download is categorised again.
    assert_eq!(h.core.get_download(epub).await.unwrap().summary.category, "other");

    let h = h.restart().await;
    assert_eq!(h.categories().await, after);
    assert_eq!(h.core.get_download(epub).await.unwrap().summary.category, "other");
    h.finish().await;
}
