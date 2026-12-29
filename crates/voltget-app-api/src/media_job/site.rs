// SPDX-License-Identifier: AGPL-3.0-only
//! Site-aware extraction for an analysis, outside any download job: the same
//! confinement as a job's own extraction (policy proxy, the user's proxy as
//! upstream, a private cookie file removed at once, approved builds only,
//! the bundled JavaScript runtime, no remote components).

use super::*;

/// The longest the site reader runs for an analysis, which a person waits
/// for: less than the browser's own patience (`lib/videos.js`), so it is
/// VoltGet that says what happened. A download's own reading may take longer.
const ANALYSIS_TIMEOUT: Duration = Duration::from_secs(80);

/// Extract a page with yt-dlp for [`crate::media_analysis`].
#[allow(clippy::too_many_arguments)]
pub(crate) async fn extract_for_analysis(
    page: &Url,
    ctx: &RequestContext,
    referer: Option<&Url>,
    helpers: &Helpers,
    proxy: Option<Arc<EngineProxy>>,
    iface: NetInterface,
    work: &Path,
    private: bool,
    fresh: bool,
) -> Result<ytdlp::Extraction, MediaFailure> {
    let key = recent_key(page, referer, ctx.cookie.as_deref(), ctx.user_agent.as_deref(), private);
    if fresh {
        forget_recent(&key);
    } else if let Some(x) = recent_extraction(&key) {
        return Ok(x);
    }
    let ytdlp_bin = match helpers.resolve(HelperKind::YtDlp).await {
        Ok(b) => b,
        Err(HelperError::Missing(_)) => return Err(MediaFailure::HelperRequired { helper: "yt-dlp", why: "reading a video site's page needs yt-dlp" }),
        Err(e) => return Err(MediaFailure::HelperRejected(e)),
    };
    let js = match helpers.resolve(HelperKind::QuickJs).await {
        Ok(b) => Some(("quickjs", b.path)),
        Err(_) => helpers.resolve(HelperKind::Deno).await.ok().map(|b| ("deno", b.path)),
    };
    tokio::fs::create_dir_all(work).await?;
    let deny_local = ctx.local_destinations == LocalDestinations::Deny;
    // Without a proxy, over an adapter the user's rules allow, as a job's
    // own extraction goes (O-MED-D5b).
    let upstream = proxy.map(|p| upstream_connect(p, ctx.local_destinations, Arc::default())).or_else(|| Some(pinned_connect(iface, ctx.local_destinations, Arc::default())));
    let policy = PolicyProxy::start_with_upstream(Arc::new(move |ip: IpAddr| !(deny_local && is_local_address(ip))), upstream).await?;
    let mut scratch = Scratch { work: work.to_path_buf(), cookie: None };
    let cookie_file = match (&ctx.cookie, private) {
        (Some(c), false) => Some(write_cookie_file(work, page, c)?),
        _ => None,
    };
    scratch.cookie = cookie_file.clone();
    let opts = RunOptions::new(work.join("tmp"), ANALYSIS_TIMEOUT, Arc::new(AtomicBool::new(false)));
    let r = ytdlp::extract(
        &ytdlp_bin,
        &ytdlp::ExtractArgs {
            page,
            proxy: &policy.url(),
            cookies_file: cookie_file.as_deref(),
            js_runtime: js.as_ref().map(|(n, p)| (*n, p.as_path())),
            referer,
            user_agent: ctx.user_agent.as_deref(),
        },
        &opts,
    )
    .await;
    drop(policy);
    drop(scratch);
    let x = r?;
    // For the downloads chosen from this analysis (`page`).
    remember_recent(key, &x);
    Ok(x)
}

/// List a playlist or a channel's videos for [`crate::media_analysis`]
/// (ENG-083), under the same confinement as [`extract_for_analysis`]: only
/// the listing differs, flat and capped at `most`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn list_for_analysis(
    page: &Url,
    ctx: &RequestContext,
    helpers: &Helpers,
    proxy: Option<Arc<EngineProxy>>,
    iface: NetInterface,
    work: &Path,
    private: bool,
    most: u32,
) -> Result<ytdlp::Playlist, MediaFailure> {
    let ytdlp_bin = match helpers.resolve(HelperKind::YtDlp).await {
        Ok(b) => b,
        Err(HelperError::Missing(_)) => return Err(MediaFailure::HelperRequired { helper: "yt-dlp", why: "reading a video site's page needs yt-dlp" }),
        Err(e) => return Err(MediaFailure::HelperRejected(e)),
    };
    let js = match helpers.resolve(HelperKind::QuickJs).await {
        Ok(b) => Some(("quickjs", b.path)),
        Err(_) => helpers.resolve(HelperKind::Deno).await.ok().map(|b| ("deno", b.path)),
    };
    tokio::fs::create_dir_all(work).await?;
    let deny_local = ctx.local_destinations == LocalDestinations::Deny;
    let upstream = proxy.map(|p| upstream_connect(p, ctx.local_destinations, Arc::default())).or_else(|| Some(pinned_connect(iface, ctx.local_destinations, Arc::default())));
    let policy = PolicyProxy::start_with_upstream(Arc::new(move |ip: IpAddr| !(deny_local && is_local_address(ip))), upstream).await?;
    let mut scratch = Scratch { work: work.to_path_buf(), cookie: None };
    let cookie_file = match (&ctx.cookie, private) {
        (Some(c), false) => Some(write_cookie_file(work, page, c)?),
        _ => None,
    };
    scratch.cookie = cookie_file.clone();
    let opts = RunOptions::new(work.join("tmp"), EXTRACT_TIMEOUT, Arc::new(AtomicBool::new(false)));
    let r = ytdlp::enumerate(
        &ytdlp_bin,
        &ytdlp::ExtractArgs {
            page,
            proxy: &policy.url(),
            cookies_file: cookie_file.as_deref(),
            js_runtime: js.as_ref().map(|(n, p)| (*n, p.as_path())),
            referer: None,
            user_agent: ctx.user_agent.as_deref(),
        },
        most,
        &opts,
    )
    .await;
    drop(policy);
    drop(scratch);
    Ok(r?)
}

/// An extraction's private cookie file and work folder, removed however the
/// extraction ends: also when the analysis waiting for it stops waiting and
/// drops it mid-run (`media_analysis`, one file instead of a stream). yt-dlp
/// ends with it (`kill_on_drop` and its job object), but its files may stay
/// open for a moment, so what cannot be removed at once is retried, off the
/// async threads, for a few seconds.
struct Scratch {
    work: PathBuf,
    cookie: Option<PathBuf>,
}

impl Scratch {
    fn clean(work: &Path, cookie: Option<&Path>) -> bool {
        if let Some(c) = cookie {
            let _ = std::fs::remove_file(c);
        }
        let _ = std::fs::remove_dir_all(work);
        cookie.is_none_or(|c| !c.exists()) && !work.exists()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let (work, cookie) = (std::mem::take(&mut self.work), self.cookie.take());
        if Scratch::clean(&work, cookie.as_deref()) {
            return;
        }
        std::thread::spawn(move || {
            for _ in 0..50 {
                std::thread::sleep(Duration::from_millis(100));
                if Scratch::clean(&work, cookie.as_deref()) {
                    return;
                }
            }
            tracing::warn!(folder = %work.display(), "an extraction's work folder could not be removed");
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An extraction dropped mid-run (the analysis stopped waiting for it)
    /// leaves no cookie file and no work folder behind.
    #[test]
    fn a_dropped_extraction_leaves_no_cookie_file() {
        let work = std::env::temp_dir().join(format!("voltget-scratch-drop-{}", std::process::id()));
        std::fs::create_dir_all(work.join("tmp")).unwrap();
        let cookie = work.join("cookies.txt");
        std::fs::write(&cookie, "# Netscape HTTP Cookie File\n").unwrap();
        drop(Scratch { work: work.clone(), cookie: Some(cookie.clone()) });
        assert!(!cookie.exists());
        assert!(!work.exists());
    }
}
