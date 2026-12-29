// SPDX-License-Identifier: AGPL-3.0-only
//! Finishing a media download with the system's own muxer (`track_tool`),
//! where there is no FFmpeg: the same order as `finish` (make, check,
//! publish), copies only.
//!
//! The check is the copy's own count: what was written is read back from the
//! finished file, sample by sample, and must be all there, the kinds that
//! were asked for, and as long as the source says it plays.

use super::finish::{duration_ok, FinalSpec};
use super::*;
use crate::dto::MediaVerification;
use crate::track_tool::{CopyInput, CopyJob, TrackRead, TrackSort, TrackTool, TrackToolError};

impl From<TrackToolError> for MediaFailure {
    fn from(e: TrackToolError) -> Self {
        match e {
            TrackToolError::Cancelled => MediaFailure::Cancelled,
            TrackToolError::Storage(w) => MediaFailure::Storage(std::io::Error::other(w)),
            TrackToolError::Failed(w) => MediaFailure::NotPlayable(w),
        }
    }
}

/// The first time a transport stream shows, in seconds: the earliest
/// presentation time among its tracks' first packets. Subtitles are timed
/// against it. `None` for anything else.
pub(super) async fn ts_start(path: &Path) -> Option<f64> {
    use tokio::io::AsyncReadExt;
    let mut head = Vec::new();
    tokio::fs::File::open(path).await.ok()?.take(188 * 4096).read_to_end(&mut head).await.ok()?;
    first_pts(&head).map(|t| t as f64 / 90_000.0)
}

fn first_pts(head: &[u8]) -> Option<u64> {
    let mut seen = std::collections::HashMap::new();
    for p in head.chunks_exact(188) {
        if p[0] != 0x47 {
            return None;
        }
        let (starts, pid) = (p[1] & 0x40 != 0, u16::from(p[1] & 0x1f) << 8 | u16::from(p[2]));
        let at = match p[3] >> 4 & 3 {
            1 => 4,
            3 => 5 + usize::from(p[4]),
            _ => continue,
        };
        let Some(pes) = p.get(at..).filter(|b| starts && b.len() >= 14 && b[..3] == [0, 0, 1] && b[7] & 0x80 != 0) else { continue };
        let t = u64::from(pes[9] >> 1 & 7) << 30 | u64::from(pes[10]) << 22 | u64::from(pes[11] >> 1) << 15 | u64::from(pes[12]) << 7 | u64::from(pes[13] >> 1);
        seen.entry(pid).or_insert(t);
    }
    seen.into_values().min()
}

fn of(tracks: &[TrackRead], sort: TrackSort) -> Option<&TrackRead> {
    tracks.iter().find(|t| t.sort == sort && t.samples > 0)
}

impl Run<'_> {
    /// The system's muxer, when it is what finishes this job.
    pub(super) fn system_tool(&self) -> Option<Arc<dyn TrackTool>> {
        if self.job.helpers.is_some() {
            return None;
        }
        self.job.track_tool.clone()
    }

    async fn with_tool<T: Send + 'static>(&self, tool: &Arc<dyn TrackTool>, f: impl FnOnce(&dyn TrackTool, &Arc<AtomicBool>) -> Result<T, TrackToolError> + Send + 'static) -> Result<T, MediaFailure> {
        let (tool, cancel) = (tool.clone(), self.cancel.clone());
        let r = tokio::task::spawn_blocking(move || f(&*tool, &cancel)).await;
        r.map_err(|e| MediaFailure::Storage(std::io::Error::other(e.to_string())))?.map_err(Into::into)
    }

    /// Sequences that each start their clock anew, as one track file.
    pub(super) async fn join_by_system(&self, parts: &[PathBuf], out: &Path, container: &str) -> Result<(), MediaFailure> {
        let Some(tool) = self.system_tool() else {
            return Err(MediaFailure::HelperRequired { helper: "FFmpeg", why: "joining a stream whose parts restart their timestamps needs FFmpeg" });
        };
        let job = CopyJob { inputs: vec![CopyInput { files: parts.to_vec(), video: true, audio: true, lead_us: 0 }], output: out.to_path_buf(), container: container.to_string() };
        let _turn = self.heavy_turn().await?;
        self.with_tool(&tool, move |t, c| t.copy(&job, c)).await.map(drop)
    }

    pub(super) async fn finalise_by_system(
        &self,
        tool: Arc<dyn TrackTool>,
        tracks: Vec<TrackFile>,
        spec: FinalSpec,
        stem: &str,
        on_phase: &(impl Fn(Phase) + Send + Sync),
    ) -> Result<MediaOutcome, MediaFailure> {
        if spec.to_mp3 {
            return Err(MediaFailure::HelperRequired { helper: "FFmpeg", why: "converting to MP3 needs FFmpeg" });
        }
        let wanted = self.job.container;
        if wanted == MediaContainer::Mkv {
            return Err(MediaFailure::ContainerUnfit("MKV files cannot be made on this device; choose MP4 or the original".into()));
        }
        if let [one] = tracks.as_slice() {
            // As delivered: asked for, or already what it would become.
            let ext = extension_of(&one.path);
            let alone = one.kind == TrackKind::Audio;
            let keep = match wanted {
                _ if spec.audio_only && !alone => false,
                MediaContainer::Original => true,
                MediaContainer::Mp4 => ext == "mp4" || (alone && ext == "m4a"),
                _ => ext != "ts" && ext != "aac",
            };
            if keep {
                return self.publish_beside(&one.path, stem, &ext, kept(&ext, &ext), &spec).await;
            }
        }
        self.room_to_finish(&tracks, &spec)?;
        let copier = tool.copier();
        let read = |path: &Path| {
            let path = path.to_path_buf();
            self.with_tool(&tool, move |t, c| t.read(&path, c))
        };

        let (inputs, source, want_video, want_audio, must) = match tracks.as_slice() {
            [one] => {
                let audio_only = spec.audio_only || one.kind == TrackKind::Audio;
                // Taking the sound out of a picture, and a file type that was
                // chosen, are a copy or nothing. A transport stream is better
                // off in its usual file, and whole as it is.
                let must = (audio_only && one.kind != TrackKind::Audio) || wanted == MediaContainer::Mp4;
                let input = CopyInput { files: vec![one.path.clone()], video: !audio_only, audio: one.kind != TrackKind::Video, lead_us: 0 };
                (vec![input], extension_of(&one.path), !audio_only, one.kind != TrackKind::Video, must)
            }
            [a, b] => {
                let (video, audio) = if a.kind == TrackKind::Audio { (b, a) } else { (a, b) };
                on_phase(Phase::Merging);
                let (v, a) = match (ts_start(&video.path).await, ts_start(&audio.path).await) {
                    (Some(v), Some(a)) => (v, a),
                    _ => (0.0, 0.0),
                };
                let lead = |t: f64| ((t - v.min(a)) * 1e6) as i64;
                let inputs = vec![
                    CopyInput { files: vec![video.path.clone()], video: true, audio: false, lead_us: lead(v) },
                    CopyInput { files: vec![audio.path.clone()], video: false, audio: true, lead_us: lead(a) },
                ];
                (inputs, format!("{}+{}", extension_of(&video.path), extension_of(&audio.path)), true, true, true)
            }
            _ => return Err(MediaFailure::Media(MediaError::NoTrack)),
        };
        let operation = if inputs.len() > 1 { MediaOperation::Muxed } else { MediaOperation::Remuxed };

        // What the tracks really are, whatever the manifest called them.
        let turn = self.heavy_turn().await?;
        let (mut v, mut a) = (None, None);
        for i in &inputs {
            let found = match read(&i.files[0]).await {
                Ok(f) => f,
                Err(MediaFailure::Cancelled) => return Err(MediaFailure::Cancelled),
                Err(e) if must => return Err(e),
                Err(_) => Vec::new(),
            };
            if i.video {
                v = v.or(of(&found, TrackSort::Video).cloned());
            }
            if i.audio {
                a = a.or(of(&found, TrackSort::Audio).cloned());
            }
        }
        if must && ((want_video && v.is_none()) || (want_audio && a.is_none() && (inputs.len() > 1 || !want_video))) {
            return Err(MediaFailure::NotPlayable("a downloaded track has no usable stream".into()));
        }
        let container = if v.is_none() && a.is_none() { None } else { copier.container(v.as_ref().map(|t| Some(t.video_codec())), a.as_ref().map(|t| Some(t.audio_codec()))) };

        let mut made = None;
        match container {
            Some(container) => {
                let temp = self.parts.join(format!("final.{container}"));
                let _ = tokio::fs::remove_file(&temp).await;
                let job = CopyJob { inputs, output: temp.clone(), container: container.to_string() };
                let done = async {
                    let wrote = self.with_tool(&tool, move |t, c| t.copy(&job, c)).await?;
                    on_phase(Phase::Verifying);
                    let have = read(&temp).await?;
                    check(&wrote, &have, want_video && v.is_some(), want_audio && a.is_some(), spec.expected_secs)
                }
                .await;
                match done {
                    Ok(verified) => {
                        let mut output = MediaOutput::new(source.clone(), container, operation);
                        output.verified = Some(verified);
                        made = Some((temp, container.to_string(), output));
                    }
                    Err(e) => {
                        let _ = tokio::fs::remove_file(&temp).await;
                        if must || matches!(e, MediaFailure::Cancelled | MediaFailure::Storage(_)) {
                            return Err(e);
                        }
                        tracing::warn!(error = ?e, "the system could not copy the stream into its usual file; keeping it as delivered");
                    }
                }
            }
            None if must => {
                let names = [v.as_ref(), a.as_ref()].into_iter().flatten().map(|t| t.codec.as_str()).collect::<Vec<_>>().join(" and ");
                return Err(MediaFailure::ContainerUnfit(format!("this device cannot put {names} into one file")));
            }
            None => {}
        }
        drop(turn);
        let (ready, ext, output) = made.unwrap_or_else(|| (tracks[0].path.clone(), source.clone(), kept(&source, &source)));
        self.publish_beside(&ready, stem, &ext, output, &spec).await
    }
}

/// Every sample written is in the file, and it plays as long as the source.
fn check(wrote: &[TrackRead], have: &[TrackRead], want_video: bool, want_audio: bool, expected_secs: Option<f64>) -> Result<MediaVerification, MediaFailure> {
    for (want, sort, name) in [(want_video, TrackSort::Video, "picture"), (want_audio, TrackSort::Audio, "sound")] {
        if !want {
            continue;
        }
        let sent = of(wrote, sort).map_or(0, |t| t.samples);
        let found = of(have, sort).map_or(0, |t| t.samples);
        if sent == 0 || found != sent {
            return Err(MediaFailure::NotPlayable(format!("the finished file holds {found} of {sent} pieces of its {name}")));
        }
    }
    let longest = have.iter().map(|t| t.duration_ms).max().unwrap_or(0);
    if let Some(expected) = expected_secs {
        let actual = longest as f64 / 1000.0;
        if !duration_ok(actual, expected) {
            return Err(MediaFailure::NotPlayable(format!("the file plays {actual:.1} s, but the source is {expected:.1} s")));
        }
    }
    let (v, a) = (of(have, TrackSort::Video), of(have, TrackSort::Audio));
    Ok(MediaVerification {
        format: String::new(),
        video_codec: v.map(|t| t.codec.clone()),
        audio_codec: a.map(|t| t.codec.clone()),
        height: v.and_then(|t| t.height),
        duration_ms: longest,
        expected_ms: expected_secs.map(|s| (s * 1000.0) as u64),
        audio_language: None,
        mp3_frames: None,
        // Read from end to end, not decoded.
        decoded: false,
    })
}

#[cfg(test)]
mod tests {
    use super::first_pts;

    #[test]
    fn a_transport_streams_clock_is_read_from_its_packets() {
        let packet = |pid: u8, pts: u64, stuffed: bool| {
            let mut p = vec![0x47, 0x40, pid, 0x10];
            if stuffed {
                p[3] = 0x30;
                p.extend([3, 0, 0xff, 0xff]);
            }
            p.extend([0, 0, 1, 0xe0, 0, 0, 0x80, 0x80, 5]);
            p.extend([0x21 | (pts >> 30 & 7) as u8 * 2, (pts >> 22) as u8, ((pts >> 14) & 0xfe) as u8 | 1, (pts >> 7) as u8, ((pts << 1) & 0xfe) as u8 | 1]);
            p.resize(188, 0xff);
            p
        };
        let first = 10 * 90_000;
        let stream = [packet(1, first + 3600, false), packet(2, first, true), packet(1, first + 9000, true)].concat();
        assert_eq!(first_pts(&stream), Some(first));
        assert_eq!(first_pts(&packet(1, (1 << 33) - 1, false)), Some((1 << 33) - 1));
        assert_eq!(first_pts(b"not a transport stream"), None);
        assert_eq!(first_pts(&[0u8; 400]), None);
    }
}
