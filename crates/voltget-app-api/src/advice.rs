// SPDX-License-Identifier: AGPL-3.0-only
//! Recovery advice: for a download that is not simply going, what is wrong,
//! what VoltGet will do about it by itself, and the one thing the user could
//! do that would help.
//!
//! Deterministic: a pure function of the download's state, its typed error
//! code (`ERRORS.md`, never the message text), its waiting reason and a few
//! facts the Core checks (is there a network, is the folder there, is there
//! room, is there another source). The UI says each situation in the user's
//! language from its code. See `docs/RECOVERY.md`.

use serde::{Deserialize, Serialize};

use crate::queues::WaitReason;
use crate::{DownloadState, ErrorCode, SecurityLevel};

/// What the advice is about. The UI's sentence is keyed on this.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Situation {
    /// Nothing to recover from.
    Fine,
    WaitingForNetwork,
    /// It failed on a network error while this computer was offline. Not
    /// waiting: it stays failed until tried again.
    FailedOffline,
    WaitingForSchedule,
    WaitingForQuota,
    WaitingForSlot,
    QueueStopped,
    WaitingToRetry,
    NeedsDecision,
    LoginRequired,
    ProxyLoginRequired,
    /// The address no longer leads to the file (404, 410).
    SourceGone,
    /// The site refused (403): often a link that has expired or needs the
    /// browser's session.
    SourceRefused,
    /// Another source with the same file is available.
    MirrorAvailable,
    /// The file changed on the server since the download began.
    FileChanged,
    /// The finished file did not match its checksum. The file is kept, not
    /// renamed into place.
    IntegrityFailed,
    DestinationUnavailable,
    DiskFull,
    StorageFailed,
    ProviderNotConnected,
    ProviderUnavailable,
    HelperMissing,
    /// VoltGet refused something unsafe (an HTTPS-to-HTTP redirect, an
    /// address inside this computer).
    BlockedForSafety,
    /// The malware scanner found something.
    ThreatFound,
    ScanFailed,
    NoPeers,
    NoAdapter,
    /// A failure that may pass: the server or the network had trouble.
    TemporaryFailure,
    /// A failure trying again will not fix.
    PermanentFailure,
    Paused,
    Cancelled,
}

/// What VoltGet does next without being asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Automatic {
    Nothing,
    ResumesWhenOnline,
    StartsAtScheduledTime,
    StartsWhenQuotaResets,
    StartsWhenSlotFrees,
    RetriesAt,
    ResumesWhenLoginChanges,
}

/// The one thing the user can do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryAction {
    Retry,
    Resume,
    /// Download it again from the start.
    Restart,
    UpdateLogin,
    UpdateProxyLogin,
    /// Give it a new or another address.
    AddSource,
    UseMirror,
    ChooseFolder,
    FreeSpace,
    ConnectProvider,
    InstallHelper,
    Decide,
    StartQueue,
    ReviewSecurity,
    CheckNetworkAdapters,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Advice {
    pub situation: Situation,
    pub automatic: Automatic,
    pub action: Option<RecoveryAction>,
    /// When the automatic step happens, if VoltGet knows (Unix ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_unix_ms: Option<u64>,
}

/// What the advice is decided from. The Core fills it in.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Facts {
    pub state: Option<DownloadState>,
    pub error_code: Option<ErrorCode>,
    pub retryable: bool,
    pub security: Option<SecurityLevel>,
    pub waiting: Option<WaitReason>,
    pub waiting_until_ms: Option<u64>,
    /// Windows reports a network.
    pub online: bool,
    /// The destination folder's drive is there.
    pub folder_available: bool,
    /// The destination's drive has less room than the download still needs.
    pub short_of_space: bool,
    /// Another source whose identity matches is known.
    pub compatible_mirror: bool,
    /// Progress on disk that a resume would keep.
    pub resumable: bool,
    /// The scanner reported a threat, or could not scan.
    pub threat: bool,
    pub scan_failed: bool,
}

fn advice(situation: Situation, automatic: Automatic, action: Option<RecoveryAction>) -> Advice {
    Advice { situation, automatic, action, at_unix_ms: None }
}

/// The advice for one download.
pub fn advise(f: &Facts) -> Advice {
    use Automatic as A;
    use RecoveryAction as R;
    use Situation as S;
    // Safety first, whatever else is going on.
    if f.threat {
        return advice(S::ThreatFound, A::Nothing, Some(R::ReviewSecurity));
    }
    let state = f.state.unwrap_or(DownloadState::Queued);
    match state {
        DownloadState::Completed if f.scan_failed => return advice(S::ScanFailed, A::Nothing, Some(R::ReviewSecurity)),
        DownloadState::Completed | DownloadState::Downloading | DownloadState::Probing | DownloadState::Verifying => {
            return advice(S::Fine, A::Nothing, None);
        }
        DownloadState::Paused => {
            return advice(S::Paused, A::Nothing, Some(if f.resumable { R::Resume } else { R::Restart }));
        }
        DownloadState::Cancelled => return advice(S::Cancelled, A::Nothing, Some(R::Restart)),
        DownloadState::Queued => {
            if let Some(w) = f.waiting {
                let mut a = match w {
                    WaitReason::Offline => advice(S::WaitingForNetwork, A::ResumesWhenOnline, None),
                    WaitReason::Scheduled => advice(S::WaitingForSchedule, A::StartsAtScheduledTime, None),
                    WaitReason::Quota => advice(S::WaitingForQuota, A::StartsWhenQuotaResets, None),
                    WaitReason::QueueFull | WaitReason::GlobalLimit => advice(S::WaitingForSlot, A::StartsWhenSlotFrees, None),
                    WaitReason::QueueStopped => advice(S::QueueStopped, A::Nothing, Some(R::StartQueue)),
                    WaitReason::Retrying => {
                        let mut r = from_error(f);
                        r.automatic = A::RetriesAt;
                        if r.situation == S::PermanentFailure || r.situation == S::Fine {
                            r.situation = S::WaitingToRetry;
                        }
                        r
                    }
                    WaitReason::Credentials => {
                        let proxy = f.error_code == Some(ErrorCode::ProxyAuthRejected);
                        advice(
                            if proxy { S::ProxyLoginRequired } else { S::LoginRequired },
                            A::ResumesWhenLoginChanges,
                            Some(if proxy { R::UpdateProxyLogin } else { R::UpdateLogin }),
                        )
                    }
                    WaitReason::User => advice(S::NeedsDecision, A::Nothing, Some(R::Decide)),
                    WaitReason::ExcludedRoute => advice(S::NoAdapter, A::Nothing, Some(R::CheckNetworkAdapters)),
                };
                a.at_unix_ms = f.waiting_until_ms;
                return a;
            }
            return advice(S::Fine, A::Nothing, None);
        }
        DownloadState::Failed => {}
    }
    from_error(f)
}

/// Advice for a failure, from its code.
fn from_error(f: &Facts) -> Advice {
    use Automatic as A;
    use ErrorCode as C;
    use RecoveryAction as R;
    use Situation as S;
    let Some(code) = f.error_code else {
        return if f.retryable { advice(S::TemporaryFailure, A::Nothing, Some(R::Retry)) } else { advice(S::PermanentFailure, A::Nothing, None) };
    };
    let network_trouble = matches!(code, C::DnsFailed | C::Timeout | C::Stalled | C::ConnectionFailed | C::TlsFailed);
    if network_trouble && !f.online {
        return advice(S::FailedOffline, A::Nothing, Some(R::Retry));
    }
    if f.security == Some(SecurityLevel::Critical) {
        return advice(S::ThreatFound, A::Nothing, Some(R::ReviewSecurity));
    }
    let gone_or_mirror = |s: Situation| {
        if f.compatible_mirror {
            advice(S::MirrorAvailable, A::Nothing, Some(R::UseMirror))
        } else {
            advice(s, A::Nothing, Some(R::AddSource))
        }
    };
    match code {
        C::HttpNotFound | C::HttpGone => gone_or_mirror(S::SourceGone),
        C::HttpForbidden | C::HttpRejected => gone_or_mirror(S::SourceRefused),
        C::HttpUnauthorized | C::FtpNotLoggedIn => advice(S::LoginRequired, A::Nothing, Some(R::UpdateLogin)),
        C::ProxyAuthRejected => advice(S::ProxyLoginRequired, A::Nothing, Some(R::UpdateProxyLogin)),
        C::ResourceChanged | C::ResumeUnusable | C::HttpRangeNotSatisfiable => {
            if f.compatible_mirror {
                advice(S::MirrorAvailable, A::Nothing, Some(R::UseMirror))
            } else {
                advice(S::FileChanged, A::Nothing, Some(R::Restart))
            }
        }
        C::IntegrityMismatch | C::DebridFileMismatch => {
            if f.compatible_mirror {
                advice(S::IntegrityFailed, A::Nothing, Some(R::UseMirror))
            } else {
                advice(S::IntegrityFailed, A::Nothing, Some(R::Restart))
            }
        }
        C::StorageFailed => {
            if !f.folder_available {
                advice(S::DestinationUnavailable, A::Nothing, Some(R::ChooseFolder))
            } else if f.short_of_space {
                advice(S::DiskFull, A::Nothing, Some(R::FreeSpace))
            } else {
                advice(S::StorageFailed, A::Nothing, Some(R::ChooseFolder))
            }
        }
        C::DebridNotConnected | C::DebridTokenRejected | C::DebridNotPermitted => advice(S::ProviderNotConnected, A::Nothing, Some(R::ConnectProvider)),
        C::DebridUnreachable | C::DebridRateLimited | C::DebridActiveLimit | C::DebridHostUnavailable | C::DebridRemoteError | C::DebridStalled | C::DebridLinkExpired | C::DebridTaskGone => {
            advice(S::ProviderUnavailable, A::Nothing, Some(R::Retry))
        }
        C::MediaHelperMissing => advice(S::HelperMissing, A::Nothing, Some(R::InstallHelper)),
        C::ProviderFailed => advice(S::ProviderUnavailable, A::Nothing, Some(R::Retry)),
        C::SourceUnresolved => gone_or_mirror(S::SourceRefused),
        C::SourceSignInRequired => advice(S::LoginRequired, A::Nothing, Some(R::UpdateLogin)),
        // Nothing in VoltGet gets past it; the message says to start it
        // from the browser.
        C::SourceNeedsBrowser => advice(S::SourceRefused, A::Nothing, None),
        // Protected for a licensed player: no retry, no helper changes it.
        C::MediaDrmProtected => advice(S::PermanentFailure, A::Nothing, None),
        C::InsecureRedirect | C::BlockedDestination | C::MediaUnsafeUrl | C::TorrentUnsafePath => advice(S::BlockedForSafety, A::Nothing, None),
        C::DebridMalware => advice(S::ThreatFound, A::Nothing, Some(R::ReviewSecurity)),
        C::TorrentNoPeers => advice(S::NoPeers, A::Nothing, Some(R::Retry)),
        // A setting stands in the way: retrying finds the same.
        C::TorrentProxyNoDiscovery | C::TorrentMultiWanNoDiscovery => advice(S::NoPeers, A::Nothing, None),
        C::NoAdapter => advice(S::NoAdapter, A::Nothing, Some(R::CheckNetworkAdapters)),
        C::Cancelled => advice(S::Cancelled, A::Nothing, Some(R::Restart)),
        C::HttpServerError | C::HttpThrottled | C::DnsFailed | C::Timeout | C::Stalled | C::ConnectionFailed | C::TlsFailed | C::HttpProtocol | C::ProxyFailed => {
            advice(S::TemporaryFailure, A::Nothing, Some(R::Retry))
        }
        _ if f.retryable => advice(S::TemporaryFailure, A::Nothing, Some(R::Retry)),
        _ => advice(S::PermanentFailure, A::Nothing, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed(code: ErrorCode) -> Facts {
        Facts { state: Some(DownloadState::Failed), error_code: Some(code), retryable: true, online: true, folder_available: true, ..Default::default() }
    }

    #[test]
    fn a_torrent_a_setting_keeps_from_its_peers_is_not_offered_a_retry() {
        for code in [ErrorCode::TorrentProxyNoDiscovery, ErrorCode::TorrentMultiWanNoDiscovery] {
            let a = advise(&Facts { retryable: false, ..failed(code) });
            assert_eq!((a.situation, a.action), (Situation::NoPeers, None), "{code:?}");
        }
        assert_eq!(advise(&failed(ErrorCode::TorrentNoPeers)).action, Some(RecoveryAction::Retry), "no answer yet: worth another try");
    }

    #[test]
    fn waits_say_what_voltget_does_by_itself_and_when() {
        let f = Facts { state: Some(DownloadState::Queued), waiting: Some(WaitReason::Offline), ..Default::default() };
        assert_eq!(advise(&f), Advice { situation: Situation::WaitingForNetwork, automatic: Automatic::ResumesWhenOnline, action: None, at_unix_ms: None });
        let f = Facts { state: Some(DownloadState::Queued), waiting: Some(WaitReason::Quota), waiting_until_ms: Some(42), ..Default::default() };
        let a = advise(&f);
        assert_eq!((a.situation, a.automatic, a.at_unix_ms), (Situation::WaitingForQuota, Automatic::StartsWhenQuotaResets, Some(42)));
        let f = Facts { state: Some(DownloadState::Queued), waiting: Some(WaitReason::QueueStopped), ..Default::default() };
        assert_eq!(advise(&f).action, Some(RecoveryAction::StartQueue));
    }

    #[test]
    fn a_login_wait_asks_for_the_right_login() {
        let mut f = Facts { state: Some(DownloadState::Queued), waiting: Some(WaitReason::Credentials), error_code: Some(ErrorCode::HttpUnauthorized), ..Default::default() };
        assert_eq!(advise(&f).action, Some(RecoveryAction::UpdateLogin));
        f.error_code = Some(ErrorCode::ProxyAuthRejected);
        assert_eq!(advise(&f).situation, Situation::ProxyLoginRequired);
    }

    #[test]
    fn a_scheduled_retry_keeps_the_reason_and_says_when() {
        let f = Facts {
            state: Some(DownloadState::Queued),
            waiting: Some(WaitReason::Retrying),
            waiting_until_ms: Some(1000),
            error_code: Some(ErrorCode::HttpServerError),
            retryable: true,
            online: true,
            ..Default::default()
        };
        let a = advise(&f);
        assert_eq!((a.situation, a.automatic, a.at_unix_ms), (Situation::TemporaryFailure, Automatic::RetriesAt, Some(1000)));
    }

    #[test]
    fn a_gone_file_points_to_a_mirror_when_there_is_one() {
        assert_eq!(advise(&failed(ErrorCode::HttpNotFound)).action, Some(RecoveryAction::AddSource));
        let mut f = failed(ErrorCode::HttpGone);
        f.compatible_mirror = true;
        assert_eq!(advise(&f).situation, Situation::MirrorAvailable);
    }

    #[test]
    fn storage_failures_are_told_apart() {
        let mut f = failed(ErrorCode::StorageFailed);
        f.folder_available = false;
        assert_eq!(advise(&f).situation, Situation::DestinationUnavailable);
        f.folder_available = true;
        f.short_of_space = true;
        assert_eq!(advise(&f).action, Some(RecoveryAction::FreeSpace));
    }

    #[test]
    fn network_trouble_while_offline_is_the_network() {
        let mut f = failed(ErrorCode::DnsFailed);
        f.online = false;
        assert_eq!(advise(&f).situation, Situation::FailedOffline);
        f.online = true;
        assert_eq!(advise(&f).situation, Situation::TemporaryFailure);
    }

    #[test]
    fn safety_comes_before_everything() {
        let f = Facts { state: Some(DownloadState::Completed), threat: true, ..Default::default() };
        assert_eq!(advise(&f).situation, Situation::ThreatFound);
        assert_eq!(advise(&failed(ErrorCode::InsecureRedirect)).action, None, "a refusal for safety offers no way around it");
    }

    #[test]
    fn a_checksum_failure_offers_a_fresh_download_or_a_mirror() {
        assert_eq!(advise(&failed(ErrorCode::IntegrityMismatch)).action, Some(RecoveryAction::Restart));
    }

    #[test]
    fn every_error_code_gets_advice() {
        // Anything not named falls back on whether a retry makes sense; none
        // may panic or come back Fine.
        let codes: Vec<ErrorCode> = serde_json::from_value(serde_json::json!([
            "unspecified", "internal", "invalid_url", "unsupported_scheme", "http_protocol", "torrent_invalid",
            "torrent_engine_failed", "torrent_already_added", "debrid_unsupported_host", "debrid_refused", "debrid_malformed",
            "debrid_unsupported", "debrid_source_invalid", "debrid_no_sources", "debrid_content_refused", "media_unsupported", "media_drm_protected",
            "media_no_audio_track", "media_manifest_invalid", "media_helper_rejected", "media_helper_failed",
            "media_extraction_failed", "media_not_playable", "media_mixed_content", "media_not_a_stream", "media_choice_gone",
            "media_live_nothing_captured"
        ]))
        .unwrap();
        for c in codes {
            assert_ne!(advise(&failed(c)).situation, Situation::Fine, "{c:?}");
        }
    }
}
