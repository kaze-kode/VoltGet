// SPDX-License-Identifier: AGPL-3.0-only
//! The short, quiet chime a finished download plays (Options › General).
//!
//! The shell plays it through Windows' own sound API rather than the page
//! through WebAudio. A page's `AudioContext` keeps an audio output stream open
//! for the rest of the window's life, and with it the WebView2 audio service
//! process and an audio thread in the renderer: measured on c5 (2026-10-23),
//! about 0.5 CPU-s a minute at idle and a 27 MB process, for a 0.4 s sound.
//! `PlaySoundW` plays the same tone from memory and holds nothing once it ends.
//! It also needs no first click in the window: there is no autoplay policy to
//! unlock.

use std::sync::OnceLock;

const RATE: u32 = 44_100;
/// The page's chime, as it was: 880 Hz then 1320 Hz from 90 ms, a 20 ms
/// rise to 0.08 and an exponential fall to silence at 350 ms, stopped at 400 ms.
const LENGTH_S: f64 = 0.4;
const STEP_AT_S: f64 = 0.09;
const PEAK: f64 = 0.08;
const FLOOR: f64 = 0.0001;
const RISE_S: f64 = 0.02;
const FALL_END_S: f64 = 0.35;

/// The chime as a mono 16-bit PCM WAV image, made once.
fn wav() -> &'static [u8] {
    static WAV: OnceLock<Vec<u8>> = OnceLock::new();
    WAV.get_or_init(|| {
        let n = (RATE as f64 * LENGTH_S) as usize;
        let mut pcm = Vec::with_capacity(n * 2);
        let mut phase = 0.0f64;
        for i in 0..n {
            let t = i as f64 / RATE as f64;
            let f = if t < STEP_AT_S { 880.0 } else { 1320.0 };
            let gain = if t < RISE_S {
                FLOOR * (PEAK / FLOOR).powf(t / RISE_S)
            } else if t < FALL_END_S {
                PEAK * (FLOOR / PEAK).powf((t - RISE_S) / (FALL_END_S - RISE_S))
            } else {
                FLOOR
            };
            let s = (phase.sin() * gain * i16::MAX as f64).round() as i16;
            pcm.extend_from_slice(&s.to_le_bytes());
            // Continuous phase across the step, as an oscillator's is.
            phase = (phase + std::f64::consts::TAU * f / RATE as f64) % std::f64::consts::TAU;
        }
        let mut w = Vec::with_capacity(44 + pcm.len());
        w.extend_from_slice(b"RIFF");
        w.extend_from_slice(&(36 + pcm.len() as u32).to_le_bytes());
        w.extend_from_slice(b"WAVEfmt ");
        w.extend_from_slice(&16u32.to_le_bytes());
        w.extend_from_slice(&1u16.to_le_bytes()); // PCM
        w.extend_from_slice(&1u16.to_le_bytes()); // mono
        w.extend_from_slice(&RATE.to_le_bytes());
        w.extend_from_slice(&(RATE * 2).to_le_bytes());
        w.extend_from_slice(&2u16.to_le_bytes());
        w.extend_from_slice(&16u16.to_le_bytes());
        w.extend_from_slice(b"data");
        w.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
        w.extend_from_slice(&pcm);
        w
    })
}

/// Play the chime, without waiting for it. False when Windows would not play
/// it (no output device, sounds turned off): the page says so once (GUI-044).
pub fn play_chime() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY, SND_NODEFAULT};
        // SAFETY: with SND_MEMORY the first argument is the WAV image itself.
        // It is static, so it outlives the asynchronous playback.
        unsafe { PlaySoundW(wav().as_ptr() as *const u16, std::ptr::null_mut(), SND_MEMORY | SND_ASYNC | SND_NODEFAULT) != 0 }
    }
    #[cfg(target_os = "linux")]
    {
        linux::play()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    false
}

/// Linux: the same tone through the sound server's own player, from the
/// system's folder only: `paplay` (PulseAudio, and PipeWire's Pulse service)
/// reads the WAV image on its standard input; without it, `canberra-gtk-play`
/// plays the desktop theme's "complete" sound. False when neither is there.
#[cfg(target_os = "linux")]
mod linux {
    use std::io::Write;
    use std::process::{Command, Stdio};

    pub fn play() -> bool {
        if let Some(paplay) = program("paplay") {
            let child = Command::new(paplay).args(["--client-name=VoltGet", "--stream-name=chime"]).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
            if let Ok(mut child) = child {
                let stdin = child.stdin.take();
                // Fed and reaped off the caller's thread: playing never waits.
                let _ = std::thread::Builder::new().name("voltget-chime".into()).spawn(move || {
                    if let Some(mut s) = stdin {
                        let _ = s.write_all(super::wav());
                    }
                    let _ = child.wait();
                });
                return true;
            }
        }
        if let Some(canberra) = program("canberra-gtk-play") {
            if let Ok(mut child) = Command::new(canberra).args(["-i", "complete", "-d", "VoltGet"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() {
                let _ = std::thread::Builder::new().name("voltget-chime".into()).spawn(move || {
                    let _ = child.wait();
                });
                return true;
            }
        }
        false
    }

    /// `/usr/bin/<name>`, never one found on `PATH`.
    fn program(name: &str) -> Option<std::path::PathBuf> {
        let p = std::path::Path::new("/usr/bin").join(name);
        p.is_file().then_some(p)
    }
}
