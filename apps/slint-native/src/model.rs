// SPDX-License-Identifier: AGPL-3.0-only
//! What a download looks like in a list: the renderer's `model/status.ts`,
//! `model/source.ts`, `ui/FileKindIcon.tsx` and `ui/SegmentedProgress.tsx`
//! logic, over the Core's own DTOs. Pure: no window, no Core.

use serde_json::Value;
use voltget_app_api::{DownloadState, DownloadSummary, TorrentPhase};

use crate::i18n::I18n;

/// Status keys of `status.ts`, with what the list shows for each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    NeedsConfirmation,
    Starting,
    FetchingMetadata,
    Downloading,
    WaitingPeers,
    PreparingRemotely,
    Retrying,
    Verifying,
    Merging,
    Converting,
    CheckingFile,
    Checking,
    Waiting,
    RetryWait,
    Offline,
    Scheduled,
    QuotaWait,
    LoginWait,
    Queued,
    /// Pause was pressed and the Core still runs it: its final save to disk
    /// (on a slow disk, seconds) before it is Paused (`crate::pausing`).
    Pausing,
    Paused,
    PausedRestart,
    Failed,
    Cancelled,
    Seeding,
    SeedWaiting,
    Completed,
    Scanning,
    Threat,
    ScanUnverified,
    ArchiveReady,
    ArchiveReading,
    Extracting,
    ArchivePassword,
    ExtractFailed,
    ExtractInterrupted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Active = 0,
    Ok = 1,
    Warn = 2,
    Error = 3,
    Neutral = 4,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Bucket {
    Active,
    Queued,
    Paused,
    Completed,
    Failed,
    Seeding,
}

pub struct Def {
    pub label: &'static str,
    /// Index into `Icons.status()` (main.slint).
    pub icon: i32,
    pub tone: Tone,
    pub bucket: Bucket,
    pub indeterminate: bool,
}

impl Status {
    pub fn def(self) -> Def {
        use Bucket as B;
        use Status::*;
        use Tone::*;
        let d = |label, icon, tone, bucket, indeterminate| Def { label, icon, tone, bucket, indeterminate };
        match self {
            NeedsConfirmation => d("status.needsConfirmation", 14, Warn, B::Queued, false),
            Starting => d("status.starting", 1, Active, B::Active, true),
            FetchingMetadata => d("status.fetchingMetadata", 15, Active, B::Active, true),
            Downloading => d("status.downloading", 0, Active, B::Active, false),
            WaitingPeers => d("status.waitingPeers", 16, Warn, B::Active, false),
            PreparingRemotely => d("status.preparingRemotely", 17, Active, B::Active, true),
            Retrying => d("status.retrying", 2, Warn, B::Active, false),
            Verifying => d("status.verifying", 3, Active, B::Active, true),
            Merging => d("media.phase.merging", 1, Active, B::Active, true),
            Converting => d("media.phase.converting", 1, Active, B::Active, false),
            CheckingFile => d("media.phase.verifying", 3, Active, B::Active, true),
            Checking => d("status.checking", 3, Active, B::Active, false),
            Waiting => d("status.waiting", 4, Neutral, B::Queued, false),
            RetryWait => d("status.retryWait", 2, Warn, B::Queued, false),
            Offline => d("status.offline", 5, Warn, B::Queued, false),
            Scheduled => d("status.scheduled", 6, Neutral, B::Queued, false),
            QuotaWait => d("status.quotaWait", 7, Warn, B::Queued, false),
            LoginWait => d("status.loginWait", 8, Warn, B::Queued, false),
            Queued => d("status.queued", 9, Neutral, B::Queued, false),
            // still running, so in the Active bucket until the Core says Paused
            Pausing => d("status.pausing", 10, Warn, B::Active, false),
            Paused => d("status.paused", 10, Warn, B::Paused, false),
            PausedRestart => d("status.pausedRestart", 10, Warn, B::Paused, false),
            Failed => d("status.failed", 12, Error, B::Failed, false),
            Cancelled => d("status.cancelled", 13, Neutral, B::Failed, false),
            Seeding => d("status.seeding", 18, Ok, B::Seeding, false),
            SeedWaiting => d("status.seedWaiting", 4, Neutral, B::Seeding, false),
            Completed => d("status.completed", 11, Ok, B::Completed, false),
            Scanning => d("status.scanning", 19, Active, B::Completed, true),
            Threat => d("status.threat", 20, Error, B::Completed, false),
            ScanUnverified => d("status.scanUnverified", 21, Warn, B::Completed, false),
            ArchiveReady => d("status.archiveReady", 22, Ok, B::Completed, false),
            ArchiveReading => d("status.archiveReading", 15, Active, B::Completed, true),
            Extracting => d("status.extracting", 23, Active, B::Completed, false),
            ArchivePassword => d("status.archivePassword", 24, Warn, B::Completed, false),
            ExtractFailed => d("status.extractFailed", 25, Error, B::Completed, false),
            ExtractInterrupted => d("status.extractInterrupted", 26, Warn, B::Completed, false),
        }
    }

    pub fn can_pause(self) -> bool {
        use Status::*;
        matches!(
            self,
            NeedsConfirmation
                | Starting
                | FetchingMetadata
                | Downloading
                | WaitingPeers
                | PreparingRemotely
                | Retrying
                | Verifying
                | Merging
                | Converting
                | CheckingFile
                | Checking
                | Waiting
                | RetryWait
                | Offline
                | Scheduled
                | QuotaWait
                | LoginWait
                | Queued
        )
    }

    pub fn can_resume(self) -> bool {
        use Status::*;
        matches!(self, Queued | Paused | PausedRestart | Failed)
    }

    pub fn can_cancel(self) -> bool {
        // a cancel outranks a pause under way (app-api `pause`)
        self.can_pause() || matches!(self, Status::Pausing | Status::Paused | Status::PausedRestart | Status::Failed)
    }
}

fn s(v: Option<Value>) -> String {
    match v {
        Some(Value::String(s)) => s,
        _ => String::new(),
    }
}

fn field(v: &Option<impl serde::Serialize>, key: &str) -> String {
    v.as_ref().and_then(|x| serde_json::to_value(x).ok()).and_then(|x| x.get(key).cloned()).map(|x| s(Some(x))).unwrap_or_default()
}

/// `statusOf` (status.ts), with the media phase the Core last reported and
/// whether the user's Pause is under way (`crate::pausing`).
pub fn status_of(d: &DownloadSummary, media_phase: Option<&str>) -> Status {
    status_with(d, media_phase, crate::pausing::is_asked(d.id.0))
}

/// [`status_of`] with the Pause mark given (`pausing`): pure.
pub fn status_with(d: &DownloadSummary, media_phase: Option<&str>, pausing: bool) -> Status {
    use Status::*;
    if d.hold.is_some() {
        return NeedsConfirmation;
    }
    if crate::pausing::shows(pausing, d.state) {
        return Pausing;
    }
    if d.state == DownloadState::Completed && d.scan.is_some() {
        let st = field(&d.scan, "state");
        let ex = field(&d.scan, "extracted");
        if st == "threat" || ex == "threat" {
            return Threat;
        }
        if matches!(st.as_str(), "queued" | "scanning") || matches!(ex.as_str(), "queued" | "scanning") {
            return Scanning;
        }
        if matches!(st.as_str(), "failed" | "interrupted" | "changed") {
            return ScanUnverified;
        }
    }
    // read from the summary's own fields: a torrent's status is asked on every
    // progress event, and its summary is never serialised for it (batch 2 review)
    let torrent_phase = d.torrent.as_ref().map(|t| t.phase);
    if d.state == DownloadState::Completed {
        if let Some(t) = d.torrent.as_ref() {
            if t.phase == TorrentPhase::Seeding {
                return Seeding;
            }
            if t.seed_waiting {
                return SeedWaiting;
            }
        }
    }
    if d.state == DownloadState::Completed && d.archive.is_some() {
        match field(&d.archive, "state").as_str() {
            "pending" => return ArchiveReady,
            "inspecting" => return ArchiveReading,
            "extracting" | "cancelling" => return Extracting,
            "waiting_for_password" => return ArchivePassword,
            "failed" => return ExtractFailed,
            "interrupted" => return ExtractInterrupted,
            _ => {}
        }
    }
    let running = matches!(d.state, DownloadState::Downloading | DownloadState::Probing);
    if d.debrid.is_some() && running {
        match field(&d.debrid, "phase").as_str() {
            "submitting" | "fetching_metadata" => return FetchingMetadata,
            "preparing_remotely" => return PreparingRemotely,
            _ => {}
        }
    }
    if let (Some(phase), true) = (torrent_phase, running) {
        return match phase {
            TorrentPhase::FetchingMetadata => FetchingMetadata,
            TorrentPhase::Checking => Checking,
            TorrentPhase::WaitingForPeers => WaitingPeers,
            _ => Downloading,
        };
    }
    match d.state {
        DownloadState::Probing => Starting,
        DownloadState::Downloading => {
            if d.retrying {
                Retrying
            } else {
                Downloading
            }
        }
        DownloadState::Verifying => match media_phase {
            Some("merging") => Merging,
            Some("converting") => Converting,
            Some(_) => CheckingFile,
            None => Verifying,
        },
        DownloadState::Queued => match d.waiting.as_ref().and_then(|w| serde_json::to_value(w).ok()).map(|v| s(Some(v))).as_deref() {
            Some("retrying") => RetryWait,
            Some("offline") => Offline,
            Some("scheduled") => Scheduled,
            Some("quota") => QuotaWait,
            Some("credentials") => LoginWait,
            Some(_) => Waiting,
            None => Queued,
        },
        DownloadState::Paused => {
            if d.restarts_on_resume {
                PausedRestart
            } else {
                Paused
            }
        }
        DownloadState::Completed => Completed,
        DownloadState::Failed => Failed,
        DownloadState::Cancelled => Cancelled,
    }
}

/// FileKindIcon: 0 file 1 archive 2 video 3 audio 4 text 5 pdf 6 image 7 box 8 cog.
pub fn file_kind(name: &str, category: &str) -> i32 {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match category {
        "archives" => 1,
        "video" => 2,
        "audio" => 3,
        "documents" => {
            if ext == "pdf" {
                5
            } else {
                4
            }
        }
        "images" => 6,
        "applications" => {
            if matches!(ext.as_str(), "iso" | "img" | "dmg" | "vhd" | "vhdx") {
                7
            } else {
                8
            }
        }
        _ => 0,
    }
}

/// Protocol group for the type filter: web, media, torrent.
pub fn protocol_group(d: &DownloadSummary) -> &'static str {
    if d.torrent.is_some() || d.url.starts_with("magnet:") {
        "torrent"
    } else if d.media.is_some() {
        "media"
    } else {
        "web"
    }
}

/// `segmentsOf` (SegmentedProgress.tsx): each slice's committed share.
pub fn segments(fraction: Option<f64>, map: Option<&[u8]>, n: usize) -> Vec<f32> {
    const RANGE_ACTIVE: u8 = 0x80;
    const PARTIAL_MAX: f64 = 0.99;
    if let Some(map) = map.filter(|m| !m.is_empty()) {
        let m = map.len() as f64;
        let mut out = Vec::with_capacity(n);
        let mut partial = Vec::with_capacity(n);
        for i in 0..n {
            let lo = i as f64 * m / n as f64;
            let hi = (i + 1) as f64 * m / n as f64;
            let mut sum = 0.0;
            let mut part = false;
            let mut j = lo.floor() as usize;
            while (j as f64) < hi.ceil().min(m) {
                let w = hi.min(j as f64 + 1.0) - lo.max(j as f64);
                if w > 0.0 {
                    let v = ((map[j] & !RANGE_ACTIVE) as f64).min(100.0);
                    sum += w * v;
                    if v > 0.0 && v < 100.0 {
                        part = true;
                    }
                }
                j += 1;
            }
            let fill = sum / ((hi - lo) * 100.0);
            out.push(if fill > 1.0 - 1e-9 { 1.0 } else { fill });
            partial.push(part);
        }
        if let Some(f) = fraction.filter(|f| f.is_finite()) {
            let missing = f.clamp(0.0, 1.0) * n as f64 - out.iter().sum::<f64>();
            let room: Vec<f64> = out.iter().zip(&partial).map(|(s, p)| if *p { (PARTIAL_MAX - s).max(0.0) } else { 0.0 }).collect();
            let total: f64 = room.iter().sum();
            if missing > 1e-9 && total > 0.0 {
                let share = (missing / total).min(1.0);
                for (s, r) in out.iter_mut().zip(room) {
                    *s += r * share;
                }
            }
        }
        return out.into_iter().map(|x| x as f32).collect();
    }
    let f = fraction.unwrap_or(0.0).clamp(0.0, 1.0);
    (0..n).map(|i| (f * n as f64 - i as f64).clamp(0.0, 1.0) as f32).collect()
}

/// Where a download that is not Completed stops: every byte can be in (a
/// torrent's last pieces verified while it still flushes, syncs and saves its
/// resume data; an HTTP body before its check) while the job is not done, so
/// it reads 99.9 %, never 100 %.
pub const ALMOST_WHOLE: f64 = 0.9999;

/// The committed fraction, when there is a total: 1 only once Completed.
pub fn fraction(d: &DownloadSummary) -> Option<f64> {
    if d.state == DownloadState::Completed {
        return Some(1.0);
    }
    d.total_bytes.filter(|t| *t > 0).map(|t| (d.downloaded_bytes as f64 / t as f64).clamp(0.0, ALMOST_WHOLE))
}

/// The source's name and its health (`source.ts`): (name, short health, long
/// health, health icon index for `Icons.health`, tone, alone).
pub struct SourceView {
    pub name: String,
    pub short: String,
    pub long: String,
    pub icon: i32,
    pub tone: Tone,
    pub alone: bool,
}

/// Round 97 (G12): a progress event's source, as it is now (a probe done, a
/// network refreshing or verifying its link), replaces the summary's. The
/// summary was read at the last state change, often while Probing, and a run
/// goes on to Downloading without one: its Source read "Resolving..." to the end.
pub fn take_progress_source(d: &mut DownloadSummary, p: &voltget_app_api::DownloadProgress) {
    if let Some(s) = &p.source {
        d.source = s.clone();
    }
}

/// A-03: a progress event's capture (a live stream being recorded, and what it holds) replaces the summary's: a
/// recording starts with no state change, so nothing else says that the download is one. It has no size to reach,
/// whatever was read before (the playlist's own); call this once the event's size is taken.
pub fn take_progress_capture(d: &mut DownloadSummary, p: &voltget_app_api::DownloadProgress) {
    if p.capture.is_some() {
        d.capture = p.capture;
        d.total_bytes = None;
    }
}

pub fn source_view(d: &DownloadSummary, t: &I18n) -> SourceView {
    let v = serde_json::to_value(&d.source).unwrap_or(Value::Null);
    let origin = v.get("origin").and_then(Value::as_str).unwrap_or("site");
    let health = v.get("health").and_then(Value::as_str).unwrap_or("pending");
    let name = v
        .get("label")
        .and_then(Value::as_str)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| t.s(&format!("source.origin.{origin}")));
    let (key, icon, tone, alone): (Option<&str>, i32, Tone, bool) = match health {
        "resolving" => (Some("source.health.resolving"), 2, Tone::Active, false),
        "refreshing" => (Some("source.health.refreshing"), 3, Tone::Active, false),
        "verifying" => (Some("source.health.verifying"), 4, Tone::Active, false),
        // A-04: it answered the probe, or gave the bytes: nothing about the file's contents, so no green and no check
        "verified" => (Some("source.health.verified"), 1, Tone::Neutral, false),
        "waiting_sign_in" => (Some("source.health.waitingSignIn"), 5, Tone::Warn, false),
        "sign_in_required" => (Some("source.health.signInRequired"), 5, Tone::Warn, false),
        "unavailable" => (Some("source.health.unavailable"), 6, Tone::Error, true),
        "mismatch" => (Some("source.health.mismatch"), 7, Tone::Error, true),
        _ => (None, 0, Tone::Neutral, false),
    };
    let long = key.map(|k| t.s(k)).unwrap_or_default();
    let short = if health == "verified" { t.s("source.healthShort.verified") } else { long.clone() };
    // the name is a <bdi> (dir="auto"): its own first letter sets its direction ("HTTP مباشر" reads left to
    // right), not the page's right-to-left mark
    let name = name.trim_start_matches('\u{200F}').to_string();
    SourceView { name, short, long, icon, tone, alone }
}

/// The ETA column (`etaText`): the time left while running, else nothing.
pub fn eta_text(d: &DownloadSummary, t: &I18n, st: Status) -> String {
    // pausing: it is stopping, not going on to an end
    if st.def().bucket != Bucket::Active || st == Status::Pausing {
        return String::new();
    }
    d.eta_seconds.map(|s| t.duration(s)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segments_follow_the_fraction_without_a_map() {
        let s = segments(Some(0.5), None, 4);
        assert_eq!(s, vec![1.0, 1.0, 0.0, 0.0]);
        let s = segments(Some(1.0), None, 13);
        assert!(s.iter().all(|f| *f == 1.0));
    }

    #[test]
    fn a_map_fills_slices_by_their_committed_share() {
        let map = [100u8, 100, 50, 0];
        let s = segments(Some(0.625), Some(&map), 2);
        assert_eq!(s[0], 1.0);
        assert!(s[1] > 0.2 && s[1] < 0.3);
    }

    fn summary(state: &str, done: u64, total: Option<u64>) -> DownloadSummary {
        serde_json::from_value(serde_json::json!({
            "id": 1, "url": "magnet:?xt=urn:btih:abc", "file_name": "x", "destination": "C:\\x", "state": state, "total_bytes": total,
            "downloaded_bytes": done, "speed_bps": 0, "eta_seconds": null, "created_at_unix": 0, "error": null
        }))
        .expect("a summary")
    }

    #[test]
    fn only_a_completed_download_is_whole() {
        let t = I18n::new("en");
        // every byte verified while the job still flushes, syncs and saves (torrent G3), or before an HTTP check
        let d = summary("downloading", 4096, Some(4096));
        let f = fraction(&d).expect("a total");
        assert!(f < 1.0);
        assert_eq!(t.percent(f), "99.9%");
        // more than the total counted still stays below whole while not Completed
        let d = summary("downloading", 5000, Some(4096));
        assert_eq!(t.percent(fraction(&d).expect("a total")), "99.9%");
        let d = summary("verifying", 4096, Some(4096));
        assert_eq!(t.percent(fraction(&d).expect("a total")), "99.9%");
        // Completed is whole, with or without the bytes counted
        assert_eq!(fraction(&summary("completed", 4096, Some(4096))), Some(1.0));
        assert_eq!(fraction(&summary("completed", 0, None)), Some(1.0));
        assert_eq!(t.percent(1.0), "100%");
        // no total yet (a magnet link before its metadata): no fraction, a dash on screen
        assert_eq!(fraction(&summary("downloading", 1000, None)), None);
        assert_eq!(fraction(&summary("downloading", 0, Some(0))), None);
        // small progress shows: 40 MB of 10 GB, 16 KB of 100 GB
        let d = summary("downloading", 40 << 20, Some(10 << 30));
        assert_eq!(t.percent(fraction(&d).expect("a total")), "0.3%");
        let d = summary("downloading", 16 << 10, Some(100 << 30));
        assert_eq!(t.percent(fraction(&d).expect("a total")), "<0.1%");
        let d = summary("downloading", 0, Some(100 << 30));
        assert_eq!(t.percent(fraction(&d).expect("a total")), "0%");
    }

    /// A-04: the Source column showed a green shield and "Verified" as soon as the server had answered the probe, and
    /// beside every finished download: read as a file that was verified, which nothing had done. A source that
    /// answered is said to have answered, in the neutral colour, with an icon that is no check, in every language.
    /// Green stays for what was compared or is done (a checksum, a torrent's pieces, a clean scan, Completed).
    #[test]
    fn a_source_that_answered_never_reads_as_a_file_that_was_verified() {
        // each language's words for "verified" and "checked", as this label had them
        let words: &[(&'static str, &[&str])] = &[
            ("en", &["verif", "check"]), ("ar-EG", &["تأكد"]), ("ar", &["تحقق"]), ("fr", &["vérifi"]), ("de", &["prüf", "verifiz"]),
            ("es", &["verific"]), ("pt-BR", &["verific"]), ("it", &["verific"]), ("tr", &["doğrula"]), ("ru", &["провер"]),
            ("uk", &["перевір"]), ("pl", &["weryfik"]), ("nl", &["verifieerd"]), ("cs", &["ověř"]), ("ro", &["verific"]),
            ("el", &["επαληθε"]), ("fa", &["تأیید"]), ("hi", &["सत्यापित"]), ("id", &["verifikasi"]), ("vi", &["xác minh"]),
            ("th", &["ตรวจสอบ"]), ("ja", &["検証"]), ("ko", &["검증"]), ("zh-CN", &["验证"]), ("zh-TW", &["驗證"]),
        ];
        assert_eq!(words.iter().map(|(l, _)| *l).collect::<Vec<_>>(), crate::i18n::SUPPORTED);
        for (locale, words) in words.iter().copied() {
            let t = I18n::new(locale);
            for state in ["downloading", "paused", "completed"] {
                let mut d = summary(state, 10, Some(100));
                d.source = serde_json::from_value(serde_json::json!({ "label": "example.com", "origin": "site", "health": "verified" })).expect("a source");
                let v = source_view(&d, &t);
                assert_eq!(v.tone, Tone::Neutral, "{locale} {state}: no colour of success for an answer");
                for said in [&v.short, &v.long] {
                    let low = said.to_lowercase();
                    assert!(!said.is_empty() && !words.iter().any(|w| low.contains(w)), "{locale} {state}: \"{said}\" reads as a file that was verified");
                }
            }
        }
        // no health of a source has a check mark, and the completion window starts from no green either
        let ui = include_str!("../ui/main.slint").replace("\r\n", "\n");
        let icons = &ui[ui.find("    public pure function health(i: int) -> image {").expect("the health icons")..];
        let icons = &icons[..icons.find("\n    }\n").expect("their end")];
        assert!(!icons.contains("check"), "{icons}");
        assert!(!include_str!("../ui/progress.slint").contains("in property <int> health-tone: 1;"), "green before anything is known");
    }

    #[test]
    fn a_pause_under_way_reads_pausing_and_cannot_be_pressed_again() {
        let t = I18n::new("en");
        let mut d = summary("downloading", 1000, Some(4096));
        d.torrent = None;
        d.url = "https://example.test/a.bin".into();
        d.eta_seconds = Some(30);
        assert_eq!(status_with(&d, None, false), Status::Downloading);
        let st = status_with(&d, None, true);
        assert_eq!(st, Status::Pausing);
        assert_eq!(t.s(st.def().label), "Pausing");
        assert_eq!(st.def().bucket, Bucket::Active, "still running until the Core says Paused");
        assert!(!st.can_pause() && !st.can_resume(), "neither Pause again nor Resume");
        assert!(st.can_cancel(), "a cancel outranks a pause under way");
        assert_eq!(eta_text(&d, &t, st), "", "no time left while it stops");
        assert_eq!(eta_text(&d, &t, Status::Downloading), t.duration(30));
        // finishing or probing, the same
        for s in ["verifying", "probing"] {
            assert_eq!(status_with(&summary(s, 0, None), None, true), Status::Pausing, "{s}");
        }
        // once the Core says Paused (or anything not running), the mark is moot
        for (s, want) in [("paused", Status::Paused), ("queued", Status::Queued), ("completed", Status::Completed), ("cancelled", Status::Cancelled)] {
            assert_eq!(status_with(&summary(s, 0, None), None, true), want, "{s}");
        }
    }
}
