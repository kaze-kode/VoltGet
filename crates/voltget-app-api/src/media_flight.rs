// SPDX-License-Identifier: AGPL-3.0-only
//! One analysis of the same media at a time, for everyone who asks for it.
//!
//! An analysis runs as its own task. Whoever asks for the same (the same
//! owner, player, page, credentials and captured media: [`key`]) while it
//! runs waits for that one, and gets what it has found so far at once. When
//! the last of them stops waiting (the menu closed, the browser went away,
//! the request was cancelled) the task is aborted, and with it the site
//! reader it started. A finished one is kept for a few minutes, so a browser
//! whose worker restarted, or a second click, is answered at once.
//!
//! Memory only, and keyed by hashes: no address, cookie or title is in a key.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tokio::sync::watch;

use crate::dto::{MediaAnalysis, MediaAnalysisState, MediaAnalyzeRequest};
use crate::{ApiResult, CoreApiError};

/// How long a finished analysis answers the same question again.
const KEEP: Duration = Duration::from_secs(5 * 60);
/// The same for a live stream, whose playlist moves.
const KEEP_LIVE: Duration = Duration::from_secs(30);
const MAX_KEPT: usize = 64;

/// What the waiting see: the newest partial answer, then the final one.
#[derive(Clone, Default)]
struct Seen {
    partial: Option<Arc<MediaAnalysis>>,
    done: Option<Arc<ApiResult<MediaAnalysis>>>,
}

/// Where an analysis puts what it has while it goes on.
#[derive(Clone)]
pub(crate) struct Reporter {
    tx: watch::Sender<Seen>,
    /// Somebody can take choices before the rest is known.
    pub progressive: bool,
}

impl Reporter {
    pub(crate) fn partial(&self, a: &MediaAnalysis) {
        if self.progressive {
            let mut a = a.clone();
            a.partial = true;
            self.tx.send_modify(|s| s.partial = Some(Arc::new(a)));
        }
    }

    pub(crate) fn last_partial(&self) -> Option<MediaAnalysis> {
        self.tx.borrow().partial.as_deref().cloned()
    }
}

struct Flight {
    rx: watch::Receiver<Seen>,
    task: tokio::task::AbortHandle,
}

impl Drop for Flight {
    fn drop(&mut self) {
        self.task.abort();
    }
}

struct Kept {
    ends: Instant,
    at: Instant,
    analysis: MediaAnalysis,
}

#[derive(Default)]
pub(crate) struct Flights {
    running: Mutex<HashMap<String, Weak<Flight>>>,
    kept: Mutex<HashMap<String, Kept>>,
}

fn digest(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update((p.len() as u64).to_le_bytes());
        h.update(p.as_bytes());
    }
    hex::encode(h.finalize())
}

/// What makes two requests the same analysis. The title is not in it: it only
/// names the file.
pub(crate) fn key(req: &MediaAnalyzeRequest, progressive: bool) -> String {
    let mut media: Vec<String> = req
        .candidates
        .iter()
        .map(|c| {
            let url = c.url.split('#').next().unwrap_or(&c.url);
            digest(&[url, &format!("{:?}", c.kind), c.cookie.as_deref().unwrap_or("")])
        })
        .collect();
    media.sort_unstable();
    media.dedup();
    let o = |s: &Option<String>| s.clone().unwrap_or_default();
    digest(&[
        &o(&req.owner),
        &o(&req.target),
        &req.private.to_string(),
        &progressive.to_string(),
        &req.page_url,
        &o(&req.embedder_url),
        &o(&req.cookie),
        &o(&req.user_agent),
        &media.concat(),
        // To the second: a player's figure settles in its last digits.
        &format!("{:?}|{}", req.duration_ms.map(|d| (d + 500) / 1000), req.several),
    ])
}

/// An error is told to everyone waiting: the same words for each.
fn copied(r: &ApiResult<MediaAnalysis>) -> ApiResult<MediaAnalysis> {
    match r {
        Ok(a) => Ok(a.clone()),
        Err(CoreApiError::InvalidRequest(m)) => Err(CoreApiError::InvalidRequest(m.clone())),
        Err(e) => Err(CoreApiError::Engine(e.to_string().trim_start_matches("engine: ").to_string())),
    }
}

impl Flights {
    /// A finished analysis of the same, while it is good.
    pub(crate) fn kept(&self, key: &str) -> Option<MediaAnalysis> {
        let mut k = self.kept.lock().unwrap();
        let now = Instant::now();
        k.retain(|_, v| v.ends > now);
        k.get(key).map(|v| v.analysis.clone())
    }

    pub(crate) fn forget(&self, key: &str) {
        self.kept.lock().unwrap().remove(key);
    }

    /// Keep a finished analysis, at most for `most` (when its addresses end).
    pub(crate) fn keep(&self, key: &str, a: &MediaAnalysis, most: Duration) {
        let time = match a.state {
            MediaAnalysisState::Ready => KEEP,
            MediaAnalysisState::Live => KEEP_LIVE,
            _ => return,
        }
        .min(most);
        if time.is_zero() {
            return;
        }
        let mut k = self.kept.lock().unwrap();
        let now = Instant::now();
        k.retain(|_, v| v.ends > now);
        if k.len() >= MAX_KEPT {
            if let Some(oldest) = k.iter().min_by_key(|(_, v)| v.at).map(|(k, _)| k.clone()) {
                k.remove(&oldest);
            }
        }
        k.insert(key.to_string(), Kept { ends: now + time, at: now, analysis: a.clone() });
    }

    /// Wait for the analysis `key`, starting it with `start` when none runs.
    /// `on_partial` gets every answer it gives before the last. Whether
    /// another's was joined is returned beside the answer.
    pub(crate) async fn join<F, Fut>(&self, key: &str, progressive: bool, on_partial: Option<&(dyn Fn(MediaAnalysis) + Send + Sync)>, start: F) -> (ApiResult<MediaAnalysis>, bool)
    where
        F: FnOnce(Reporter) -> Fut,
        Fut: std::future::Future<Output = ApiResult<MediaAnalysis>> + Send + 'static,
    {
        let (flight, joined) = {
            let mut running = self.running.lock().unwrap();
            running.retain(|_, f| f.strong_count() > 0);
            match running.get(key).and_then(Weak::upgrade) {
                Some(f) => (f, true),
                None => {
                    let (tx, rx) = watch::channel(Seen::default());
                    let work = start(Reporter { tx: tx.clone(), progressive });
                    let task = tokio::spawn(async move {
                        let r = work.await;
                        tx.send_modify(|s| s.done = Some(Arc::new(r)));
                    });
                    let f = Arc::new(Flight { rx, task: task.abort_handle() });
                    running.insert(key.to_string(), Arc::downgrade(&f));
                    (f, false)
                }
            }
        };
        let mut rx = flight.rx.clone();
        let mut told: Option<Arc<MediaAnalysis>> = None;
        loop {
            let seen = rx.borrow_and_update().clone();
            if let Some(done) = seen.done {
                return (copied(&done), joined);
            }
            if let (Some(p), Some(tell)) = (&seen.partial, on_partial) {
                if told.as_ref().is_none_or(|t| !Arc::ptr_eq(t, p)) {
                    told = Some(p.clone());
                    tell((**p).clone());
                }
            }
            if rx.changed().await.is_err() && rx.borrow().done.is_none() {
                return (Err(CoreApiError::Engine("the analysis stopped unexpectedly".into())), joined);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dto::{MediaCandidate, MediaCandidateKind};
    use std::sync::atomic::{AtomicU32, Ordering};

    fn answer(id: &str) -> MediaAnalysis {
        serde_json::from_value(serde_json::json!({ "analysis_id": id, "state": "ready", "engine": "native", "can_process": false })).unwrap()
    }

    fn req() -> MediaAnalyzeRequest {
        MediaAnalyzeRequest {
            page_url: "https://a.example/watch".into(),
            candidates: vec![
                MediaCandidate { url: "https://c.example/1.m3u8#x".into(), kind: MediaCandidateKind::Hls, mime: None, size: None, cookie: None },
                MediaCandidate { url: "https://c.example/2.m3u8".into(), kind: MediaCandidateKind::Hls, mime: None, size: None, cookie: None },
            ],
            cookie: Some("sid=secret".into()),
            owner: Some("profile-1".into()),
            target: Some("t1:f0".into()),
            ..Default::default()
        }
    }

    #[test]
    fn only_the_same_question_from_the_same_asker_is_the_same_analysis() {
        let base = key(&req(), true);
        let mut same = req();
        same.candidates.reverse();
        same.page_title = Some("another title".into());
        assert_eq!(key(&same, true), base, "the order it was seen in, and the title, change nothing");
        let change: Vec<(&str, fn(&mut MediaAnalyzeRequest))> = vec![
            ("owner", |r| r.owner = Some("profile-2".into())),
            ("target", |r| r.target = Some("t2:f0".into())),
            ("private", |r| r.private = true),
            ("page", |r| r.page_url = "https://a.example/other".into()),
            ("cookie", |r| r.cookie = None),
            ("agent", |r| r.user_agent = Some("UA".into())),
            ("embedder", |r| r.embedder_url = Some("https://b.example/".into())),
            ("media", |r| r.candidates.truncate(1)),
            ("media cookie", |r| r.candidates[0].cookie = Some("cdn=1".into())),
        ];
        for (what, f) in change {
            let mut r = req();
            f(&mut r);
            assert_ne!(key(&r, true), base, "{what}");
        }
        assert!(!base.contains("secret") && !base.contains("example"));
    }

    #[tokio::test]
    async fn everyone_waiting_shares_one_run_and_the_first_answer_comes_before_the_last() {
        let flights = Arc::new(Flights::default());
        let runs = Arc::new(AtomicU32::new(0));
        let one = |n: u32| {
            let (flights, runs) = (flights.clone(), runs.clone());
            tokio::spawn(async move {
                let early = Arc::new(Mutex::new(Vec::new()));
                let e = early.clone();
                tokio::time::sleep(Duration::from_millis(u64::from(n) * 20)).await;
                let tell = move |a: MediaAnalysis| e.lock().unwrap().push((a.analysis_id.clone(), a.partial));
                let (r, _) = flights
                    .join("k", true, Some(&tell), |report| async move {
                        runs.fetch_add(1, Ordering::SeqCst);
                        report.partial(&answer("early"));
                        tokio::time::sleep(Duration::from_millis(300)).await;
                        Ok(answer("late"))
                    })
                    .await;
                let early = early.lock().unwrap().clone();
                (r.unwrap(), early)
            })
        };
        let all: Vec<_> = (0..5).map(one).collect();
        for t in all {
            let (last, early) = t.await.unwrap();
            assert_eq!((last.analysis_id.as_str(), last.partial), ("late", false));
            assert_eq!(early, vec![("early".to_string(), true)], "told once, also to the one that joined later");
        }
        assert_eq!(runs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn the_work_ends_when_the_last_one_stops_waiting() {
        struct Gone(Arc<AtomicU32>);
        impl Drop for Gone {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let flights = Arc::new(Flights::default());
        let gone = Arc::new(AtomicU32::new(0));
        let ask = || {
            let (flights, gone) = (flights.clone(), gone.clone());
            tokio::spawn(async move {
                flights
                    .join("k", false, None, move |_| async move {
                        let _g = Gone(gone);
                        std::future::pending::<()>().await;
                        Ok(answer("never"))
                    })
                    .await
                    .0
                    .is_ok()
            })
        };
        let (a, b) = (ask(), ask());
        tokio::time::sleep(Duration::from_millis(50)).await;
        a.abort();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(gone.load(Ordering::SeqCst), 0, "one still waits");
        b.abort();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(gone.load(Ordering::SeqCst) >= 1, "nobody waits: the work is dropped");
    }

    #[test]
    fn only_choices_are_kept_and_not_past_their_addresses() {
        let f = Flights::default();
        f.keep("a", &answer("x"), Duration::from_secs(60));
        assert_eq!(f.kept("a").unwrap().analysis_id, "x");
        f.keep("b", &answer("x"), Duration::ZERO);
        assert!(f.kept("b").is_none());
        let mut failed = answer("x");
        failed.state = MediaAnalysisState::Unavailable;
        f.keep("c", &failed, Duration::from_secs(60));
        assert!(f.kept("c").is_none(), "a failure is asked about again");
    }
}
