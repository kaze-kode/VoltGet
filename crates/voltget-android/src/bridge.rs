// SPDX-License-Identifier: AGPL-3.0-only
//! The calls the app may make, and the events it gets.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::broadcast::error::RecvError;
use voltget_app_api::schedule::ScheduleRuleInput;
use voltget_app_api::speed_schedule::AltSpeed;
use voltget_app_api::track_tool::TrackTool;
use voltget_app_api::update::{Target, UpdateMode, UpdateService};
use voltget_app_api::{
    Acceleration, CoreApiError, CoreConfig, CoreEvent, CreateDownloadRequest, DownloadId, DownloadSource, DownloadState, FilePriority, InterfacePolicy, MediaAnalyzeRequest,
    MediaChoice, MeteredPolicy, Priority, ProbeContext, ProxyInput, QueueId, QuotaInput, RetryPolicy, SeedPolicy, TorrentMetadata, UpdaterConfig, VoltGetCore,
};

/// How often progress reaches the app while a person is looking at it, and
/// while nobody is (the notification is all there is to update, and every
/// wake-up costs battery).
const VISIBLE: Duration = Duration::from_millis(500);
const HIDDEN: Duration = Duration::from_millis(1000);

/// The largest `.torrent` read (as the desktop apps).
const MAX_TORRENT: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartConfig {
    /// App-private folder for the job store.
    pub state_dir: PathBuf,
    /// Where downloads go when they do not say.
    pub download_dir: PathBuf,
    /// App-private folder for the log files.
    #[serde(default)]
    pub log_dir: Option<PathBuf>,
    /// See `CoreConfig::resume_interrupted`.
    #[serde(default)]
    pub resume_interrupted: bool,
    /// `Build.VERSION.SDK_INT`: what the system's muxer writes depends on it.
    /// 0: there is none.
    #[serde(default)]
    pub api_level: u32,
    /// This package's version code, when VoltGet updates it itself. Absent:
    /// a store does, and VoltGet never looks.
    #[serde(default)]
    pub version_code: Option<u64>,
    /// Android can let VoltGet replace itself without asking (API 31). Whether
    /// it may now, the app looks at when it comes to it.
    #[serde(default)]
    pub unattended: bool,
    /// Read by the `qa-updates` build alone: a test server, its key, and a
    /// pretend version code.
    #[serde(default)]
    pub qa_update: Option<QaUpdate>,
}

#[derive(Debug, Clone, Deserialize)]
#[cfg_attr(not(feature = "qa-updates"), allow(dead_code))]
pub struct QaUpdate {
    manifest: String,
    #[serde(default)]
    mirror: Option<String>,
    key: String,
}

/// Which package fits this device; `None`: none is published for it.
const TARGET: Option<Target> = if cfg!(target_arch = "aarch64") {
    Some(Target::ANDROID_ARM64)
} else if cfg!(target_arch = "x86_64") {
    Some(Target::ANDROID_X64)
} else {
    None
};

/// The first look after a start; the engine's own start comes first. Not
/// later: a phone app is opened for moments, and frozen soon after.
const FIRST_CHECK_AFTER: Duration = Duration::from_secs(15);
/// A check that was due while the updater was busy.
const BUSY_RETRY: Duration = Duration::from_secs(60 * 60);

fn updater(config: &StartConfig) -> Option<UpdaterConfig> {
    let mut u = UpdaterConfig::built(env!("CARGO_PKG_VERSION"), TARGET?);
    u.current_build = Some(config.version_code?);
    u.unattended_install = config.unattended;
    #[cfg(feature = "qa-updates")]
    if let Some(q) = &config.qa_update {
        use voltget_app_api::update::{ManifestSource, UpdateSource};
        let at = |url: &str| ManifestSource::insecure_for_testing(url).ok().map(|s| Arc::new(s) as Arc<dyn UpdateSource>);
        u.source = at(&q.manifest);
        u.mirror = q.mirror.as_deref().and_then(at);
        u.public_key = Some(q.key.clone());
    }
    Some(u)
}

/// What a call that failed says. `code` is stable and the app turns it into a
/// sentence; `message` is the Core's own English, with every URL cut to its
/// host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CallError {
    pub code: &'static str,
    pub message: String,
}

impl CallError {
    fn bad(message: impl Into<String>) -> Self {
        Self { code: "invalid_request", message: message.into() }
    }
}

impl From<CoreApiError> for CallError {
    fn from(e: CoreApiError) -> Self {
        let code = match &e {
            CoreApiError::UnknownDownload(_) => "unknown_download",
            CoreApiError::InvalidTransition { .. } => "invalid_transition",
            CoreApiError::InvalidRequest(_) => "invalid_request",
            CoreApiError::Store(_) => "store",
            CoreApiError::Engine(_) => "engine",
            CoreApiError::AwaitingConfirmation(_) => "awaiting_confirmation",
            CoreApiError::FilesInUse(_) => "files_in_use",
        };
        Self { code, message: e.to_string() }
    }
}

type CallResult = Result<Value, CallError>;

/// Takes a batch of events as one JSON array.
pub type EventSink = Arc<dyn Fn(String) + Send + Sync>;

pub struct Bridge {
    core: Arc<VoltGetCore>,
    visible: Arc<AtomicBool>,
}

impl Bridge {
    /// The Core as the app runs it.
    pub fn core_config(config: &StartConfig) -> CoreConfig {
        let mut c = CoreConfig::new(&config.state_dir, &config.download_dir);
        c.resume_interrupted = config.resume_interrupted;
        // Android has no scanner a download manager may call: Play Protect
        // checks apps on its own and offers no interface for other files.
        c.scanner = Some(Arc::new(voltget_scan::NoScanner { reason: "Android has no malware scanner an app can ask".into() }));
        // Nothing is fetched before the person asks for it: the phone may be
        // on mobile data, and it is their data.
        c.preflight_prefetch = 0;
        c.local_api = false;
        c.updater = updater(config);
        c
    }

    /// Start the Core and the event stream. `tool` combines finished tracks.
    pub async fn start(config: StartConfig, tool: Option<Arc<dyn TrackTool>>, events: EventSink) -> Result<Self, CallError> {
        let mut c = Self::core_config(&config);
        c.track_tool = tool;
        Self::open(c, events).await
    }

    /// Start with a configuration already made (the tests put their own
    /// network in it).
    pub async fn open(config: CoreConfig, events: EventSink) -> Result<Self, CallError> {
        close_to_others(&config.state_dir);
        let core = Arc::new(VoltGetCore::start(config).await?);
        let visible = Arc::new(AtomicBool::new(true));
        if let Some(u) = core.updater() {
            follow(u, events.clone());
        }
        forward(core.subscribe_events(), visible.clone(), events);
        Ok(Self { core, visible })
    }

    pub fn core(&self) -> &Arc<VoltGetCore> {
        &self.core
    }

    pub async fn shutdown(&self) -> Result<(), CallError> {
        Ok(self.core.shutdown().await?)
    }

    /// Run `method` with `args` (a JSON object).
    pub async fn call(&self, method: &str, args: &str) -> CallResult {
        let args: Value = if args.is_empty() { Value::Null } else { serde_json::from_str(args).map_err(|e| CallError::bad(format!("the arguments are not JSON: {e}")))? };
        let a = Args(args);
        let core = &self.core;
        // Boxed futures keep one large match from becoming one large future.
        match method {
            "snapshot" => ok(Box::pin(core.snapshot()).await),
            "get" => ok(Box::pin(core.get_download(a.id()?)).await),
            "set_visible" => {
                self.visible.store(a.get("visible")?, Ordering::Relaxed);
                done()
            }

            // Adding
            "probe" => {
                let url: String = a.get("url")?;
                let context: ProbeContext = a.opt("context")?.unwrap_or_default();
                ok(Box::pin(core.probe_url_from(&url, &context, a.opt::<DownloadSource>("source")?)).await?)
            }
            "release_probe" => {
                core.release_probe(&a.get::<String>("url")?);
                done()
            }
            "find_existing" => ok(Box::pin(core.find_existing(&a.get::<String>("url")?)).await),
            "create" => {
                let mut req: CreateDownloadRequest = a.get("request")?;
                if let Some(path) = a.opt::<PathBuf>("torrentPath")? {
                    let bytes = read_torrent(&path)?;
                    req.url = TorrentMetadata::from_bytes(&bytes).map_err(|e| CallError::bad(e.to_string()))?.magnet().to_uri();
                    let files = a.opt::<Vec<usize>>("torrentFiles")?;
                    req.torrent = Some(voltget_app_api::TorrentRequest { torrent_file: Some(bytes), files });
                } else if req.torrent.is_none() && is_magnet(&req.url) {
                    // The core asks its caller to say what is a torrent; every caller here may hand over a magnet.
                    req.torrent = Some(voltget_app_api::TorrentRequest { torrent_file: None, files: None });
                }
                // The person pressed Download in the app's own window.
                req.started_by_user = req.start_immediately && a.opt::<bool>("byUser")?.unwrap_or(false);
                ok(Box::pin(core.create_download(req)).await?)
            }
            "preview_batch" => ok(Box::pin(core.preview_batch(&a.get::<String>("text")?, a.get("patterns")?)).await),
            "create_batch" => ok(serde_json::to_value(Box::pin(core.create_batch(a.get("request")?)).await?).ok()),
            "inspect_torrent" => inspect_torrent(&a.get::<PathBuf>("path")?),
            "release_hold" => {
                Box::pin(core.release_hold(a.id()?, a.get("hold")?, a.get("start")?)).await?;
                done()
            }

            // One download
            "start" => unit(Box::pin(core.start_download(a.id()?)).await),
            "pause" => unit(Box::pin(core.pause(a.id()?)).await),
            "resume" => unit(Box::pin(core.resume(a.id()?)).await),
            "retry_now" => unit(Box::pin(core.retry_now(a.id()?)).await),
            "cancel" => unit(Box::pin(core.cancel(a.id()?)).await),
            "stop_capture" => unit(Box::pin(core.stop_capture(a.id()?)).await),
            "remove" => unit(Box::pin(core.remove(a.id()?, a.get("deleteFile")?)).await),
            "remove_undoable" => unit(Box::pin(core.remove_undoable(a.id()?)).await),
            "restore_removed" => unit(Box::pin(core.restore_removed(a.id()?)).await),
            "download_again" => ok(Box::pin(core.download_again(a.id()?)).await?),
            "set_limit" => unit(Box::pin(core.set_download_limit(a.id()?, a.opt("bps")?)).await),
            "set_priority" => unit(Box::pin(core.set_download_priority(a.id()?, a.get::<Priority>("priority")?)).await),
            "set_download_interfaces" => unit(Box::pin(core.set_download_interfaces(a.id()?, a.get::<InterfacePolicy>("policy")?)).await),
            "set_download_metered" => unit(Box::pin(core.set_download_metered(a.id()?, a.get("allow")?)).await),
            "set_download_login" => unit(Box::pin(core.set_download_login(a.id()?, a.opt("login")?)).await),
            "check_refresh" => {
                let url: String = a.get("url")?;
                ok(Box::pin(core.check_refresh(a.id()?, &url, a.opt::<ProbeContext>("context")?)).await?)
            }
            "refresh_page" => ok(Box::pin(core.refresh_page(a.id()?)).await),
            "apply_refresh" => unit(Box::pin(core.apply_refresh(a.id()?, a.get("restart")?)).await),
            "cancel_refresh" => {
                core.cancel_refresh(a.id()?);
                done()
            }

            // All of them
            "pause_all" => ok(Box::pin(core.pause_all()).await?),
            "resume_all" => ok(Box::pin(core.resume_all()).await?),
            "remove_completed" => ok(Box::pin(core.remove_completed()).await?),

            // Torrents
            "torrent_files" => unit(Box::pin(core.set_torrent_files(a.id()?, a.get("files")?)).await),
            "torrent_file_priorities" => unit(Box::pin(core.set_torrent_file_priorities(a.id()?, a.get::<Vec<FilePriority>>("priorities")?)).await),
            "torrent_peers" => ok(Box::pin(core.torrent_peers(a.id()?)).await?),
            "torrent_trackers" => ok(Box::pin(core.torrent_trackers(a.id()?)).await?),
            "torrent_health" => ok(Box::pin(core.torrent_health(a.id()?)).await?),
            "torrent_pieces" => ok(Box::pin(core.torrent_piece_map(a.id()?, a.get("cells")?)).await?),
            "torrent_reannounce" => unit(Box::pin(core.reannounce_torrent(a.id()?)).await),
            "torrent_recheck" => unit(Box::pin(core.recheck_torrent(a.id()?)).await),
            "torrent_seed" => unit(Box::pin(core.seed_torrent(a.id()?)).await),
            "torrent_stop_seeding" => unit(Box::pin(core.stop_seeding(a.id()?)).await),
            "torrent_upload_limit" => unit(Box::pin(core.set_torrent_upload_limit(a.id()?, a.opt("bps")?)).await),
            "set_seeding" => unit(Box::pin(core.set_seeding_policy(a.get::<SeedPolicy>("policy")?)).await),

            // Media
            "media_analyze" => ok(Box::pin(core.analyze_media(a.get::<MediaAnalyzeRequest>("request")?)).await?),
            "media_create" => {
                let analysis: String = a.get("analysisId")?;
                ok(Box::pin(core.create_media_download(&analysis, a.get::<MediaChoice>("choice")?)).await?)
            }

            // Settings
            "settings" => ok(core.settings().await),
            "set_global_limit" => unit(Box::pin(core.set_global_limit(a.opt("bps")?)).await),
            "set_global_upload_limit" => unit(Box::pin(core.set_global_upload_limit(a.opt("bps")?)).await),
            "set_download_dir" => unit(Box::pin(core.set_download_dir(a.opt("dir")?)).await),
            "set_acceleration" => unit(Box::pin(core.set_acceleration(a.get::<Acceleration>("mode")?)).await),
            "set_connection_ceiling" => unit(Box::pin(core.set_connection_ceiling(a.opt("max")?)).await),
            "set_max_active" => unit(Box::pin(core.set_max_active_downloads(a.opt("max")?)).await),
            "set_metered" => unit(Box::pin(core.set_metered_networks(a.get::<MeteredPolicy>("policy")?)).await),
            "set_interfaces" => unit(Box::pin(core.set_interface_policy(a.get::<InterfacePolicy>("policy")?)).await),
            "set_retry" => unit(Box::pin(core.set_retry_policy(a.get::<RetryPolicy>("policy")?)).await),
            "set_http3" => unit(Box::pin(core.set_http3(a.get("on")?)).await),
            "set_category_folders" => unit(Box::pin(core.set_category_folders(a.get("on")?)).await),
            "set_proxy" => unit(Box::pin(core.set_proxy(a.opt::<ProxyInput>("proxy")?)).await),
            "set_proxy_bypass" => unit(Box::pin(core.set_proxy_bypass(a.get("entries")?)).await),
            "test_proxy" => ok(Box::pin(core.test_proxy_draft(a.opt::<ProxyInput>("proxy")?, None, a.opt("target")?)).await?),
            "interfaces" => ok(core.list_interfaces()),
            "site_logins" => ok(Box::pin(core.site_logins()).await),
            "set_site_login" => {
                let (url, user, password): (String, String, String) = (a.get("url")?, a.get("username")?, a.get("password")?);
                ok(Box::pin(core.set_site_login(&url, &user, &password)).await?)
            }
            "remove_site_login" => unit(Box::pin(core.remove_site_login(&a.get::<String>("origin")?)).await),
            "forget_learned_speeds" => unit(Box::pin(core.forget_volt_boost_memory()).await),

            // Queues
            "create_queue" => {
                let name: String = a.get("name")?;
                ok(Box::pin(core.create_queue(&name, a.get("maxActive")?)).await?)
            }
            "rename_queue" => unit(Box::pin(core.rename_queue(a.get::<QueueId>("queue")?, &a.get::<String>("name")?)).await),
            "set_queue_max_active" => unit(Box::pin(core.set_queue_max_active(a.get::<QueueId>("queue")?, a.get("maxActive")?)).await),
            "delete_queue" => unit(Box::pin(core.delete_queue(a.get::<QueueId>("queue")?)).await),
            "set_download_queue" => unit(Box::pin(core.set_download_queue(a.id()?, a.get::<QueueId>("queue")?)).await),
            "move_download" => unit(Box::pin(core.move_download(a.id()?, a.get("index")?)).await),
            "start_queue" => unit(Box::pin(core.start_queue(a.get::<QueueId>("queue")?)).await),
            "stop_queue" => unit(Box::pin(core.stop_queue(a.get::<QueueId>("queue")?)).await),
            "pause_queue" => unit(Box::pin(core.pause_queue(a.get::<QueueId>("queue")?)).await),
            "resume_queue" => unit(Box::pin(core.resume_queue(a.get::<QueueId>("queue")?)).await),
            "set_queue_limit" => unit(Box::pin(core.set_queue_limit(a.get::<QueueId>("queue")?, a.opt("bps")?)).await),

            // The schedule
            "add_schedule_rule" => ok(Box::pin(core.add_schedule_rule(a.get::<ScheduleRuleInput>("rule")?)).await?),
            "update_schedule_rule" => unit(Box::pin(core.update_schedule_rule(a.get("rule_id")?, a.get::<ScheduleRuleInput>("rule")?)).await),
            "remove_schedule_rule" => unit(Box::pin(core.remove_schedule_rule(a.get("rule_id")?)).await),
            "next_wake" => ok(Box::pin(core.next_scheduled_wake()).await),
            "limit_schedule" => ok(Box::pin(core.limit_schedule()).await),
            "set_limit_schedule" => unit(Box::pin(core.set_limit_schedule(a.get::<AltSpeed>("schedule")?)).await),

            // Data allowances
            "quotas" => ok(Box::pin(core.quotas()).await),
            "add_quota" => ok(Box::pin(core.add_quota(a.get::<QuotaInput>("quota")?)).await?),
            "update_quota" => unit(Box::pin(core.update_quota(a.get("quota_id")?, a.get::<QuotaInput>("quota")?)).await),
            "remove_quota" => unit(Box::pin(core.remove_quota(a.get("quota_id")?)).await),
            "allow_quota_overrun" => unit(Box::pin(core.allow_quota_overrun(a.get("quota_id")?)).await),

            // Updates. The app installs: only Android can.
            "update_status" => ok(core.updater().map(|u| u.status())),
            "active_work" => ok(Box::pin(core.active_work()).await),
            "update_check" => ok(Box::pin(updates(core)?.check(true)).await),
            "update_due" => {
                let u = updates(core)?;
                if u.next_check_in() == Some(Duration::ZERO) {
                    Box::pin(u.check(false)).await;
                }
                ok(u.status())
            }
            "update_mode" => ok(updates(core)?.set_mode(a.get::<UpdateMode>("mode")?)),
            "update_download" => ok(updates(core)?.download()),
            "update_cancel" => ok(updates(core)?.cancel_download()),
            "update_later" => ok(updates(core)?.later()),
            "update_wait" => ok(updates(core)?.set_waiting_for_idle(a.get("on")?)),
            "update_prepare" => {
                let u = updates(core)?;
                let p = tokio::task::spawn_blocking(move || u.prepare_install())
                    .await
                    .map_err(|e| CallError { code: "engine", message: e.to_string() })?
                    .map_err(|e| CallError { code: "update", message: e.to_string() })?;
                // The file is VoltGet's alone: nobody else can change it
                // between this check and Android's own.
                Ok(json!({ "path": p.path, "size": p.size }))
            }
            "update_install_failed" => {
                updates(core)?.install_failed(&a.get::<String>("why")?);
                done()
            }

            other => Err(CallError { code: "unknown_method", message: format!("no method {other:?}") }),
        }
    }
}

fn updates(core: &VoltGetCore) -> Result<Arc<UpdateService>, CallError> {
    core.updater().ok_or_else(|| CallError::bad("this copy is updated by the store it came from"))
}

/// Tell the app how the updater stands, and make its checks while VoltGet
/// runs. When it does not, the app's daily job asks (`update_due`).
fn follow(u: Arc<UpdateService>, sink: EventSink) {
    let mut rx = u.subscribe();
    tokio::spawn(async move {
        while rx.changed().await.is_ok() {
            let status = rx.borrow_and_update().clone();
            sink(json!([{ "event": "update", "status": status }]).to_string());
        }
    });
    tokio::spawn(async move {
        u.restore().await;
        u.run_schedule(FIRST_CHECK_AFTER, BUSY_RETRY).await;
    });
}

struct Args(Value);

impl Args {
    fn get<T: DeserializeOwned>(&self, name: &str) -> Result<T, CallError> {
        self.opt(name)?.ok_or_else(|| CallError::bad(format!("{name} is missing")))
    }

    /// Absent and `null` are the same.
    fn opt<T: DeserializeOwned>(&self, name: &str) -> Result<Option<T>, CallError> {
        match self.0.get(name) {
            None | Some(Value::Null) => Ok(None),
            // The value is not repeated: it may be a password or an address.
            Some(v) => T::deserialize(v).map(Some).map_err(|_| CallError::bad(format!("{name} is not what it should be"))),
        }
    }

    fn id(&self) -> Result<DownloadId, CallError> {
        self.get("id")
    }
}

fn ok<T: Serialize>(v: T) -> CallResult {
    serde_json::to_value(v).map_err(|e| CallError { code: "engine", message: e.to_string() })
}

fn done() -> CallResult {
    Ok(Value::Null)
}

fn unit(r: Result<(), CoreApiError>) -> CallResult {
    r?;
    done()
}

/// The job store and the logs are in the app's private folder already; the
/// folder is closed to everyone else as well, as on Linux.
fn close_to_others(dir: &std::path::Path) {
    let _ = std::fs::create_dir_all(dir);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
    }
}

fn is_magnet(url: &str) -> bool {
    url.trim_start().get(..7).is_some_and(|s| s.eq_ignore_ascii_case("magnet:"))
}

fn read_torrent(path: &std::path::Path) -> Result<Vec<u8>, CallError> {
    let bytes = std::fs::metadata(path)
        .and_then(|m| if m.len() > MAX_TORRENT { Err(std::io::Error::other("it is too large to be a torrent")) } else { std::fs::read(path) })
        .map_err(|e| CallError::bad(format!("the torrent file could not be read: {e}")))?;
    Ok(bytes)
}

fn inspect_torrent(path: &std::path::Path) -> CallResult {
    let info = TorrentMetadata::from_bytes(&read_torrent(path)?).map_err(|e| CallError::bad(e.to_string()))?;
    Ok(json!({
        "name": info.name,
        "totalBytes": info.total_bytes,
        "private": info.private,
        "files": info.user_files().map(|(i, f)| json!({ "index": i, "path": f.display_path(), "length": f.length })).collect::<Vec<_>>(),
    }))
}

/// Events, batched. Progress is the bulk of them and only the newest of each
/// download matters, so it waits for the next beat; anything else goes out at
/// once, after the progress that came before it.
fn forward(mut rx: tokio::sync::broadcast::Receiver<CoreEvent>, visible: Arc<AtomicBool>, sink: EventSink) {
    tokio::spawn(async move {
        let mut progress: BTreeMap<u64, Value> = BTreeMap::new();
        let mut due = tokio::time::Instant::now();
        loop {
            let next = if progress.is_empty() {
                rx.recv().await
            } else {
                tokio::select! {
                    e = rx.recv() => e,
                    _ = tokio::time::sleep_until(due) => {
                        let batch: Vec<Value> = std::mem::take(&mut progress).into_values().collect();
                        sink(Value::Array(batch).to_string());
                        continue;
                    }
                }
            };
            match next {
                Ok(CoreEvent::DownloadProgress(p)) => {
                    if progress.is_empty() {
                        due = tokio::time::Instant::now() + if visible.load(Ordering::Relaxed) { VISIBLE } else { HIDDEN };
                    }
                    let id = p.id.0;
                    if let Ok(v) = serde_json::to_value(CoreEvent::DownloadProgress(p)) {
                        progress.insert(id, v);
                    }
                }
                Ok(event) => {
                    // What a download said before it ended must not arrive
                    // after its end.
                    let mut batch: Vec<Value> = std::mem::take(&mut progress).into_values().collect();
                    batch.extend(serde_json::to_value(&event));
                    sink(Value::Array(batch).to_string());
                }
                Err(RecvError::Lagged(missed)) => {
                    tracing::warn!(missed, "the app fell behind; it reads the snapshot again");
                    progress.clear();
                    sink(r#"[{"event":"desync"}]"#.to_string());
                }
                Err(RecvError::Closed) => return,
            }
        }
    });
}

/// Whether anything is under way that a background service must stay for.
pub async fn has_work(core: &VoltGetCore) -> bool {
    core.list_downloads().await.iter().any(|d| d.state.is_active() || (d.state == DownloadState::Queued && (d.waiting.is_some() || d.retry.is_some())))
}
