// SPDX-License-Identifier: AGPL-3.0-only
//! The event journal: what happened to downloads, durable and bounded.
//!
//! One JSON object per line in daily segment files (`events-YYYYMMDD.jsonl`,
//! UTC days) under `state/journal`. Written by a task of its own: recording
//! an event is a `try_send` on a bounded channel, so no download ever waits
//! on the disk for it. If the channel is ever full the event is counted,
//! and the next one written says how many were lost; nothing blocks.
//!
//! Bounded two ways, both configurable: segments older than `max_days` go,
//! then the oldest segments while the total is over `max_bytes`. Applied at
//! start and whenever a new day's segment begins.
//!
//! What an event may say is limited on purpose: a kind, a download id, an
//! error code, and a short detail that has had every URL cut to its host
//! (`voltget_core::redact::urls`). No event carries a password, a cookie, a
//! token, a header or a full address.

use std::collections::VecDeque;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};

/// How much journal to keep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retention {
    pub max_days: u32,
    pub max_bytes: u64,
}

impl Default for Retention {
    fn default() -> Self {
        Self { max_days: 90, max_bytes: 64 * 1024 * 1024 }
    }
}

impl Retention {
    pub fn validated(self) -> Self {
        Self { max_days: self.max_days.clamp(1, 3650), max_bytes: self.max_bytes.clamp(1024 * 1024, 4 * 1024 * 1024 * 1024) }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    Created,
    Started,
    Paused,
    Resumed,
    Waiting,
    RetryScheduled,
    RetryStarted,
    SourceChanged,
    NetworkChanged,
    QuotaBlocked,
    ScheduleBlocked,
    VerificationStarted,
    VerificationFailed,
    Completed,
    Failed,
    Cancelled,
    Removed,
    ScanStateChanged,
    ExtractionStarted,
    ExtractionCompleted,
    ExtractionFailed,
    RuleApplied,
    ProviderUsed,
    /// It was removed with its files, and some of them stayed; `code` says
    /// why ([`crate::dto::KeptReason::code`]).
    FilesKept,
    /// An AI agent asked for something; `code` is what, `detail` how it went.
    AgentRequest,
    /// Written before the next event when events had to be dropped.
    Dropped,
}

/// One line of the journal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JournalEvent {
    /// One sequence for the whole journal, strictly increasing.
    pub seq: u64,
    pub at_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download: Option<u64>,
    pub kind: EventKind,
    /// A stable error or reason code, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// A short, redacted explanation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// What to read back.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct JournalQuery {
    pub download: Option<u64>,
    pub since_ms: Option<i64>,
    #[serde(default)]
    pub kinds: Vec<EventKind>,
    /// Newest first; at most this many (default 200, never above 5,000).
    pub limit: Option<usize>,
}

/// Size and span of what is kept.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct JournalStats {
    pub segments: usize,
    pub bytes: u64,
    pub oldest_day: Option<String>,
    pub dropped: u64,
}

const CHANNEL: usize = 8192;
const DETAIL_MAX: usize = 300;

enum Msg {
    Event(JournalEvent),
    Flush(oneshot::Sender<()>),
    Retention(Retention),
}

pub struct Journal {
    dir: PathBuf,
    tx: mpsc::Sender<Msg>,
    dropped: Arc<AtomicU64>,
}

impl Journal {
    /// Open the journal in `dir` and start its writer. Needs a Tokio runtime.
    pub fn open(dir: PathBuf, retention: Retention) -> Arc<Self> {
        let _ = std::fs::create_dir_all(&dir);
        let retention = retention.validated();
        enforce(&dir, retention, &today());
        let next = last_seq(&dir).map(|s| s + 1).unwrap_or(1);
        let (tx, rx) = mpsc::channel(CHANNEL);
        let dropped = Arc::new(AtomicU64::new(0));
        tokio::spawn(writer(dir.clone(), rx, retention, dropped.clone(), next));
        Arc::new(Self { dir, tx, dropped })
    }

    /// Record an event. Never blocks and never fails the caller.
    pub fn record(&self, download: Option<u64>, kind: EventKind, code: Option<&str>, detail: Option<&str>) {
        let event = JournalEvent {
            // Numbered by the writer, in the order written.
            seq: 0,
            at_ms: chrono::Utc::now().timestamp_millis(),
            download,
            kind,
            code: code.map(|c| c.chars().take(64).collect()),
            detail: detail.map(clean),
        };
        if self.tx.try_send(Msg::Event(event)).is_err() {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Wait until everything recorded so far is in the file (tests, shutdown).
    pub async fn flush(&self) {
        let (tx, rx) = oneshot::channel();
        if self.tx.send(Msg::Flush(tx)).await.is_ok() {
            let _ = rx.await;
        }
    }

    pub async fn set_retention(&self, retention: Retention) {
        let _ = self.tx.send(Msg::Retention(retention.validated())).await;
    }

    /// Read events back, newest first. Blocking file reads: call it from
    /// `spawn_blocking`.
    pub fn query(&self, q: &JournalQuery) -> Vec<JournalEvent> {
        query(&self.dir, q)
    }

    pub fn stats(&self) -> JournalStats {
        let segs = segments(&self.dir);
        JournalStats {
            segments: segs.len(),
            bytes: segs.iter().map(|(_, _, len)| len).sum(),
            oldest_day: segs.first().map(|(d, _, _)| d.clone()),
            dropped: self.dropped.load(Ordering::Relaxed),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

/// Redact every URL to its host, drop control characters, cap the length.
fn clean(detail: &str) -> String {
    let redacted = voltget_core::redact::urls(detail);
    let mut out: String = redacted.chars().filter(|c| !c.is_control()).take(DETAIL_MAX).collect();
    if redacted.chars().count() > DETAIL_MAX {
        out.push('…');
    }
    out
}

fn today() -> String {
    day_of(chrono::Utc::now().timestamp_millis())
}

fn day_of(at_ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(at_ms).unwrap_or_default().format("%Y%m%d").to_string()
}

fn segment_path(dir: &Path, day: &str) -> PathBuf {
    dir.join(format!("events-{day}.jsonl"))
}

/// Every segment, oldest first: (day, path, length).
fn segments(dir: &Path) -> Vec<(String, PathBuf, u64)> {
    let mut out: Vec<(String, PathBuf, u64)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let day = name.strip_prefix("events-")?.strip_suffix(".jsonl")?.to_string();
            (day.len() == 8 && day.bytes().all(|b| b.is_ascii_digit())).then(|| (day, e.path(), e.metadata().map(|m| m.len()).unwrap_or(0)))
        })
        .collect();
    out.sort();
    out
}

/// Drop segments past the retention. The current day's is never dropped.
fn enforce(dir: &Path, r: Retention, today: &str) {
    let cutoff = chrono::Utc::now() - chrono::Duration::days(i64::from(r.max_days));
    let cutoff = cutoff.format("%Y%m%d").to_string();
    let mut segs = segments(dir);
    segs.retain(|(day, path, _)| {
        if day.as_str() < cutoff.as_str() && day != today {
            let _ = std::fs::remove_file(path);
            false
        } else {
            true
        }
    });
    let mut total: u64 = segs.iter().map(|(_, _, l)| l).sum();
    for (day, path, len) in &segs {
        if total <= r.max_bytes || day == today {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            total -= len;
        }
    }
}

fn last_seq(dir: &Path) -> Option<u64> {
    // Read as bytes: a line torn inside a character must cost only itself,
    // not the numbering (which would start again at 1) or the file.
    for (_, path, _) in segments(dir).iter().rev() {
        let Ok(bytes) = std::fs::read(path) else { continue };
        let text = String::from_utf8_lossy(&bytes);
        if let Some(seq) = text.lines().rev().find_map(|l| serde_json::from_str::<JournalEvent>(l).ok()).map(|e| e.seq) {
            return Some(seq);
        }
    }
    None
}

async fn writer(dir: PathBuf, mut rx: mpsc::Receiver<Msg>, mut retention: Retention, dropped: Arc<AtomicU64>, mut next_seq: u64) {
    let mut open: Option<(String, std::io::BufWriter<std::fs::File>)> = None;
    let mut reported_dropped = 0u64;
    while let Some(first) = rx.recv().await {
        let mut batch = vec![first];
        while let Ok(m) = rx.try_recv() {
            batch.push(m);
            if batch.len() >= 1024 {
                break;
            }
        }
        let mut waiters = Vec::new();
        let mut lines: Vec<JournalEvent> = Vec::new();
        // A new retention is applied at once, not when the next day's
        // segment happens to open.
        let mut enforce_now = false;
        for m in batch {
            match m {
                Msg::Event(mut e) => {
                    let lost = dropped.load(Ordering::Relaxed);
                    if lost > reported_dropped {
                        lines.push(JournalEvent {
                            seq: next_seq,
                            at_ms: e.at_ms,
                            download: None,
                            kind: EventKind::Dropped,
                            code: None,
                            detail: Some(format!("{} events were not recorded", lost - reported_dropped)),
                        });
                        reported_dropped = lost;
                        next_seq += 1;
                    }
                    e.seq = next_seq;
                    next_seq += 1;
                    lines.push(e);
                }
                Msg::Flush(w) => waiters.push(w),
                Msg::Retention(r) => {
                    retention = r;
                    enforce_now = true;
                }
            }
        }
        let dir2 = dir.clone();
        let taken = open.take();
        let result = tokio::task::spawn_blocking(move || {
            if enforce_now {
                enforce(&dir2, retention, &today());
            }
            write_lines(&dir2, taken, lines, retention)
        })
        .await;
        open = result.ok().flatten();
        for w in waiters {
            let _ = w.send(());
        }
    }
    if let Some((_, mut f)) = open {
        let _ = f.flush();
    }
}

/// Open a segment to append to. A last line cut short (VoltGet stopped in
/// the middle of writing it) is ended first, so the next event starts a line
/// of its own instead of being lost inside the torn one.
fn open_segment(path: &Path) -> std::io::Result<std::fs::File> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::OpenOptions::new().create(true).read(true).append(true).open(path)?;
    let len = f.metadata()?.len();
    if len > 0 {
        let mut last = [0u8; 1];
        f.seek(SeekFrom::Start(len - 1))?;
        f.read_exact(&mut last)?;
        if last[0] != b'\n' {
            f.write_all(b"\n")?;
        }
    }
    Ok(f)
}

fn write_lines(
    dir: &Path,
    mut open: Option<(String, std::io::BufWriter<std::fs::File>)>,
    lines: Vec<JournalEvent>,
    retention: Retention,
) -> Option<(String, std::io::BufWriter<std::fs::File>)> {
    for e in lines {
        let day = day_of(e.at_ms);
        if open.as_ref().map(|(d, _)| d != &day).unwrap_or(true) {
            if let Some((_, mut f)) = open.take() {
                let _ = f.flush();
            }
            enforce(dir, retention, &day);
            let _ = std::fs::create_dir_all(dir);
            match open_segment(&segment_path(dir, &day)) {
                Ok(f) => open = Some((day, std::io::BufWriter::new(f))),
                Err(err) => {
                    tracing::warn!(error = %err, "the event journal could not be opened");
                    return None;
                }
            }
        }
        if let (Some((_, f)), Ok(line)) = (open.as_mut(), serde_json::to_string(&e)) {
            let _ = f.write_all(line.as_bytes());
            let _ = f.write_all(b"\n");
        }
    }
    if let Some((_, f)) = open.as_mut() {
        let _ = f.flush();
    }
    open
}

fn query(dir: &Path, q: &JournalQuery) -> Vec<JournalEvent> {
    let limit = q.limit.unwrap_or(200).clamp(1, 5000);
    let since_day = q.since_ms.map(day_of);
    // A cheap text test before parsing a line: a download's events carry
    // exactly this.
    let needle = q.download.map(|d| format!("\"download\":{d},"));
    let mut out: VecDeque<JournalEvent> = VecDeque::new();
    for (day, path, _) in segments(dir).iter().rev() {
        if since_day.as_ref().is_some_and(|s| day < s) {
            break;
        }
        let Ok(f) = std::fs::File::open(path) else { continue };
        let mut day_events = Vec::new();
        for line in std::io::BufReader::new(f).split(b'\n').map_while(Result::ok) {
            let line = String::from_utf8_lossy(&line);
            if needle.as_ref().is_some_and(|n| !line.contains(n.as_str())) {
                continue;
            }
            let Ok(e) = serde_json::from_str::<JournalEvent>(&line) else { continue };
            if q.since_ms.is_some_and(|s| e.at_ms < s) || (!q.kinds.is_empty() && !q.kinds.contains(&e.kind)) {
                continue;
            }
            if q.download.is_some() && e.download != q.download {
                continue;
            }
            day_events.push(e);
        }
        for e in day_events.into_iter().rev() {
            out.push_back(e);
            if out.len() >= limit {
                return out.into();
            }
        }
    }
    out.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("voltget-journal-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[tokio::test]
    async fn events_come_back_newest_first_filtered_by_download() {
        let dir = scratch("basic");
        let j = Journal::open(dir.clone(), Retention::default());
        j.record(Some(1), EventKind::Created, None, None);
        j.record(Some(2), EventKind::Created, None, None);
        j.record(Some(1), EventKind::Failed, Some("http_404"), Some("https://user:pw@cdn.example.com/path?token=secret said 404"));
        j.flush().await;
        let mine = j.query(&JournalQuery { download: Some(1), ..Default::default() });
        assert_eq!(mine.iter().map(|e| e.kind).collect::<Vec<_>>(), vec![EventKind::Failed, EventKind::Created]);
        assert!(mine[0].seq > mine[1].seq);
        let detail = mine[0].detail.as_deref().unwrap();
        assert!(!detail.contains("secret") && !detail.contains("pw") && !detail.contains("path"), "{detail}");
        assert!(detail.contains("cdn.example.com"));
        let failures = j.query(&JournalQuery { kinds: vec![EventKind::Failed], ..Default::default() });
        assert_eq!(failures.len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn the_sequence_carries_on_across_a_restart() {
        let dir = scratch("restart");
        let j = Journal::open(dir.clone(), Retention::default());
        j.record(None, EventKind::NetworkChanged, None, None);
        j.record(None, EventKind::NetworkChanged, None, None);
        j.flush().await;
        let last = j.query(&JournalQuery::default())[0].seq;
        drop(j);
        let j = Journal::open(dir.clone(), Retention::default());
        j.record(None, EventKind::NetworkChanged, None, None);
        j.flush().await;
        assert_eq!(j.query(&JournalQuery::default())[0].seq, last + 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn old_and_oversized_segments_are_dropped_but_not_today() {
        let dir = scratch("retention");
        std::fs::create_dir_all(&dir).unwrap();
        // A segment far past 90 days, and two recent ones of 2 MiB each.
        std::fs::write(segment_path(&dir, "20000101"), b"{}\n").unwrap();
        let recent = |days: i64| (chrono::Utc::now() - chrono::Duration::days(days)).format("%Y%m%d").to_string();
        std::fs::write(segment_path(&dir, &recent(3)), vec![b'x'; 2 * 1024 * 1024]).unwrap();
        std::fs::write(segment_path(&dir, &recent(2)), vec![b'x'; 2 * 1024 * 1024]).unwrap();
        let j = Journal::open(dir.clone(), Retention { max_days: 90, max_bytes: 3 * 1024 * 1024 });
        j.record(None, EventKind::NetworkChanged, None, None);
        j.flush().await;
        let days: Vec<String> = segments(&dir).into_iter().map(|(d, _, _)| d).collect();
        assert_eq!(days, vec![recent(2), today()], "the ancient one by age, the oldest recent one by size");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Found by the B17 scale test: a shorter retention used to wait for the
    /// next day's segment before anything was dropped.
    #[tokio::test]
    async fn a_shorter_retention_drops_old_segments_at_once() {
        let dir = scratch("shorter");
        std::fs::create_dir_all(&dir).unwrap();
        let ago = |days: i64| (chrono::Utc::now() - chrono::Duration::days(days)).format("%Y%m%d").to_string();
        for d in [30, 20, 10, 5] {
            std::fs::write(segment_path(&dir, &ago(d)), b"{}
").unwrap();
        }
        let j = Journal::open(dir.clone(), Retention::default());
        j.record(None, EventKind::NetworkChanged, None, None);
        j.flush().await;
        assert_eq!(segments(&dir).len(), 5);
        j.set_retention(Retention { max_days: 7, max_bytes: 64 * 1024 * 1024 }).await;
        j.flush().await;
        let days: Vec<String> = segments(&dir).into_iter().map(|(d, _, _)| d).collect();
        assert_eq!(days, vec![ago(5), today()]);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Found by the B18 migration test: the first event after a torn last
    /// line was appended to it and lost with it.
    #[tokio::test]
    async fn an_event_after_a_torn_last_line_is_kept() {
        let dir = scratch("torn");
        std::fs::create_dir_all(&dir).unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        std::fs::write(segment_path(&dir, &today()), format!("{{\"seq\":1,\"at_ms\":{now},\"kind\":\"created\"}}\n{{\"seq\":")).unwrap();
        let j = Journal::open(dir.clone(), Retention::default());
        j.record(Some(4), EventKind::Completed, None, None);
        j.flush().await;
        let all = j.query(&JournalQuery::default());
        assert_eq!(all.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![2, 1]);
        assert_eq!(all[0].download, Some(4));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Found by the B21 docs review: a line torn inside a character made the
    /// whole file unreadable, and the numbering started again at 1.
    #[tokio::test]
    async fn a_line_torn_inside_a_character_costs_only_itself() {
        let dir = scratch("utf8");
        std::fs::create_dir_all(&dir).unwrap();
        let now = chrono::Utc::now().timestamp_millis();
        let mut bytes = format!("{{\"seq\":7,\"at_ms\":{now},\"kind\":\"created\"}}\n").into_bytes();
        bytes.extend_from_slice(b"{\"seq\":8,\"detail\":\"caf\xe2\x82");
        std::fs::write(segment_path(&dir, &today()), bytes).unwrap();
        let j = Journal::open(dir.clone(), Retention::default());
        j.record(Some(1), EventKind::Completed, None, None);
        j.flush().await;
        let all = j.query(&JournalQuery::default());
        assert_eq!(all.iter().map(|e| e.seq).collect::<Vec<_>>(), vec![8, 7]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_damaged_line_costs_only_itself() {
        let dir = scratch("damaged");
        let j = Journal::open(dir.clone(), Retention::default());
        j.record(Some(7), EventKind::Created, None, None);
        j.flush().await;
        let mut f = std::fs::OpenOptions::new().append(true).open(segment_path(&dir, &today())).unwrap();
        f.write_all(b"{not json\n").unwrap();
        drop(f);
        j.record(Some(7), EventKind::Completed, None, None);
        j.flush().await;
        assert_eq!(j.query(&JournalQuery { download: Some(7), ..Default::default() }).len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_long_detail_is_cut() {
        let s = clean(&"a".repeat(1000));
        assert!(s.chars().count() <= DETAIL_MAX + 1);
        assert!(!clean("line\nbreak\u{7}").contains('\n'));
    }
}
