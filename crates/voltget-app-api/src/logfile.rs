// SPDX-License-Identifier: AGPL-3.0-only
//! The log file (B6): what `tracing` records, as JSON lines, redacted,
//! rotated daily and bounded. See `docs/OBSERVABILITY.md`.
//!
//! One line per event: time, level, subsystem (the `tracing` target) and
//! the event's fields. Before a line is written, every URL in it is cut to
//! its host (`voltget_core::redact::urls`) and every field whose name says
//! it is a secret (cookie, authorization, password, token, secret) is
//! replaced. Files are `voltget-YYYYMMDD.log` (UTC days); the oldest go
//! first once they are older than the retention or the folder is over its
//! size. Nothing is written until the folder is set: the subscriber starts
//! before the app knows where its data lives.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::{Map, Value};
use tracing::field::{Field, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

/// The most the log folder may hold.
pub const MAX_BYTES: u64 = 50 * 1024 * 1024;
/// The most one day's file may hold. Today's file is never pruned, so a
/// runaway day stops here rather than filling the folder.
pub const MAX_DAY_BYTES: u64 = MAX_BYTES / 2;
const SECRET_NAMES: &[&str] = &["cookie", "authorization", "password", "passwd", "token", "secret", "credential"];

pub struct LogSink {
    dir: OnceLock<PathBuf>,
    max_days: std::sync::atomic::AtomicU32,
    /// Today's file: its day, the writer and how many bytes it holds.
    open: Mutex<Option<(String, std::io::BufWriter<std::fs::File>, u64)>>,
}

impl LogSink {
    pub fn new() -> Arc<Self> {
        Arc::new(Self { dir: OnceLock::new(), max_days: std::sync::atomic::AtomicU32::new(14), open: Mutex::new(None) })
    }

    /// Where to write from now on, and how many days to keep (1 to 365).
    pub fn set_dir(&self, dir: PathBuf, max_days: u32) {
        let _ = std::fs::create_dir_all(&dir);
        self.max_days.store(max_days.clamp(1, 365), std::sync::atomic::Ordering::Relaxed);
        let _ = self.dir.set(dir);
        if let Some(d) = self.dir.get() {
            prune(d, self.max_days.load(std::sync::atomic::Ordering::Relaxed), &today());
        }
    }

    pub fn dir(&self) -> Option<&Path> {
        self.dir.get().map(PathBuf::as_path)
    }

    fn write_line(&self, line: &str) {
        let Some(dir) = self.dir.get() else { return };
        let day = today();
        let mut open = self.open.lock().unwrap_or_else(|e| e.into_inner());
        if open.as_ref().map(|(d, _, _)| d != &day).unwrap_or(true) {
            if let Some((_, mut f, _)) = open.take() {
                let _ = f.flush();
            }
            prune(dir, self.max_days.load(std::sync::atomic::Ordering::Relaxed), &day);
            match std::fs::OpenOptions::new().create(true).append(true).open(dir.join(format!("voltget-{day}.log"))) {
                Ok(f) => {
                    let held = f.metadata().map(|m| m.len()).unwrap_or(0);
                    *open = Some((day, std::io::BufWriter::new(f), held));
                }
                Err(_) => return,
            }
        }
        if let Some((_, f, held)) = open.as_mut() {
            if *held >= MAX_DAY_BYTES {
                return;
            }
            let full = *held + line.len() as u64 + 1 >= MAX_DAY_BYTES;
            let text = if full { "{\"level\":\"WARN\",\"target\":\"voltget::log\",\"message\":\"the log file is full for today; nothing more is written until tomorrow\"}" } else { line };
            let _ = f.write_all(text.as_bytes());
            let _ = f.write_all(b"\n");
            let _ = f.flush();
            *held = if full { MAX_DAY_BYTES } else { *held + text.len() as u64 + 1 };
        }
    }
}

fn today() -> String {
    chrono::Utc::now().format("%Y%m%d").to_string()
}

/// Remove log files past the days kept, then the oldest while the folder
/// is over [`MAX_BYTES`]. Today's is never removed.
fn prune(dir: &Path, max_days: u32, today: &str) {
    let cutoff = (chrono::Utc::now() - chrono::Duration::days(i64::from(max_days))).format("%Y%m%d").to_string();
    let mut files: Vec<(String, PathBuf, u64)> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let day = name.strip_prefix("voltget-")?.strip_suffix(".log")?.to_string();
            (day.len() == 8 && day.bytes().all(|b| b.is_ascii_digit())).then(|| (day, e.path(), e.metadata().map(|m| m.len()).unwrap_or(0)))
        })
        .collect();
    files.sort();
    files.retain(|(day, path, _)| {
        if day.as_str() < cutoff.as_str() && day != today {
            let _ = std::fs::remove_file(path);
            false
        } else {
            true
        }
    });
    let mut total: u64 = files.iter().map(|f| f.2).sum();
    for (day, path, len) in &files {
        if total <= MAX_BYTES || day == today {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            total -= len;
        }
    }
}

/// The `tracing` layer that writes to a [`LogSink`].
pub struct JsonLayer {
    sink: Arc<LogSink>,
}

pub fn layer(sink: Arc<LogSink>) -> JsonLayer {
    JsonLayer { sink }
}

struct Fields(Map<String, Value>);

fn secret_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    SECRET_NAMES.iter().any(|s| n.contains(s))
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        let v = if secret_name(field.name()) { "[redacted]".to_string() } else { voltget_core::redact::urls(value) };
        self.0.insert(field.name().to_string(), Value::String(v));
    }
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        let v = if secret_name(field.name()) { "[redacted]".to_string() } else { voltget_core::redact::urls(&format!("{value:?}")) };
        self.0.insert(field.name().to_string(), Value::String(v));
    }
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.0.insert(field.name().to_string(), Value::from(value));
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.0.insert(field.name().to_string(), Value::from(value));
    }
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.0.insert(field.name().to_string(), Value::from(value));
    }
}

impl<S: Subscriber> Layer<S> for JsonLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        if self.sink.dir.get().is_none() {
            return;
        }
        let meta = event.metadata();
        let mut fields = Fields(Map::new());
        event.record(&mut fields);
        let mut line = Map::new();
        line.insert("ts".into(), Value::String(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)));
        line.insert("level".into(), Value::String(meta.level().to_string()));
        line.insert("subsystem".into(), Value::String(meta.target().to_string()));
        if let Some(Value::String(m)) = fields.0.remove("message") {
            line.insert("message".into(), Value::String(m));
        }
        if !fields.0.is_empty() {
            line.insert("fields".into(), Value::Object(fields.0));
        }
        if let Ok(text) = serde_json::to_string(&Value::Object(line)) {
            self.sink.write_line(&text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tracing_subscriber::prelude::*;

    #[test]
    fn one_days_file_stops_at_its_cap_with_one_notice() {
        let dir = std::env::temp_dir().join(format!("voltget-logfile-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sink = LogSink::new();
        sink.set_dir(dir.clone(), 14);
        let line = "x".repeat(1024 * 1024);
        for _ in 0..30 {
            sink.write_line(&line);
        }
        let path = dir.join(format!("voltget-{}.log", today()));
        let len = std::fs::metadata(&path).unwrap().len();
        assert!(len <= MAX_DAY_BYTES, "{len}");
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.matches("full for today").count(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn lines_are_json_and_never_hold_a_secret_or_a_full_address() {
        let dir = std::env::temp_dir().join(format!("voltget-logfile-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let sink = LogSink::new();
        let subscriber = tracing_subscriber::registry().with(layer(sink.clone()));
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!("before the folder is known");
            sink.set_dir(dir.clone(), 14);
            tracing::warn!(url = "https://user:pw@cdn.example.com/f?sig=abc", cookie = "session=1", attempt = 3u64, "fetched https://cdn.example.com/a?token=xyz");
        });
        let text = std::fs::read_to_string(dir.join(format!("voltget-{}.log", today()))).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 1, "nothing is written before the folder is set");
        let v: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(v["level"], "WARN");
        assert_eq!(v["fields"]["attempt"], 3);
        assert_eq!(v["fields"]["cookie"], "[redacted]");
        for secret in ["pw", "sig=abc", "token=xyz", "session=1"] {
            assert!(!lines[0].contains(secret), "{secret} in {}", lines[0]);
        }
        assert!(lines[0].contains("cdn.example.com"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn old_and_oversized_logs_go_first() {
        let dir = std::env::temp_dir().join(format!("voltget-logprune-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("voltget-20000101.log"), b"old").unwrap();
        std::fs::write(dir.join("unrelated.txt"), b"keep").unwrap();
        let recent = (chrono::Utc::now() - chrono::Duration::days(1)).format("%Y%m%d").to_string();
        std::fs::write(dir.join(format!("voltget-{recent}.log")), b"recent").unwrap();
        prune(&dir, 14, &today());
        assert!(!dir.join("voltget-20000101.log").exists());
        assert!(dir.join(format!("voltget-{recent}.log")).exists());
        assert!(dir.join("unrelated.txt").exists(), "only VoltGet's own logs are touched");
        let _ = std::fs::remove_dir_all(dir);
    }
}
