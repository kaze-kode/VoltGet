// SPDX-License-Identifier: AGPL-3.0-only
//! What a launch's command line asks for.
//!
//! `VoltGet.exe https://example.com/file.iso` — from a shortcut, a script or
//! another app — opens Add Download with that link, in the instance already
//! running if there is one (the single-instance plugin hands the second
//! launch's arguments here). Several links open Batch Download. Nothing is
//! downloaded until the user confirms in that window, so a command line can
//! never start a transfer on its own.
//!
//! A magnet link, or the path of a `.torrent` file, opens the Torrent window
//! instead: a torrent is chosen from before it starts, so it gets the window
//! that shows what is in it.
//!
//! **Windows' own launches** (see `protocol`) are exact:
//! `VoltGet.exe --magnet <link>` and `VoltGet.exe --torrent-file <path>`,
//! one value after one flag and nothing else. Anything more or less — a
//! link that carried a quote and split into several arguments, an unknown
//! flag, a value that is not a magnet link or not a `.torrent` file — is
//! refused whole rather than guessed at.
//!
//! Torrents are **queued**, not pushed at a window: the Torrent window takes
//! the next one when it is ready, and the next again after the user adds or
//! cancels it. A launch that arrives while VoltGet is still starting, or
//! five `.torrent` files opened at once from Explorer, are all kept, in
//! order, up to a small bound and for a limited time — never persisted.
//!
//! Nothing else is taken. A `file://` URL, a `javascript:` URL or a path that
//! is not a torrent is ignored rather than half handled.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, Runtime, State};

use crate::protocol::{MAGNET_FLAG, TORRENT_FLAG};
use crate::windows::{self, WindowKind};

/// More than this many links from one command line is not a user's intent.
const MAX_URLS: usize = 1000;
/// Longer than any URL a browser would pass on.
const MAX_URL_LEN: usize = 8192;
/// Longer than any Windows path.
const MAX_PATH_LEN: usize = 32_767;
/// Torrents waiting for the Torrent window.
pub const MAX_PENDING: usize = 16;
/// How long one waits before it is dropped: a launch nobody looked at for
/// this long is not what the user is doing now.
pub const PENDING_FOR: Duration = Duration::from_secs(10 * 60);
/// Tells the Torrent window another torrent is waiting.
pub const EV_LAUNCH_INTENT: &str = "voltget://launch-intent";

/// What a launch's arguments ask VoltGet to open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launched {
    /// No link and no torrent: an ordinary start.
    Nothing,
    /// One link: Add Download.
    Link(String),
    /// Several: Batch Download.
    Links(Vec<String>),
    /// A magnet link.
    Magnet(String),
    /// The path of a `.torrent` file on this machine.
    TorrentFile(String),
    /// A `--magnet` or `--torrent-file` launch that is not what it says.
    Refused(&'static str),
}

/// What the arguments name, in the order the windows are chosen.
///
/// Windows' exact forms first. Otherwise a torrent wins over links: someone
/// who passes both a magnet link and a web link means the torrent, and Add
/// Download would be the wrong window for it.
pub fn launched_from_args<S: AsRef<str>>(args: &[S]) -> Launched {
    if let Some(at) = args.iter().position(|a| a.as_ref() == MAGNET_FLAG || a.as_ref() == TORRENT_FLAG) {
        return flagged(args, at);
    }
    if let Some(magnet) = args.iter().map(|a| clean(a.as_ref())).find(|a| magnet(a).is_ok()) {
        return Launched::Magnet(magnet);
    }
    if let Some(path) = args.iter().map(|a| clean(a.as_ref())).find(|a| torrent_path(a).is_ok()) {
        return Launched::TorrentFile(path);
    }
    let mut urls = urls_from_args(args);
    match urls.len() {
        0 => Launched::Nothing,
        1 => Launched::Link(urls.remove(0)),
        _ => Launched::Links(urls),
    }
}

/// `VoltGet.exe <flag> <value>`, exactly. The executable's own path is
/// always the first argument; a second launch's arguments arrive the same way.
fn flagged<S: AsRef<str>>(args: &[S], at: usize) -> Launched {
    if at != 1 || args.len() != 3 {
        return Launched::Refused("malformed");
    }
    let value = args[2].as_ref();
    match args[1].as_ref() {
        MAGNET_FLAG => match magnet(value) {
            Ok(()) => Launched::Magnet(value.to_string()),
            Err(why) => Launched::Refused(why),
        },
        _ => match torrent_path(value) {
            Ok(()) => Launched::TorrentFile(value.to_string()),
            Err(why) => Launched::Refused(why),
        },
    }
}

/// An argument as the user meant it: unquoted and untrimmed of nothing else.
fn clean(a: &str) -> String {
    a.trim().trim_matches('"').to_string()
}

/// Whether text is a magnet link VoltGet can use: short enough, one piece
/// of URI text (no spaces, quotes or control characters, which no real
/// link carries unencoded), and accepted by the same parser the Core uses.
pub fn magnet(a: &str) -> Result<(), &'static str> {
    if a.is_empty() || a.len() > MAX_URL_LEN {
        return Err("not a magnet link");
    }
    if a.chars().any(|c| c.is_whitespace() || c.is_control() || c == '"' || c == '<' || c == '>') {
        return Err("not a magnet link");
    }
    voltget_app_api::MagnetLink::parse(a).map(|_| ()).map_err(|_| "not a magnet link")
}

/// Whether an argument is the absolute path of a `.torrent` file that
/// exists, is a regular file and is small enough to be one.
///
/// The file is not read here: what it is gets decided by the Core, which
/// refuses a torrent that would write outside its folder, when the window
/// reads it. This only decides which window to open.
pub fn torrent_path(a: &str) -> Result<(), &'static str> {
    if a.is_empty() || a.len() > MAX_PATH_LEN || a.chars().any(char::is_control) {
        return Err("not a torrent file");
    }
    // Device and raw namespaces are not where Explorer's files are.
    if a.starts_with(r"\\.\") || a.starts_with(r"\\?\") || a.starts_with("//./") || a.starts_with("//?/") {
        return Err("not a torrent file");
    }
    let path = Path::new(a);
    if !path.is_absolute() || !path.extension().is_some_and(|e| e.eq_ignore_ascii_case("torrent")) {
        return Err("not a torrent file");
    }
    let meta = std::fs::metadata(path).map_err(|_| "no such file")?;
    if !meta.is_file() {
        return Err("not a torrent file");
    }
    if meta.len() > crate::torrent::MAX_TORRENT {
        return Err("too large to be a torrent");
    }
    Ok(())
}

/// The download links among a launch's arguments, in order, without repeats.
pub fn urls_from_args<S: AsRef<str>>(args: &[S]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for a in args {
        let a = a.as_ref().trim().trim_matches('"');
        let lower = a.get(..8).unwrap_or(a).to_ascii_lowercase();
        let is_link = lower.starts_with("http://") || lower.starts_with("https://");
        if is_link && a.len() <= MAX_URL_LEN && !a.chars().any(char::is_whitespace) && !out.iter().any(|u| u == a) {
            out.push(a.to_string());
            if out.len() == MAX_URLS {
                break;
            }
        }
    }
    out
}

/// A torrent waiting for the Torrent window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Intent {
    Magnet(String),
    Path(String),
}

/// What the Torrent window gets: the next torrent, and how many wait behind it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Next {
    pub magnet: Option<String>,
    pub path: Option<String>,
    pub waiting: usize,
}

#[derive(Default)]
struct Pending {
    /// The app can open windows: setup has finished.
    ready: bool,
    queue: VecDeque<(Instant, Intent)>,
}

/// Torrents from launches, in the order they came. In memory only.
#[derive(Default)]
pub struct Intents(Mutex<Pending>);

impl Intents {
    fn lock(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Keep one. The same torrent twice in a row (a double click) is kept
    /// once; past the bound, the newest is dropped and `false` returned.
    pub fn push(&self, intent: Intent, now: Instant) -> bool {
        let mut p = self.lock();
        expire(&mut p.queue, now);
        if p.queue.iter().any(|(_, i)| *i == intent) {
            return true;
        }
        if p.queue.len() >= MAX_PENDING {
            return false;
        }
        p.queue.push_back((now, intent));
        true
    }

    /// The next one, oldest first.
    pub fn take(&self, now: Instant) -> Option<Next> {
        let mut p = self.lock();
        expire(&mut p.queue, now);
        let (_, intent) = p.queue.pop_front()?;
        let waiting = p.queue.len();
        Some(match intent {
            Intent::Magnet(m) => Next { magnet: Some(m), path: None, waiting },
            Intent::Path(path) => Next { magnet: None, path: Some(path), waiting },
        })
    }

    pub fn waiting(&self, now: Instant) -> usize {
        let mut p = self.lock();
        expire(&mut p.queue, now);
        p.queue.len()
    }

    pub fn is_ready(&self) -> bool {
        self.lock().ready
    }

    /// Setup finished. Whether anything arrived before it.
    pub fn mark_ready(&self) -> bool {
        let mut p = self.lock();
        p.ready = true;
        !p.queue.is_empty()
    }
}

fn expire(queue: &mut VecDeque<(Instant, Intent)>, now: Instant) {
    queue.retain(|(at, _)| now.saturating_duration_since(*at) < PENDING_FOR);
}

/// Queue torrents from elsewhere in VoltGet (a drop on the main window) the
/// way a launch's are, and show them. How many were kept.
pub(crate) fn enqueue<R: Runtime>(app: &AppHandle<R>, list: Vec<Intent>) -> usize {
    let Some(intents) = app.try_state::<Intents>() else { return 0 };
    let now = Instant::now();
    let kept = list.into_iter().filter(|i| intents.push(i.clone(), now)).count();
    if kept > 0 && intents.is_ready() {
        show_torrents(app);
    }
    kept
}

/// Bring up the Torrent window for what is queued, or tell it more came.
fn show_torrents<R: Runtime>(app: &AppHandle<R>) {
    let open = app.get_webview_window(windows::TORRENT).is_some();
    if let Err(e) = windows::open(app, WindowKind::Torrent, None, "VoltGet", None, true) {
        tracing::warn!(error = %e.message, "could not open the Torrent window for a launch");
        return;
    }
    if open {
        let _ = app.emit_to(windows::TORRENT, EV_LAUNCH_INTENT, ());
    }
}

/// The Torrent window is gone. It drains the queue before it closes, so
/// anything waiting now arrived while it was closing (or the user closed it
/// with torrents still waiting, which is Cancel for the one on screen): it
/// comes back for them once the old one has really gone.
pub async fn torrent_window_closed<R: Runtime>(app: &AppHandle<R>) {
    let Some(intents) = app.try_state::<Intents>() else { return };
    if intents.waiting(Instant::now()) == 0 {
        return;
    }
    for _ in 0..40 {
        if app.get_webview_window(windows::TORRENT).is_none() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    show_torrents(app);
}

/// Open the window a launch's links call for. Titles are set by the window
/// itself in the user's language once it loads.
pub fn route<R: Runtime>(app: &AppHandle<R>, args: &[String]) {
    let intent = match launched_from_args(args) {
        Launched::Nothing => return,
        Launched::Refused(why) => {
            // The reason only: the value may be anything.
            tracing::warn!(reason = why, "refused a launch");
            return;
        }
        Launched::Link(url) => {
            open_or_warn(windows::open(app, WindowKind::Add, None, "VoltGet", Some(serde_json::json!({ "url": url })), true));
            return;
        }
        Launched::Links(urls) => {
            let text = serde_json::json!({ "text": urls.join("\n") });
            open_or_warn(windows::open(app, WindowKind::Batch, None, "VoltGet", Some(text), true));
            return;
        }
        Launched::Magnet(magnet) => Intent::Magnet(magnet),
        Launched::TorrentFile(path) => Intent::Path(path),
    };
    let Some(intents) = app.try_state::<Intents>() else { return };
    if !intents.push(intent, Instant::now()) {
        tracing::warn!(pending = MAX_PENDING, "too many torrents waiting; dropped the newest");
    }
    if intents.is_ready() {
        show_torrents(app);
    }
}

fn open_or_warn(result: Result<(), crate::bridge::BridgeError>) {
    if let Err(e) = result {
        tracing::warn!(error = %e.message, "could not open the window a launch asked for");
    }
}

/// End of setup: from now on windows can open. Anything that arrived before
/// — the first launch's own torrent, or a second launch Windows delivered
/// while this one was still starting — is shown now.
pub fn ready<R: Runtime>(app: &AppHandle<R>) {
    if let Some(intents) = app.try_state::<Intents>() {
        if intents.mark_ready() {
            show_torrents(app);
        }
    }
}

/// The Torrent window asks for the next torrent a launch brought.
#[tauri::command]
pub fn launch_next_intent(intents: State<'_, Intents>) -> Option<Next> {
    intents.take(Instant::now())
}

/// How many are waiting, without taking one.
#[tauri::command]
pub fn launch_waiting(intents: State<'_, Intents>) -> usize {
    intents.waiting(Instant::now())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "4d479660992273955aa9d4dd047eb04f80164d9a";

    fn mag() -> String {
        format!("magnet:?xt=urn:btih:{HASH}&dn=Sample")
    }

    struct Dir(std::path::PathBuf);
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    fn scratch(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("voltget-launch-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Dir(dir)
    }

    #[test]
    fn takes_http_links_and_nothing_else() {
        let args = [
            r"C:\Program Files\VoltGet\VoltGet.exe",
            "--from-browser",
            "https://example.com/a.iso",
            "\"HTTP://Example.com/b.zip\"",
            "file:///C:/secret.txt",
            "javascript:alert(1)",
            "https://example.com/a.iso",
            "https://exa mple.com/space",
        ];
        assert_eq!(urls_from_args(&args), vec!["https://example.com/a.iso", "HTTP://Example.com/b.zip"]);
    }

    #[test]
    fn a_magnet_link_opens_the_torrent_window_whatever_else_is_there() {
        let m = mag();
        let args = ["C:/VoltGet.exe", "https://example.com/a.iso", m.as_str()];
        assert_eq!(launched_from_args(&args), Launched::Magnet(m.clone()));
        // Quoted, and in the case a browser happens to use.
        let upper = m.replacen("magnet:", "MAGNET:", 1);
        let quoted = format!("\"{upper}\"");
        assert_eq!(launched_from_args(&["C:/VoltGet.exe", quoted.as_str()]), Launched::Magnet(upper));
        // Not a magnet link, whatever it starts with.
        assert_eq!(launched_from_args(&["C:/VoltGet.exe", "magnet"]), Launched::Nothing);
        assert_eq!(launched_from_args(&["C:/VoltGet.exe", "magnet:?xt=urn:btih:abc"]), Launched::Nothing);
    }

    #[test]
    fn windows_forms_are_exact() {
        let m = mag();
        assert_eq!(launched_from_args(&["C:/VoltGet.exe", MAGNET_FLAG, m.as_str()]), Launched::Magnet(m.clone()));
        for bad in [
            vec!["C:/VoltGet.exe", MAGNET_FLAG],
            vec!["C:/VoltGet.exe", MAGNET_FLAG, m.as_str(), "--startup"],
            vec!["C:/VoltGet.exe", "--startup", MAGNET_FLAG, m.as_str()],
            vec!["C:/VoltGet.exe", MAGNET_FLAG, m.as_str(), "https://example.com/a.iso"],
            vec!["C:/VoltGet.exe", TORRENT_FLAG, m.as_str()],
            vec!["C:/VoltGet.exe", MAGNET_FLAG, TORRENT_FLAG],
        ] {
            assert!(matches!(launched_from_args(&bad), Launched::Refused(_)), "{bad:?}");
        }
    }

    /// What a hostile page can put in a magnet link does not become a
    /// command, another flag, a web link or a file.
    #[test]
    fn a_hostile_magnet_value_is_refused_whole() {
        let m = mag();
        for bad in [
            "calc.exe".to_string(),
            r"C:\Windows\System32\calc.exe".to_string(),
            "https://example.com/a.iso".to_string(),
            "file:///C:/Windows/win.ini".to_string(),
            format!("{m}\" --startup \""),
            format!("{m} & calc.exe"),
            format!("{m}\r\nx"),
            format!("{m}&dn=<script>"),
            "magnet:?xt=urn:btmh:1220abcdef".to_string(),
            format!("magnet:?xt=urn:btih:{}", "z".repeat(40)),
            format!("{m}&dn={}", "a".repeat(MAX_URL_LEN)),
            String::new(),
        ] {
            let got = launched_from_args(&["C:/VoltGet.exe", MAGNET_FLAG, bad.as_str()]);
            assert!(matches!(got, Launched::Refused(_)), "{bad:?} -> {got:?}");
        }
    }

    /// The single-instance handoff splits arguments on `|`: a link carrying
    /// one arrives as two arguments, and is refused rather than cut short.
    #[test]
    fn a_link_split_by_the_single_instance_handoff_is_refused() {
        let joined = format!("C:/VoltGet.exe|{MAGNET_FLAG}|{}|evil", mag());
        let split: Vec<&str> = joined.split('|').collect();
        assert!(matches!(launched_from_args(&split), Launched::Refused(_)));
    }

    #[test]
    fn a_torrent_file_that_exists_opens_the_torrent_window() {
        let dir = scratch("file");
        let path = dir.0.join("thing.torrent");
        std::fs::write(&path, b"d4:infod4:name1:aee").unwrap();
        let p = path.to_string_lossy().into_owned();

        assert_eq!(launched_from_args(&["C:/VoltGet.exe", &p]), Launched::TorrentFile(p.clone()));
        assert_eq!(launched_from_args(&["C:/VoltGet.exe", TORRENT_FLAG, &p]), Launched::TorrentFile(p.clone()));
        // A path that is not there, and a file that is not a torrent, are
        // not what the user meant by starting VoltGet.
        let missing = dir.0.join("gone.torrent").to_string_lossy().into_owned();
        assert_eq!(launched_from_args(&["C:/VoltGet.exe", &missing]), Launched::Nothing);
        assert_eq!(launched_from_args(&["C:/VoltGet.exe", TORRENT_FLAG, &missing]), Launched::Refused("no such file"));
        let other = dir.0.join("notes.txt");
        std::fs::write(&other, b"x").unwrap();
        assert_eq!(launched_from_args(&["C:/VoltGet.exe", &other.to_string_lossy()]), Launched::Nothing);
    }

    #[test]
    fn a_torrent_path_must_be_a_small_regular_file_at_an_absolute_path() {
        let dir = scratch("paths");
        // Spaces, brackets, ampersands and apostrophes are all fine in a
        // path Windows passes; Arabic and other scripts too.
        for name in ["a b (1) & c.torrent", "O'Brien.torrent", "ملف تورنت.torrent", "Zoë.TORRENT"] {
            let path = dir.0.join(name);
            std::fs::write(&path, b"d4:infod4:name1:aee").unwrap();
            assert_eq!(torrent_path(&path.to_string_lossy()), Ok(()), "{name}");
        }
        // A folder named like one.
        let folder = dir.0.join("folder.torrent");
        std::fs::create_dir_all(&folder).unwrap();
        assert!(torrent_path(&folder.to_string_lossy()).is_err());
        // Too large to be a torrent.
        let big = dir.0.join("big.torrent");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(crate::torrent::MAX_TORRENT + 1).unwrap();
        drop(f);
        assert_eq!(torrent_path(&big.to_string_lossy()), Err("too large to be a torrent"));
        // Relative, device, raw and control-character paths.
        let nul = format!("C:{}x{}.torrent", '\\', char::from(0));
        for bad in ["thing.torrent", r".\thing.torrent", r"\\.\PhysicalDrive0\x.torrent", r"\\?\C:\x.torrent", nul.as_str()] {
            assert!(torrent_path(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn links_still_open_add_and_batch() {
        assert_eq!(
            launched_from_args(&["C:/VoltGet.exe", "https://example.com/a.iso"]),
            Launched::Link("https://example.com/a.iso".into())
        );
        assert_eq!(
            launched_from_args(&["C:/VoltGet.exe", "https://example.com/a.iso", "https://example.com/b.zip"]),
            Launched::Links(vec!["https://example.com/a.iso".into(), "https://example.com/b.zip".into()])
        );
        assert_eq!(launched_from_args(&["C:/VoltGet.exe"]), Launched::Nothing);
        // Autostart's flag is not a link.
        assert_eq!(launched_from_args(&["C:/VoltGet.exe", "--startup"]), Launched::Nothing);
    }

    #[test]
    fn bounded() {
        let long = format!("https://example.com/{}", "a".repeat(MAX_URL_LEN));
        assert!(urls_from_args(&[long]).is_empty());
        let many: Vec<String> = (0..MAX_URLS + 50).map(|i| format!("https://example.com/{i}")).collect();
        assert_eq!(urls_from_args(&many).len(), MAX_URLS);
        assert!(urls_from_args::<&str>(&[]).is_empty());
    }

    #[test]
    fn queued_torrents_come_out_in_order_and_none_overwrites_another() {
        let q = Intents::default();
        let t0 = Instant::now();
        for i in 0..5 {
            assert!(q.push(Intent::Path(format!(r"C:\t\{i}.torrent")), t0));
        }
        assert!(q.push(Intent::Magnet(mag()), t0));
        for i in 0..5 {
            let next = q.take(t0).unwrap();
            assert_eq!(next.path.as_deref(), Some(format!(r"C:\t\{i}.torrent").as_str()));
            assert_eq!(next.waiting, 5 - i);
        }
        assert_eq!(q.take(t0).unwrap().magnet, Some(mag()));
        assert_eq!(q.take(t0), None);
    }

    #[test]
    fn the_queue_is_bounded_deduplicated_and_forgets() {
        let q = Intents::default();
        let t0 = Instant::now();
        assert!(q.push(Intent::Magnet(mag()), t0));
        assert!(q.push(Intent::Magnet(mag()), t0));
        assert_eq!(q.waiting(t0), 1);
        for i in 1..MAX_PENDING {
            assert!(q.push(Intent::Path(format!(r"C:\t\{i}.torrent")), t0));
        }
        assert!(!q.push(Intent::Path(r"C:\t\late.torrent".into()), t0));
        assert_eq!(q.waiting(t0), MAX_PENDING);
        // Not kept for ever.
        assert_eq!(q.waiting(t0 + PENDING_FOR), 0);
        assert_eq!(q.take(t0 + PENDING_FOR), None);
    }

    /// A launch that arrives while VoltGet is still starting is kept until
    /// it can be shown, not lost.
    #[test]
    fn before_ready_launches_wait_and_ready_reports_them() {
        let q = Intents::default();
        assert!(!q.is_ready());
        q.push(Intent::Magnet(mag()), Instant::now());
        assert!(q.mark_ready());
        assert!(q.is_ready());
        assert_eq!(q.take(Instant::now()).unwrap().magnet, Some(mag()));
        let empty = Intents::default();
        assert!(!empty.mark_ready());
    }
}
