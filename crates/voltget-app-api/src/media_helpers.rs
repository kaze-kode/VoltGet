// SPDX-License-Identifier: AGPL-3.0-only
//! Which media helpers VoltGet can run, and where it looks for them.
//!
//! FFmpeg (with ffprobe) combines separate video and audio, converts to MP3,
//! records MMS and checks finished media; yt-dlp resolves video-site pages.
//! VoltGet installs them with itself, in `media\` beside `VoltGet.exe`
//! (docs/MEDIA-HELPERS.md); a folder the user chooses comes first when one is
//! set, and a development build uses its verified cache. Each runs only if
//! every file is an approved build, checked again right before every launch.
//!
//! A feature that needs a helper VoltGet cannot run is refused when it is
//! asked for, with the reason, instead of failing later.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use voltget_helpers::resolve::{Chain, UserFolder};
use voltget_helpers::{HelperError, HelperKind, HelperSource, Helpers};

use crate::dto::{HelperState, HelperStatus, MediaHelpers};
use crate::{ApiResult, CoreApiError, CoreEvent, CoreState};

/// The helpers to use: the user's folder first when one is set, then a site
/// reader update when one is installed (F17, its approvals from manifests
/// verified now with the app's own update key), then what the shell
/// configured (installed with VoltGet; a development build's cache).
pub(crate) fn helpers_for(configured: Option<Arc<Helpers>>, folder: Option<&str>, state_dir: &Path, key: Option<&voltget_update::TrustedKey>) -> Option<Arc<Helpers>> {
    let components = state_dir.join("components");
    let extra = key.map(|k| crate::media_components::approvals(&components, k)).unwrap_or_default();
    if folder.is_none() && extra.is_empty() {
        return configured;
    }
    let mut sources: Vec<Box<dyn HelperSource>> = Vec::new();
    if let Some(f) = folder {
        sources.push(Box::new(UserFolder::new(f)));
    }
    if !extra.is_empty() {
        sources.push(Box::new(crate::media_components::Components::new(&components)));
    }
    if let Some(c) = configured {
        sources.push(Box::new(Fallback(c)));
    }
    let mut approved = voltget_helpers::resolve::APPROVED.to_vec();
    approved.extend(extra);
    Some(Arc::new(Helpers::with_approved(Box::new(Chain(sources)), state_dir.join("helper-check"), approved)))
}

/// The app's update key, when this build has one (what signs site reader updates too).
pub(crate) fn update_key(config: &crate::CoreConfig) -> Option<voltget_update::TrustedKey> {
    config.updater.as_ref()?.public_key.as_deref().and_then(|k| voltget_update::TrustedKey::from_tauri(k).ok())
}

/// Another `Helpers`' source, as a fallback candidate.
struct Fallback(Arc<Helpers>);

impl HelperSource for Fallback {
    fn candidate(&self, kind: HelperKind) -> Option<PathBuf> {
        self.0.candidate(kind)
    }
}

fn state_of(result: Result<voltget_helpers::HelperBinary, HelperError>) -> HelperState {
    match result {
        Ok(b) => HelperState { status: HelperStatus::Ready, version: Some(b.version), detail: None },
        Err(HelperError::Missing(_)) => HelperState { status: HelperStatus::Missing, version: None, detail: None },
        Err(e @ (HelperError::NotApproved(_) | HelperError::WrongVersion { .. })) => {
            HelperState { status: HelperStatus::NotApproved, version: None, detail: Some(e.to_string()) }
        }
        Err(e) => HelperState { status: HelperStatus::Unusable, version: None, detail: Some(e.to_string()) },
    }
}

impl CoreState {
    pub(crate) fn current_helpers(&self) -> Option<Arc<Helpers>> {
        self.helpers.read().unwrap().clone()
    }

    /// Check every helper now and remember the answer.
    pub async fn refresh_media_helpers(&self) -> MediaHelpers {
        let folder = self.inner.lock().await.settings.helpers_dir.clone();
        let accepted = voltget_helpers::resolve::APPROVED
            .iter()
            .filter(|b| b.kind != HelperKind::Ffprobe)
            .map(|b| format!("{} {}", b.kind.display_name(), b.version))
            .collect();
        let status = match self.current_helpers() {
            None => MediaHelpers { folder, ..MediaHelpers::default() },
            Some(h) => {
                let ffmpeg = state_of(h.resolve(HelperKind::Ffmpeg).await);
                // FFmpeg is only usable with its ffprobe.
                let ffmpeg = match (ffmpeg.status, state_of(h.resolve(HelperKind::Ffprobe).await)) {
                    (HelperStatus::Ready, probe) if probe.status != HelperStatus::Ready => HelperState {
                        status: probe.status,
                        version: None,
                        detail: Some(probe.detail.unwrap_or_else(|| format!("{} is missing beside {}", HelperKind::Ffprobe.file().1, HelperKind::Ffmpeg.file().1))),
                    },
                    _ => ffmpeg,
                };
                let yt_dlp = state_of(h.resolve(HelperKind::YtDlp).await);
                MediaHelpers { folder, ffmpeg, yt_dlp, accepted: Vec::new() }
            }
        };
        let status = MediaHelpers { accepted, ..status };
        *self.helper_status.lock().unwrap() = Some(status.clone());
        status
    }

    /// The last check, or a check now if there has been none.
    pub async fn media_helpers(&self) -> MediaHelpers {
        let cached = self.helper_status.lock().unwrap().clone();
        match cached {
            Some(s) => s,
            None => {
                let _one = self.helper_check.lock().await;
                let just_checked = self.helper_status.lock().unwrap().clone();
                match just_checked {
                    Some(s) => s,
                    None => self.refresh_media_helpers().await,
                }
            }
        }
    }

    pub fn cached_media_helpers(&self) -> Option<MediaHelpers> {
        self.helper_status.lock().unwrap().clone()
    }

    /// Look for the helpers in `folder` (a full path), or stop looking in a
    /// folder. The files found there still have to be approved builds.
    pub async fn set_helpers_dir(&self, folder: Option<String>) -> ApiResult<MediaHelpers> {
        let folder = folder.map(|f| f.trim().to_string()).filter(|f| !f.is_empty());
        if let Some(f) = &folder {
            let p = Path::new(f);
            if !p.is_absolute() || !p.is_dir() {
                return Err(CoreApiError::InvalidRequest("choose a folder by its full path".into()));
            }
        }
        self.inner.lock().await.settings.helpers_dir = folder.clone();
        *self.helpers.write().unwrap() = helpers_for(self.config.helpers.clone(), folder.as_deref(), &self.config.state_dir, update_key(&self.config).as_ref());
        self.persist().await?;
        let status = self.refresh_media_helpers().await;
        self.emit(CoreEvent::ConfigurationChanged);
        Ok(status)
    }

    /// Whether the system's own muxer finishes media here: there is one, and
    /// no FFmpeg that may run.
    pub(crate) fn system_muxer(&self) -> bool {
        self.config.track_tool.is_some() && self.current_helpers().is_none()
    }

    /// Refuse, when it is asked for, media that needs a helper VoltGet cannot
    /// run.
    pub(crate) async fn check_media_helpers(&self, media: &crate::dto::MediaRequest) -> ApiResult<()> {
        use crate::dto::MediaKind;
        let mut needs = Vec::new();
        match media.kind {
            MediaKind::Mms => needs.push(("FFmpeg", "recording an MMS stream")),
            MediaKind::Page => needs.push(("yt-dlp", "downloading from a video site's page")),
            MediaKind::Stream => {}
            // A file's audio is taken out (or converted) by FFmpeg.
            MediaKind::File if media.quality == voltget_media::Quality::Audio => needs.push(("FFmpeg", "taking the audio out of a media file")),
            MediaKind::File => {}
        }
        if media.kind != MediaKind::Mms {
            if media.quality == voltget_media::Quality::Mp3 {
                needs.push(("FFmpeg", "converting to MP3"));
            } else if media.container.needs_ffmpeg() {
                needs.push(("FFmpeg", "choosing the file type"));
            }
        }
        if needs.is_empty() {
            return Ok(());
        }
        let status = self.media_helpers().await;
        for (helper, what) in needs {
            let state = if helper == "yt-dlp" { &status.yt_dlp } else { &status.ffmpeg };
            if state.status == HelperStatus::Ready {
                continue;
            }
            // Copying into MP4, and copying the sound out, the system does too.
            if media.quality != voltget_media::Quality::Mp3 && helper == "FFmpeg" && media.kind != MediaKind::Mms && self.system_muxer() {
                if media.container == crate::dto::MediaContainer::Mkv {
                    return Err(CoreApiError::InvalidRequest("MKV files cannot be made on this device; choose MP4 or the original".into()));
                }
                continue;
            }
            return Err(CoreApiError::InvalidRequest(match state.status {
                HelperStatus::NotApproved => format!("{what} needs {helper}, and the copy VoltGet found is not an approved build"),
                _ => format!("{what} needs {helper}, which is not set up (Options › Media)"),
            }));
        }
        Ok(())
    }
}
