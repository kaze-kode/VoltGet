// SPDX-License-Identifier: AGPL-3.0-only
//! WebVTT: joining a segmented subtitle track into one file with correct
//! timing, and checking that text really is WebVTT.
//!
//! HLS delivers subtitles as many small WebVTT files. Each may carry an
//! `X-TIMESTAMP-MAP=MPEGTS:<90 kHz>,LOCAL:<time>` header saying how its cue
//! times line up with the video's timestamps (RFC 8216 §3.5). The joined file
//! gives every cue its time from the start of the video:
//!
//! `cue - LOCAL + MPEGTS / 90000 - video_start`
//!
//! where `video_start` is the first video timestamp (read from the
//! downloaded video by the caller). A segment without the header keeps its
//! times. Cues repeated across segment boundaries are kept once; cue text,
//! settings and inline `<hh:mm:ss.ttt>` timestamps are preserved (the latter
//! shifted too). Input is hostile: sizes and counts are bounded and nothing
//! is interpreted as markup.

use std::fmt::Write as _;

/// Most bytes of joined text accepted.
pub const MAX_BYTES: usize = 32 * 1024 * 1024;
/// Most cues accepted.
pub const MAX_CUES: usize = 500_000;

/// Why text could not be used as WebVTT.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum VttError {
    /// It does not begin with `WEBVTT`.
    #[error("not WebVTT")]
    NotWebVtt,
    /// Larger than [`MAX_BYTES`] or more cues than [`MAX_CUES`].
    #[error("subtitle track too large")]
    TooLarge,
}

/// One cue.
#[derive(Debug, Clone, PartialEq)]
struct Cue {
    start: f64,
    end: f64,
    settings: String,
    id: Option<String>,
    text: String,
}

/// Seconds from a WebVTT timestamp (`mm:ss.ttt` or `hh:mm:ss.ttt`).
fn parse_time(s: &str) -> Option<f64> {
    let s = s.trim();
    let (hms, ms) = s.split_once('.')?;
    if ms.len() != 3 || !ms.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let parts: Vec<&str> = hms.split(':').collect();
    let nums: Option<Vec<u64>> = parts.iter().map(|p| (!p.is_empty() && p.len() <= 6 && p.bytes().all(|b| b.is_ascii_digit())).then(|| p.parse().ok()).flatten()).collect();
    let nums = nums?;
    let (h, m, sec) = match nums.as_slice() {
        [m, s] => (0, *m, *s),
        [h, m, s] => (*h, *m, *s),
        _ => return None,
    };
    if m > 59 && parts.len() == 3 || sec > 59 {
        return None;
    }
    Some(h as f64 * 3600.0 + m as f64 * 60.0 + sec as f64 + ms.parse::<f64>().ok()? / 1000.0)
}

fn format_time(t: f64) -> String {
    let ms_total = (t.max(0.0) * 1000.0).round() as u64;
    let (h, rest) = (ms_total / 3_600_000, ms_total % 3_600_000);
    let (m, rest) = (rest / 60_000, rest % 60_000);
    let (s, ms) = (rest / 1000, rest % 1000);
    format!("{h:02}:{m:02}:{s:02}.{ms:03}")
}

/// The longest inline timestamp tag looked for (`hhhhh:mm:ss.ttt` and room).
const TAG_MAX: usize = 32;

/// Shift inline `<hh:mm:ss.ttt>` timestamps in cue text.
fn shift_inline(text: &str, offset: f64) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(i) = rest.find('<') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        // A timestamp tag is short: its `>` is looked for only in the next
        // few bytes, so a cue of many `<` is read once, not once per `<`
        // (SEC-14).
        let near = &after.as_bytes()[..after.len().min(TAG_MAX)];
        match near.iter().position(|b| *b == b'>') {
            Some(j) if parse_time(&after[..j]).is_some() => {
                let t = parse_time(&after[..j]).unwrap() + offset;
                out.push('<');
                out.push_str(&format_time(t));
                out.push('>');
                rest = &after[j + 1..];
            }
            _ => {
                out.push('<');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// One parsed document: its cues, its timestamp map offset, and its STYLE blocks.
type Parsed = (Vec<Cue>, Option<f64>, Vec<String>);

/// The cues of one WebVTT document and its timestamp map offset (seconds to
/// add to its cue times, before the video start is subtracted).
fn parse(doc: &str) -> Result<Parsed, VttError> {
    let doc = doc.strip_prefix('\u{feff}').unwrap_or(doc);
    let normalised = doc.replace("\r\n", "\n").replace('\r', "\n");
    let mut blocks = normalised.split("\n\n");
    let header = blocks.next().unwrap_or("");
    if !(header.starts_with("WEBVTT") && header[6..].chars().next().is_none_or(|c| c == ' ' || c == '\t' || c == '\n')) {
        return Err(VttError::NotWebVtt);
    }
    let mut map = None;
    for line in header.lines() {
        if let Some(v) = line.strip_prefix("X-TIMESTAMP-MAP=") {
            let mut mpegts = None;
            let mut local = None;
            for part in v.split(',') {
                if let Some(x) = part.trim().strip_prefix("MPEGTS:") {
                    mpegts = x.trim().parse::<u64>().ok().filter(|x| *x < (1u64 << 33));
                } else if let Some(x) = part.trim().strip_prefix("LOCAL:") {
                    local = parse_time(x);
                }
            }
            if let (Some(m), Some(l)) = (mpegts, local) {
                map = Some(m as f64 / 90_000.0 - l);
            }
        }
    }
    let mut cues = Vec::new();
    let mut styles = Vec::new();
    for block in blocks {
        let block = block.trim_matches('\n');
        if block.is_empty() || block.starts_with("NOTE") {
            continue;
        }
        if block.starts_with("STYLE") || block.starts_with("REGION") {
            styles.push(block.to_string());
            continue;
        }
        let mut lines = block.lines();
        let Some(first) = lines.next() else { continue };
        let (id, timing) = if first.contains("-->") {
            (None, first)
        } else {
            match lines.next() {
                Some(t) if t.contains("-->") => (Some(first.to_string()), t),
                _ => continue,
            }
        };
        let Some((a, b)) = timing.split_once("-->") else { continue };
        let mut b_parts = b.trim().splitn(2, [' ', '\t']);
        let (Some(start), Some(end)) = (parse_time(a), b_parts.next().and_then(parse_time)) else { continue };
        if end < start {
            continue;
        }
        let settings = b_parts.next().unwrap_or("").trim().to_string();
        let text = lines.collect::<Vec<_>>().join("\n");
        cues.push(Cue { start, end, settings, id, text });
        if cues.len() > MAX_CUES {
            return Err(VttError::TooLarge);
        }
    }
    Ok((cues, map, styles))
}

/// Whether text is WebVTT (begins with `WEBVTT`, after an optional BOM).
pub fn is_webvtt(text: &str) -> bool {
    parse_header_only(text)
}

fn parse_header_only(text: &str) -> bool {
    let t = text.strip_prefix('\u{feff}').unwrap_or(text);
    t.starts_with("WEBVTT") && t[6..].chars().next().is_none_or(|c| c == ' ' || c == '\t' || c == '\n' || c == '\r')
}

/// Join a track's WebVTT segments, in order, into one document timed from
/// the video's start (`video_start_secs`; 0 when not known). Returns the
/// document and its cue count.
pub fn join(segments: &[String], video_start_secs: f64) -> Result<(String, usize), VttError> {
    if segments.iter().map(String::len).sum::<usize>() > MAX_BYTES {
        return Err(VttError::TooLarge);
    }
    let mut all: Vec<Cue> = Vec::new();
    let mut styles: Vec<String> = Vec::new();
    for (i, seg) in segments.iter().enumerate() {
        let (cues, map, st) = parse(seg)?;
        if i == 0 {
            styles = st;
        }
        let offset = map.map(|m| m - video_start_secs).unwrap_or(0.0);
        for mut c in cues {
            c.start += offset;
            c.end += offset;
            if offset != 0.0 {
                c.text = shift_inline(&c.text, offset);
            }
            if c.end <= 0.0 {
                continue;
            }
            c.start = c.start.max(0.0);
            // A cue repeated at a segment boundary: once.
            if all.iter().rev().take(64).any(|p| (p.start - c.start).abs() < 0.0005 && (p.end - c.end).abs() < 0.0005 && p.text == c.text) {
                continue;
            }
            all.push(c);
            if all.len() > MAX_CUES {
                return Err(VttError::TooLarge);
            }
        }
    }
    all.sort_by(|a, b| a.start.partial_cmp(&b.start).unwrap_or(std::cmp::Ordering::Equal));
    let mut out = String::from("WEBVTT\n\n");
    for s in styles {
        out.push_str(&s);
        out.push_str("\n\n");
    }
    for c in &all {
        if let Some(id) = &c.id {
            out.push_str(id);
            out.push('\n');
        }
        let _ = write!(out, "{} --> {}", format_time(c.start), format_time(c.end));
        if !c.settings.is_empty() {
            out.push(' ');
            out.push_str(&c.settings);
        }
        out.push('\n');
        out.push_str(&c.text);
        out.push_str("\n\n");
    }
    Ok((out, all.len()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SEC-14: a cue of many `<` is shifted in linear time, and real tags
    /// are still shifted.
    #[test]
    fn many_angle_brackets_are_read_once() {
        let hostile = "<".repeat(2_000_000);
        let started = std::time::Instant::now();
        assert_eq!(shift_inline(&hostile, 1.0), hostile);
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "took {:?}", started.elapsed());
        assert_eq!(shift_inline("a <00:00:01.000>b", 1.5), "a <00:00:02.500>b");
    }

    #[test]
    fn times_parse_and_print() {
        assert_eq!(parse_time("00:01.500"), Some(1.5));
        assert_eq!(parse_time("01:02:03.004"), Some(3723.004));
        assert_eq!(parse_time("1:2.3"), None);
        assert_eq!(parse_time("00:61.000"), None);
        assert_eq!(format_time(3723.004), "01:02:03.004");
    }

    #[test]
    fn segments_join_on_the_video_timeline_once_each() {
        // FFmpeg-style HLS WebVTT: the video starts at MPEGTS 900000 (10 s);
        // each segment maps LOCAL 00:00 to that, cue times are absolute.
        let a = "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000\n\n00:00:01.000 --> 00:00:02.500 line:90%\nHello <00:00:01.500>world\n\n00:00:05.000 --> 00:00:06.500\nAcross the boundary\n";
        let b = "WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:900000,LOCAL:00:00:00.000\n\n00:00:05.000 --> 00:00:06.500\nAcross the boundary\n\nNOTE skip me\n\ncue-7\n00:00:07.000 --> 00:00:08.000\nمرحبا\n";
        let (joined, n) = join(&[a.into(), b.into()], 10.0).unwrap();
        assert_eq!(n, 3, "{joined}");
        assert!(joined.starts_with("WEBVTT\n\n"));
        assert!(joined.contains("00:00:01.000 --> 00:00:02.500 line:90%\nHello <00:00:01.500>world"));
        assert!(joined.contains("cue-7\n00:00:07.000 --> 00:00:08.000\nمرحبا"), "ids and Arabic text kept");
        assert!(!joined.contains("NOTE"));

        // A video whose first timestamp is 1.4 s: cues move back to the map.
        let (joined, _) = join(&[a.into()], 1.4).unwrap();
        assert!(joined.contains("00:00:09.600 --> 00:00:11.100"), "{joined}");
        assert!(joined.contains("<00:00:10.100>"), "inline timestamps shift too: {joined}");
    }

    #[test]
    fn without_a_map_times_are_kept_and_non_webvtt_is_refused() {
        let plain = "\u{feff}WEBVTT\r\n\r\n00:00.500 --> 00:01.000\r\nHi\r\n";
        let (j, n) = join(&[plain.into()], 3.0).unwrap();
        assert_eq!(n, 1);
        assert!(j.contains("00:00:00.500 --> 00:00:01.000\nHi"));
        assert_eq!(join(&["1\n00:00:01,000 --> 00:00:02,000\nSRT".into()], 0.0), Err(VttError::NotWebVtt));
        assert!(is_webvtt("WEBVTT - title\n"));
        assert!(!is_webvtt("WEBVTTX"));
        assert!(!is_webvtt("<html>"));
    }

    #[test]
    fn hostile_input_is_bounded() {
        let big = "x".repeat(MAX_BYTES + 1);
        assert_eq!(join(&[big], 0.0), Err(VttError::TooLarge));
        // Broken timing lines are skipped, not trusted.
        let (j, n) = join(&["WEBVTT\n\nnonsense --> also\nx\n\n00:00:03.000 --> 00:00:01.000\nbackwards\n".into()], 0.0).unwrap();
        assert_eq!(n, 0, "{j}");
    }
}
