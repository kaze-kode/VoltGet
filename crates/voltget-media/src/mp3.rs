// SPDX-License-Identifier: AGPL-3.0-only
//! An independent check that bytes are really an MP3 (MPEG audio Layer III).
//!
//! VoltGet's MP3 files are encoded by FFmpeg, and FFmpeg's own prober would
//! read them back. This walks the MPEG audio frames itself, sharing nothing
//! with the encoder, so a file that is not genuinely Layer III — an AAC or Opus
//! stream with an `.mp3` name, a truncated write, junk between frames — is
//! caught by code that did not make it.
//!
//! The reader is the caller's (a file, a buffer); nothing here opens files.
//! Input is treated as hostile: every header is validated before its length
//! is trusted, a frame is at most [`MAX_FRAME`] bytes, and tags are bounded.

use std::io::{self, Read};

/// The largest Layer III frame: MPEG-1, 320 kbit/s at 32 kHz, padded.
pub const MAX_FRAME: usize = 1441;
/// The largest ID3v2 tag accepted before the audio (cover art included).
pub const MAX_ID3V2: u64 = 16 * 1024 * 1024;

/// MPEG version of the frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum MpegVersion {
    /// MPEG-1 (32, 44.1, 48 kHz).
    Mpeg1,
    /// MPEG-2 LSF (16, 22.05, 24 kHz).
    Mpeg2,
    /// MPEG-2.5 (8, 11.025, 12 kHz).
    Mpeg25,
}

/// What a valid MP3 holds.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Mp3Report {
    /// MPEG version, the same in every frame.
    pub version: MpegVersion,
    /// Sample rate in Hz, the same in every frame.
    pub sample_rate: u32,
    /// 1 or 2.
    pub channels: u8,
    /// Audio frames (an Xing/Info header frame is not counted).
    pub frames: u64,
    /// Audio bytes in those frames.
    pub audio_bytes: u64,
    /// Playing time from the frame count, in seconds.
    pub duration_secs: f64,
    /// Mean bitrate over the audio frames, in bit/s.
    pub mean_bitrate: u32,
    /// Lowest and highest frame bitrate in kbit/s (equal for CBR).
    pub bitrate_range_kbps: (u16, u16),
    /// The first frame is a Xing (VBR) or Info (CBR) header.
    pub xing: bool,
    /// The encoder tag in that header, when it names LAME (e.g. `LAME3.100`).
    pub lame_tag: Option<String>,
    /// An ID3v2 tag precedes the audio.
    pub id3v2: bool,
    /// An ID3v1 tag ends the file.
    pub id3v1: bool,
}

/// Why bytes are not a valid MP3.
#[derive(Debug, thiserror::Error, PartialEq)]
pub enum Mp3Error {
    /// Reading failed.
    #[error("could not be read: {0}")]
    Read(String),
    /// No frame where the audio should start.
    #[error("no MPEG audio frame at byte {0}")]
    NoFrame(u64),
    /// A frame that is not Layer III (Layer I/II, or not MPEG audio at all).
    #[error("frame {frame} is not MPEG Layer III")]
    NotLayer3 {
        /// Frame index.
        frame: u64,
    },
    /// Version, sample rate or channels change between frames.
    #[error("frame {frame} changes the stream's format")]
    Inconsistent {
        /// Frame index.
        frame: u64,
    },
    /// Bytes that are neither a frame nor an end tag.
    #[error("{bytes} bytes of junk at byte {at}")]
    Junk {
        /// Offset of the junk.
        at: u64,
        /// How many bytes until the end.
        bytes: u64,
    },
    /// The last frame is cut short.
    #[error("the last frame is cut short ({have} of {want} bytes)")]
    Truncated {
        /// Bytes present.
        have: usize,
        /// Bytes the header announced.
        want: usize,
    },
    /// No audio frames at all.
    #[error("no audio frames")]
    Empty,
    /// An ID3v2 tag larger than [`MAX_ID3V2`].
    #[error("an ID3v2 tag of {0} bytes is too large")]
    TagTooLarge(u64),
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Header {
    version: MpegVersion,
    bitrate_kbps: u16,
    sample_rate: u32,
    channels: u8,
    len: usize,
    samples: u32,
}

const BITRATE_V1_L3: [u16; 15] = [0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320];
const BITRATE_V2_L3: [u16; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];

/// `Ok(None)`: not an MPEG audio sync at all. `Err`: MPEG audio, but not a
/// usable Layer III frame (another layer, a reserved field, free format).
fn header(b: [u8; 4]) -> Result<Option<Header>, ()> {
    if b[0] != 0xff || b[1] & 0xe0 != 0xe0 {
        return Ok(None);
    }
    let version = match (b[1] >> 3) & 0b11 {
        0b11 => MpegVersion::Mpeg1,
        0b10 => MpegVersion::Mpeg2,
        0b00 => MpegVersion::Mpeg25,
        _ => return Err(()),
    };
    if (b[1] >> 1) & 0b11 != 0b01 {
        return Err(()); // Layer I, II or reserved
    }
    let bi = (b[2] >> 4) as usize;
    if bi == 0 || bi == 15 {
        return Err(()); // free format or bad
    }
    let bitrate_kbps = if version == MpegVersion::Mpeg1 { BITRATE_V1_L3[bi] } else { BITRATE_V2_L3[bi] };
    let base = match (b[2] >> 2) & 0b11 {
        0 => 44_100,
        1 => 48_000,
        2 => 32_000,
        _ => return Err(()),
    };
    let sample_rate = match version {
        MpegVersion::Mpeg1 => base,
        MpegVersion::Mpeg2 => base / 2,
        MpegVersion::Mpeg25 => base / 4,
    };
    let padding = ((b[2] >> 1) & 1) as usize;
    let channels = if (b[3] >> 6) == 0b11 { 1 } else { 2 };
    let (coef, samples) = if version == MpegVersion::Mpeg1 { (144, 1152) } else { (72, 576) };
    let len = coef * bitrate_kbps as usize * 1000 / sample_rate as usize + padding;
    Ok(Some(Header { version, bitrate_kbps, sample_rate, channels, len, samples }))
}

/// Offset of the Xing/Info tag in a frame's body (after the 4-byte header).
fn side_info_len(h: &Header) -> usize {
    match (h.version, h.channels) {
        (MpegVersion::Mpeg1, 1) => 17,
        (MpegVersion::Mpeg1, _) => 32,
        (_, 1) => 9,
        _ => 17,
    }
}

fn read_up_to<R: Read>(r: &mut R, buf: &mut [u8]) -> Result<usize, Mp3Error> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(Mp3Error::Read(e.to_string())),
        }
    }
    Ok(n)
}

fn skip<R: Read>(r: &mut R, mut n: u64) -> Result<u64, Mp3Error> {
    let mut buf = [0u8; 8192];
    let mut skipped = 0;
    while n > 0 {
        let want = n.min(buf.len() as u64) as usize;
        let got = read_up_to(r, &mut buf[..want])?;
        if got == 0 {
            break;
        }
        skipped += got as u64;
        n -= got as u64;
    }
    Ok(skipped)
}

/// Walk every frame of an MP3 and report what it holds, or why it is not one.
pub fn scan<R: Read>(r: R) -> Result<Mp3Report, Mp3Error> {
    let mut r = r;
    let mut head = [0u8; 10];
    let n = read_up_to(&mut r, &mut head)?;
    let mut pos: u64 = 0;
    let mut id3v2 = false;
    let lead: Vec<u8> = if n == 10 && &head[..3] == b"ID3" {
        let size = head[6..10].iter().fold(0u64, |acc, b| (acc << 7) | u64::from(b & 0x7f));
        let footer = if head[5] & 0x10 != 0 { 10 } else { 0 };
        let total = size + footer;
        if total > MAX_ID3V2 {
            return Err(Mp3Error::TagTooLarge(total));
        }
        pos = 10 + skip(&mut r, total)?;
        id3v2 = true;
        Vec::new()
    } else {
        head[..n].to_vec()
    };
    let mut r = io::Cursor::new(lead).chain(r);

    let mut first: Option<Header> = None;
    let (mut frames, mut audio_bytes, mut samples, mut index) = (0u64, 0u64, 0u64, 0u64);
    let (mut lo, mut hi) = (u16::MAX, 0u16);
    let mut xing = false;
    let mut lame_tag = None;
    let mut id3v1 = false;
    let mut body = vec![0u8; MAX_FRAME];

    loop {
        let mut hb = [0u8; 4];
        let got = read_up_to(&mut r, &mut hb)?;
        if got == 0 {
            break;
        }
        if got >= 3 && &hb[..3] == b"TAG" {
            // ID3v1: exactly 128 bytes, then the end of the file.
            let mut tail = [0u8; 125];
            let more = read_up_to(&mut r, &mut tail)?;
            if got + more == 128 {
                id3v1 = true;
                break;
            }
            return Err(Mp3Error::Junk { at: pos, bytes: (got + more) as u64 + skip(&mut r, u64::MAX)? });
        }
        let h = match (got, header(hb)) {
            (4, Ok(Some(h))) => h,
            (4, Err(())) => return Err(Mp3Error::NotLayer3 { frame: index }),
            _ if first.is_none() => return Err(Mp3Error::NoFrame(pos)),
            _ => return Err(Mp3Error::Junk { at: pos, bytes: got as u64 + skip(&mut r, u64::MAX)? }),
        };
        if let Some(f) = first {
            if (f.version, f.sample_rate, f.channels) != (h.version, h.sample_rate, h.channels) {
                return Err(Mp3Error::Inconsistent { frame: index });
            }
        }
        let want = h.len - 4;
        let have = read_up_to(&mut r, &mut body[..want])?;
        if have < want {
            return Err(Mp3Error::Truncated { have: have + 4, want: h.len });
        }
        let at = side_info_len(&h);
        let is_header_frame = first.is_none() && matches!(body.get(at..at + 4), Some(b"Xing") | Some(b"Info"));
        if is_header_frame {
            xing = true;
            // The encoder tag follows the Xing fields, 120 bytes in.
            if let Some(t) = body.get(at + 120..at + 129) {
                if t.starts_with(b"LAME") || t.starts_with(b"Lavc") {
                    lame_tag = Some(String::from_utf8_lossy(t).trim_end_matches([' ', ' ']).to_string());
                }
            }
        } else {
            frames += 1;
            audio_bytes += h.len as u64;
            samples += u64::from(h.samples);
            lo = lo.min(h.bitrate_kbps);
            hi = hi.max(h.bitrate_kbps);
        }
        first.get_or_insert(h);
        pos += h.len as u64;
        index += 1;
    }

    let Some(f) = first else { return Err(Mp3Error::NoFrame(pos)) };
    if frames == 0 {
        return Err(Mp3Error::Empty);
    }
    let duration_secs = samples as f64 / f.sample_rate as f64;
    Ok(Mp3Report {
        version: f.version,
        sample_rate: f.sample_rate,
        channels: f.channels,
        frames,
        audio_bytes,
        duration_secs,
        mean_bitrate: (audio_bytes as f64 * 8.0 / duration_secs).round() as u32,
        bitrate_range_kbps: (lo, hi),
        xing,
        lame_tag,
        id3v2,
        id3v1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A valid MPEG-1 Layer III frame header plus a zero body.
    fn frame(bitrate_index: u8, padding: bool, mono: bool) -> Vec<u8> {
        let b2 = (bitrate_index << 4) | if padding { 0b10 } else { 0 }; // 44.1 kHz
        let b3 = if mono { 0b1100_0000 } else { 0 };
        let h = [0xff, 0xfb, b2, b3];
        let len = header(h).unwrap().unwrap().len;
        let mut f = h.to_vec();
        f.resize(len, 0);
        f
    }

    #[test]
    fn frames_are_counted_and_timed() {
        let mut bytes = Vec::new();
        for i in 0..100 {
            bytes.extend(frame(9, i % 3 == 0, false)); // 128 kbit/s
        }
        let r = scan(&bytes[..]).unwrap();
        assert_eq!(r.frames, 100);
        assert_eq!(r.sample_rate, 44_100);
        assert_eq!(r.channels, 2);
        assert!((r.duration_secs - 100.0 * 1152.0 / 44_100.0).abs() < 1e-9);
        assert_eq!(r.bitrate_range_kbps, (128, 128));
        assert!((r.mean_bitrate as i64 - 128_000).abs() < 1_000);
    }

    #[test]
    fn tags_around_the_audio_are_allowed() {
        let mut bytes = b"ID3\x04\x00\x00\x00\x00\x00\x0a".to_vec();
        bytes.extend([0u8; 10]);
        bytes.extend(frame(9, false, true));
        bytes.extend(frame(5, false, true));
        let mut v1 = b"TAG".to_vec();
        v1.resize(128, b' ');
        bytes.extend(v1);
        let r = scan(&bytes[..]).unwrap();
        assert!(r.id3v2 && r.id3v1);
        assert_eq!(r.frames, 2);
        assert_eq!(r.channels, 1);
        assert_eq!(r.bitrate_range_kbps, (64, 128));
    }

    #[test]
    fn a_xing_frame_is_a_header_not_audio() {
        let mut first = frame(9, false, false);
        first[4 + 32..4 + 36].copy_from_slice(b"Info");
        first[4 + 32 + 120..4 + 32 + 129].copy_from_slice(b"LAME3.100");
        let mut bytes = first;
        bytes.extend(frame(9, false, false));
        let r = scan(&bytes[..]).unwrap();
        assert!(r.xing);
        assert_eq!(r.lame_tag.as_deref(), Some("LAME3.100"));
        assert_eq!(r.frames, 1);
    }

    #[test]
    fn what_is_not_an_mp3_is_refused() {
        // AAC in ADTS: sync 0xFFF but layer bits 00.
        assert!(matches!(scan(&[0xff, 0xf1, 0x50, 0x80, 0, 0, 0][..]), Err(Mp3Error::NotLayer3 { frame: 0 })));
        // An MP4 / M4A box.
        assert!(matches!(scan(&b"\0\0\0\x20ftypM4A "[..]), Err(Mp3Error::NoFrame(0))));
        // Ogg/Opus.
        assert!(matches!(scan(&b"OggS\0\x02"[..]), Err(Mp3Error::NoFrame(0))));
        // Layer II.
        assert!(matches!(scan(&[0xff, 0xfd, 0x90, 0x00][..]), Err(Mp3Error::NotLayer3 { .. })));
        // Nothing.
        assert!(matches!(scan(&b""[..]), Err(Mp3Error::NoFrame(0))));
    }

    #[test]
    fn damage_is_found() {
        let mut bytes = frame(9, false, false);
        bytes.extend(frame(9, false, false));
        let cut = bytes.len() - 10;
        assert!(matches!(scan(&bytes[..cut]), Err(Mp3Error::Truncated { .. })));
        let mut junk = bytes.clone();
        junk.extend(b"garbage after the audio");
        assert!(matches!(scan(&junk[..]), Err(Mp3Error::Junk { .. })));
        let mut mixed = frame(9, false, false);
        mixed.extend(frame(9, false, true));
        assert!(matches!(scan(&mixed[..]), Err(Mp3Error::Inconsistent { frame: 1 })));
        let mut tag = b"ID3\x04\x00\x00\x7f\x7f\x7f\x7f".to_vec();
        tag.extend([0u8; 4]);
        assert!(matches!(scan(&tag[..]), Err(Mp3Error::TagTooLarge(_))));
    }
}
