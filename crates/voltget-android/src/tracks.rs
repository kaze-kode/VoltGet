// SPDX-License-Identifier: AGPL-3.0-only
//! Android's muxer as the Core's [`TrackTool`]: the app copies the tracks
//! with `MediaExtractor` and `MediaMuxer` (`MediaTool.kt`), asked in JSON
//! like everything else that passes this door, and answers when it is done.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use serde::Deserialize;
use serde_json::json;
use voltget_app_api::track_tool::{Copier, CopyJob, TrackRead, TrackTool, TrackToolError};

/// Runs a request in the app and returns its answer; `None` when the app
/// could not be asked. Blocks for as long as the copy takes.
pub type Ask = Box<dyn Fn(i64, &str) -> Option<String> + Send + Sync>;

pub struct SystemMuxer {
    api_level: u32,
    ask: Ask,
}

static NEXT: AtomicI64 = AtomicI64::new(1);
static RUNNING: Mutex<Option<HashMap<i64, Arc<AtomicBool>>>> = Mutex::new(None);

/// Whether the job is to stop; asked by the app between samples. One it does
/// not know has ended.
pub fn stopped(job: i64) -> bool {
    RUNNING.lock().unwrap().as_ref().and_then(|m| m.get(&job)).is_none_or(|c| c.load(Ordering::Relaxed))
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Answer {
    Tracks(Vec<TrackRead>),
    Stopped(serde::de::IgnoredAny),
    Storage(String),
    Failed(String),
}

impl SystemMuxer {
    pub fn new(api_level: u32, ask: Ask) -> Self {
        Self { api_level, ask }
    }

    fn run(&self, request: serde_json::Value, cancel: &Arc<AtomicBool>) -> Result<Vec<TrackRead>, TrackToolError> {
        let job = NEXT.fetch_add(1, Ordering::Relaxed);
        RUNNING.lock().unwrap().get_or_insert_default().insert(job, cancel.clone());
        let answer = (self.ask)(job, &request.to_string());
        if let Some(m) = RUNNING.lock().unwrap().as_mut() {
            m.remove(&job);
        }
        match answer.map(|a| serde_json::from_str(&a)) {
            Some(Ok(Answer::Tracks(t))) => Ok(t),
            Some(Ok(Answer::Stopped(_))) => Err(TrackToolError::Cancelled),
            Some(Ok(Answer::Storage(w))) => Err(TrackToolError::Storage(w)),
            Some(Ok(Answer::Failed(w))) => Err(TrackToolError::Failed(w)),
            Some(Err(e)) => Err(TrackToolError::Failed(format!("the system's muxer gave no answer that can be read: {e}"))),
            None => Err(TrackToolError::Failed("the system's muxer could not be asked".into())),
        }
    }
}

impl TrackTool for SystemMuxer {
    fn copier(&self) -> Copier {
        Copier::android(self.api_level)
    }

    fn read(&self, file: &Path, cancel: &Arc<AtomicBool>) -> Result<Vec<TrackRead>, TrackToolError> {
        self.run(json!({ "read": file }), cancel)
    }

    fn copy(&self, job: &CopyJob, cancel: &Arc<AtomicBool>) -> Result<Vec<TrackRead>, TrackToolError> {
        self.run(json!({ "copy": job }), cancel)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use voltget_app_api::track_tool::{CopyInput, TrackSort};

    #[test]
    fn a_copy_is_asked_in_json_and_can_be_stopped() {
        let tool = SystemMuxer::new(
            34,
            Box::new(|job, request| {
                assert!(!stopped(job));
                let v: serde_json::Value = serde_json::from_str(request).unwrap();
                if v["read"].is_string() {
                    return Some(r#"{"stopped":""}"#.into());
                }
                assert_eq!(v["copy"]["container"], "mp4");
                assert_eq!(v["copy"]["inputs"][0]["files"][0], "a.ts");
                Some(r#"{"tracks":[{"sort":"video","codec":"h264","samples":3,"duration_ms":120,"height":240}]}"#.into())
            }),
        );
        let cancel = Arc::new(AtomicBool::new(false));
        let job = CopyJob { inputs: vec![CopyInput { files: vec!["a.ts".into()], video: true, audio: false, lead_us: 0 }], output: "o.mp4".into(), container: "mp4".into() };
        let t = tool.copy(&job, &cancel).unwrap();
        assert_eq!((t[0].sort, t[0].samples, t[0].height), (TrackSort::Video, 3, Some(240)));
        assert_eq!(tool.read(Path::new("a.ts"), &cancel), Err(TrackToolError::Cancelled));
        assert!(stopped(i64::MAX), "a job nobody runs has ended");
        let mute = SystemMuxer::new(34, Box::new(|_, _| None));
        assert!(matches!(mute.read(Path::new("a"), &cancel), Err(TrackToolError::Failed(_))));
    }
}
