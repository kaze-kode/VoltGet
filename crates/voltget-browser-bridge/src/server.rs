// SPDX-License-Identifier: AGPL-3.0-only
//! The pipe server VoltGet runs for native messaging hosts.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use voltget_browser::frame::{read_frame, write_frame};
use voltget_browser::origin::{Allowlist, CallerOrigin};
use voltget_browser::protocol::{parse_request, ErrorCode, HostPreface, ProtocolError, Request, Response, ResponseEnvelope};
use voltget_browser::PROTOCOL_VERSION;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, Semaphore};
use tokio::task::{AbortHandle, JoinSet};

use crate::service::BridgeService;

/// Hosts connected at once. Each browser profile holds one while its service
/// worker is alive; 32 is generous and bounds what a runaway client can hold.
const MAX_CONNECTIONS: usize = 32;
/// Time allowed for the host to send its preface.
const PREFACE_TIMEOUT: Duration = Duration::from_secs(5);
/// Requests per connection per window before `rate_limited`.
const RATE_WINDOW: Duration = Duration::from_secs(10);
const RATE_LIMIT: u32 = 300;

pub struct ServerConfig {
    pub pipe_name: String,
    /// A connection is accepted only if the process at the other end of the
    /// pipe runs this executable: the host shipped next to VoltGet. There is
    /// no way to accept a client unchecked, in any build (ENG-081: the owner
    /// rejected development pipe connections).
    pub expected_host: PathBuf,
    pub allowlist: Allowlist,
}

/// The wait after a failed accept, doubled per failure in a row up to
/// [`ACCEPT_BACKOFF_MAX`] (N3).
const ACCEPT_BACKOFF_FIRST: Duration = Duration::from_millis(50);
const ACCEPT_BACKOFF_MAX: Duration = Duration::from_secs(5);

/// The wait after the next failed accept in a row.
fn next_backoff(now: Duration) -> Duration {
    (now * 2).min(ACCEPT_BACKOFF_MAX)
}

/// Serve until the listener fails (on Windows; elsewhere a failed accept is
/// waited out and serving goes on). Binding fails if the pipe already exists:
/// another VoltGet instance owns it (or the name was squatted), and serving a
/// second copy would split browser traffic between two processes.
pub async fn serve(service: Arc<BridgeService>, cfg: ServerConfig) -> std::io::Result<()> {
    use voltget_browser::pipe::{client_process_image, PipeListener};

    let mut listener = PipeListener::bind(&cfg.pipe_name)?;
    let slots = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let cfg = Arc::new(cfg);
    tracing::info!("browser bridge listening");
    let mut backoff = ACCEPT_BACKOFF_FIRST;
    loop {
        let conn = match listener.accept().await {
            Ok(c) => {
                backoff = ACCEPT_BACKOFF_FIRST;
                c
            }
            Err(e) if cfg!(windows) => return Err(e),
            // Off Windows an accept fails for a while and then works again
            // (no descriptors left, a connection reset before it was taken):
            // the bridge waits and goes on rather than ending for good (N3).
            Err(e) => {
                tracing::warn!(error = %e, retry_in_ms = backoff.as_millis() as u64, "the browser bridge could not accept a connection; trying again");
                tokio::time::sleep(backoff).await;
                backoff = next_backoff(backoff);
                continue;
            }
        };
        let Ok(permit) = slots.clone().try_acquire_owned() else {
            tracing::warn!("too many browser host connections; refusing one");
            continue;
        };
        // Every client is checked; none is accepted unidentified (ENG-081).
        match client_process_image(&conn) {
            Ok((_, image)) if same_path(&image, &cfg.expected_host) => {}
            Ok((pid, _)) => {
                tracing::warn!(pid, "refusing a pipe client that is not the VoltGet native host");
                continue;
            }
            Err(e) => {
                tracing::warn!(error = %e, "could not identify a pipe client; refusing it");
                continue;
            }
        }
        let service = service.clone();
        let cfg = cfg.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(e) = handle_connection(conn, &service, &cfg.allowlist).await {
                tracing::debug!(error = %e, "browser host connection ended");
            }
        });
    }
}

/// The same file: names compare without case on Windows, exactly elsewhere.
fn same_path(a: &std::path::Path, b: &std::path::Path) -> bool {
    let norm = |p: &std::path::Path| {
        let p = std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        if cfg!(windows) {
            p.to_string_lossy().to_lowercase().into()
        } else {
            p
        }
    };
    norm(a) == norm(b)
}

/// Analyses one connection runs at once, and holds in all (the rest wait
/// their turn). The Core has its own limits for all connections together.
const ANALYSES_AT_ONCE: usize = 4;
const ANALYSES_HELD: usize = 16;
/// Answers waiting to be written before whoever has another waits.
const OUTBOX: usize = 64;

fn refusal(id: String, code: ErrorCode, message: &str) -> ResponseEnvelope {
    ResponseEnvelope::new(id, Response::Error(ProtocolError { code, message: message.into() }))
}

/// One host connection: a preface, then requests.
///
/// Requests are answered in the order they came, except `media_analyze`: it
/// may take a minute, so each runs beside the others and answers when it is
/// done, under its own id. Nothing else waits for it. Closing the connection,
/// or `media_cancel`, stops an analysis and whatever it started.
pub async fn handle_connection<S>(conn: S, service: &Arc<BridgeService>, allowlist: &Allowlist) -> Result<(), String>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let (mut reader, mut writer) = tokio::io::split(conn);
    let preface = tokio::time::timeout(PREFACE_TIMEOUT, read_frame(&mut reader))
        .await
        .map_err(|_| "no preface".to_string())?
        .map_err(|e| e.to_string())?
        .ok_or("closed before the preface")?;
    let preface: HostPreface = serde_json::from_slice(&preface).map_err(|_| "malformed preface".to_string())?;
    if preface.host_v != PROTOCOL_VERSION {
        return Err("unsupported host version".into());
    }
    // The host already checked this; checking again means a mis-built or
    // foreign host cannot talk for an extension VoltGet does not trust.
    if !allowlist.permits(&preface.origin) {
        return Err("origin not allowlisted".into());
    }
    let origin = preface.origin;

    let (out, mut outbox) = mpsc::channel::<Vec<u8>>(OUTBOX);
    let write = async move {
        while let Some(frame) = outbox.recv().await {
            write_frame(&mut writer, &frame).await.map_err(|e| e.to_string())?;
        }
        Ok::<(), String>(())
    };
    // Reading ends by itself (the browser went away, a bad frame) or with
    // writing (nobody reads the answers). Either way the analyses, owned by
    // the reading side, are dropped with it.
    let read = read_requests(&mut reader, service, &origin, out);
    tokio::pin!(write);
    tokio::select! {
        ended = read => {
            // What was answered before the end still goes out.
            let _ = tokio::time::timeout(Duration::from_secs(5), &mut write).await;
            ended
        }
        broken = &mut write => broken,
    }
}

async fn read_requests<R: AsyncRead + Unpin>(reader: &mut R, service: &Arc<BridgeService>, origin: &CallerOrigin, out: mpsc::Sender<Vec<u8>>) -> Result<(), String> {
    let mut window_start = Instant::now();
    let mut in_window = 0u32;
    let turns = Arc::new(Semaphore::new(ANALYSES_AT_ONCE));
    // Dropping the set stops every analysis in it.
    let mut analyses: JoinSet<()> = JoinSet::new();
    let mut running: HashMap<String, AbortHandle> = HashMap::new();
    let send = |r: ResponseEnvelope| {
        let out = &out;
        async move { out.send(r.to_bytes()).await.map_err(|_| "the browser host stopped reading".to_string()) }
    };
    loop {
        let Some(frame) = read_frame(reader).await.map_err(|e| e.to_string())? else {
            return Ok(());
        };
        if window_start.elapsed() > RATE_WINDOW {
            window_start = Instant::now();
            in_window = 0;
        }
        in_window += 1;
        while analyses.try_join_next().is_some() {}
        running.retain(|_, a| !a.is_finished());

        let env = match parse_request(&frame) {
            Ok(env) => env,
            Err((id, err)) => {
                let err = if in_window > RATE_LIMIT { ProtocolError { code: ErrorCode::RateLimited, message: "too many requests".into() } } else { err };
                send(ResponseEnvelope::new(id, Response::Error(err))).await?;
                continue;
            }
        };
        if in_window > RATE_LIMIT {
            send(refusal(env.id, ErrorCode::RateLimited, "too many requests")).await?;
            continue;
        }
        match &env.body {
            Request::MediaAnalyze(_) => {
                if running.len() >= ANALYSES_HELD {
                    send(refusal(env.id, ErrorCode::Busy, "too many videos are being read at once")).await?;
                    continue;
                }
                if running.contains_key(&env.id) {
                    send(refusal(env.id, ErrorCode::BadRequest, "that request id is in use")).await?;
                    continue;
                }
                let (service, origin, out, turns, id) = (service.clone(), origin.clone(), out.clone(), turns.clone(), env.id.clone());
                let task = analyses.spawn(async move {
                    let _turn = turns.acquire_owned().await;
                    let (early, early_id) = (out.clone(), env.id.clone());
                    // An early answer is worth sending only while there is
                    // room; the last one waits for it.
                    let progress = move |r: Response| {
                        let _ = early.try_send(ResponseEnvelope::new(early_id.clone(), r).to_bytes());
                    };
                    let answer = service.handle_with(&origin, env, Some(&progress)).await;
                    let _ = out.send(answer.to_bytes()).await;
                });
                running.insert(id, task);
            }
            Request::MediaCancel(c) => {
                // Only this connection's own: another's ids are not here.
                if let Some(task) = running.remove(&c.request_id) {
                    if !task.is_finished() {
                        task.abort();
                        send(refusal(c.request_id.clone(), ErrorCode::Cancelled, "cancelled")).await?;
                    }
                }
                send(ResponseEnvelope::new(env.id, Response::MediaCancelled)).await?;
            }
            _ => send(service.handle(origin, env).await).await?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// N3: failed accepts in a row wait longer each time, never without a
    /// wait and never more than the cap.
    #[test]
    fn the_wait_after_a_failed_accept_grows_to_a_cap() {
        let mut wait = ACCEPT_BACKOFF_FIRST;
        assert!(wait > Duration::ZERO);
        for _ in 0..20 {
            let next = next_backoff(wait);
            assert!(next >= wait && next <= ACCEPT_BACKOFF_MAX);
            wait = next;
        }
        assert_eq!(wait, ACCEPT_BACKOFF_MAX);
    }
}
