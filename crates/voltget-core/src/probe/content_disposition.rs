// SPDX-License-Identifier: AGPL-3.0-only
//! `Content-Disposition` filename extraction (RFC 6266 / RFC 5987).
//!
//! This parser answers one question: what name, if any, did the origin suggest
//! for this body? It deliberately does not answer "what should we call the
//! file" — that decision belongs to the caller, which knows about the user's
//! chosen filename, the destination directory and the platform's rules.
//!
//! # Trust
//!
//! Everything here is attacker-controlled input. The origin picks the header,
//! and a download manager that joins it straight onto a path is a directory
//! traversal waiting to happen. Two rules keep that contained:
//!
//! 1. The value is **never** treated as a path. Whatever comes out is reduced
//!    to a final path segment, splitting on `/` and `\` regardless of host
//!    platform, so `../../etc/passwd` and `C:\Windows\evil.exe` both collapse
//!    to a bare name before anyone sees them.
//! 2. This is the *decoding* stage only. The caller still passes the result
//!    through its own filesystem sanitiser before joining it to a directory —
//!    percent-decoding can produce separators, control characters and reserved
//!    device names that were invisible in the encoded form, so sanitisation
//!    after decoding is the only ordering that is safe.
//!
//! Anything malformed returns `None` rather than a partial guess. A caller that
//! gets `None` falls back to the URL-derived name, which is always safe; a
//! caller that gets a half-decoded value would not know it had been given one.

use http::HeaderValue;

/// The filename the origin suggested, decoded but **not** sanitised.
///
/// Precedence follows RFC 6266: `filename*` wins over `filename`, because it is
/// the form that can carry a charset. If `filename*` is present but unusable
/// (unknown charset, bad percent-encoding) we fall back to plain `filename`
/// rather than failing outright — that is what browsers do, and the plain form
/// is no less trustworthy than the encoded one.
pub fn suggested_file_name(value: Option<&HeaderValue>) -> Option<String> {
    // Not `to_str`: the header is bytes, and a `filename*` value is ASCII by
    // construction while a legacy `filename` may hold raw UTF-8 (what most
    // servers send for Arabic or CJK names today) or raw latin-1. `to_str`
    // refuses any byte above 0x7F, and refusing the whole header lost both
    // the raw name and the `filename*` that sits beside it (ENG-038).
    let raw = header_text(value?.as_bytes());

    let params = params(&raw);

    let extended = params
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("filename*"))
        .and_then(|(_, v)| decode_ext_value(v));

    let plain = params
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("filename"))
        .map(|(_, v)| v.clone());

    let candidate = extended.or(plain)?;
    final_segment(&candidate)
}

/// The header's bytes as text: UTF-8 when they are valid UTF-8, latin-1
/// otherwise (RFC 9110 §5.5: `obs-text` is historically ISO-8859-1).
///
/// Decided over the whole value, not per parameter: a header that is valid
/// UTF-8 is overwhelmingly UTF-8, and one that is not cannot be, so mixing
/// the two inside one header would only produce mojibake. ASCII is the same
/// in both, so `filename*` and the quoting are untouched either way.
fn header_text(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        // Every byte is a code point in latin-1, so this cannot fail.
        Err(_) => bytes.iter().map(|&b| b as char).collect(),
    }
}

/// Reduce a suggested value to a single path segment.
///
/// Splits on both separators on every platform: a Windows build must not accept
/// `a/b`, and a future non-Windows build must not accept `a\b`. An empty result,
/// `.` or `..` means the origin suggested no usable name at all.
fn final_segment(s: &str) -> Option<String> {
    let last = s.rsplit(['/', '\\']).next().unwrap_or(s).trim();
    if last.is_empty() || last == "." || last == ".." {
        return None;
    }
    Some(last.to_string())
}

/// Split the header into `(name, value)` parameters.
///
/// Hand-rolled rather than split on `;` because a quoted value may contain a
/// semicolon: `filename="a;b.txt"` is one parameter, not two. The disposition
/// type itself (`attachment`) has no `=` and is skipped.
fn params(raw: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let bytes: Vec<char> = raw.chars().collect();
    let mut i = 0;

    while i < bytes.len() {
        // Skip separators and whitespace before a parameter.
        while i < bytes.len() && (bytes[i] == ';' || bytes[i].is_whitespace()) {
            i += 1;
        }
        let name_start = i;
        while i < bytes.len() && bytes[i] != '=' && bytes[i] != ';' {
            i += 1;
        }
        let name: String = bytes[name_start..i].iter().collect();
        let name = name.trim().to_string();

        if i >= bytes.len() || bytes[i] == ';' {
            // No value: the disposition type, or a flag parameter. Nothing to do.
            continue;
        }
        i += 1; // consume '='
        while i < bytes.len() && bytes[i] == ' ' {
            i += 1;
        }

        let value = if i < bytes.len() && bytes[i] == '"' {
            i += 1;
            let mut v = String::new();
            while i < bytes.len() {
                match bytes[i] {
                    // quoted-pair: the next character is literal, including `"`.
                    '\\' if i + 1 < bytes.len() => {
                        v.push(bytes[i + 1]);
                        i += 2;
                    }
                    '"' => {
                        i += 1;
                        break;
                    }
                    c => {
                        v.push(c);
                        i += 1;
                    }
                }
            }
            v
        } else {
            let start = i;
            while i < bytes.len() && bytes[i] != ';' {
                i += 1;
            }
            let v: String = bytes[start..i].iter().collect();
            v.trim().to_string()
        };

        if !name.is_empty() {
            out.push((name, value));
        }
    }
    out
}

/// Decode an RFC 5987 `ext-value`: `charset'language'percent-encoded`.
///
/// Returns `None` for an unknown charset or invalid encoding. Callers treat
/// that as "no suggestion" and fall back, which is strictly safer than
/// salvaging the bytes we happened to understand.
fn decode_ext_value(v: &str) -> Option<String> {
    let mut parts = v.splitn(3, '\'');
    let charset = parts.next()?;
    let _language = parts.next()?;
    let encoded = parts.next()?;

    let bytes = percent_decode(encoded)?;

    if charset.eq_ignore_ascii_case("utf-8") {
        String::from_utf8(bytes).ok()
    } else if charset.eq_ignore_ascii_case("iso-8859-1") {
        // Every byte is a code point in latin-1, so this cannot fail.
        Some(bytes.into_iter().map(|b| b as char).collect())
    } else {
        None
    }
}

/// Percent-decode to bytes, rejecting malformed escapes.
///
/// Decoding to bytes rather than to a `String` matters: a multi-byte UTF-8
/// character arrives as several separate `%XX` escapes, and decoding each one
/// to a `char` would produce mojibake instead of the intended character.
fn percent_decode(s: &str) -> Option<Vec<u8>> {
    let src = s.as_bytes();
    let mut out = Vec::with_capacity(src.len());
    let mut i = 0;
    while i < src.len() {
        if src[i] == b'%' {
            // A truncated or non-hex escape means the sender and we disagree
            // about the value; there is no safe way to guess which.
            let hi = *src.get(i + 1)?;
            let lo = *src.get(i + 2)?;
            let hi = (hi as char).to_digit(16)?;
            let lo = (lo as char).to_digit(16)?;
            out.push((hi * 16 + lo) as u8);
            i += 3;
        } else {
            out.push(src[i]);
            i += 1;
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(h: &str) -> Option<String> {
        suggested_file_name(Some(&HeaderValue::from_str(h).unwrap()))
    }

    #[test]
    fn reads_a_quoted_plain_filename() {
        assert_eq!(name("attachment; filename=\"report.pdf\""), Some("report.pdf".into()));
        assert_eq!(name("attachment; filename=report.pdf"), Some("report.pdf".into()));
        assert_eq!(name("inline; filename=\"a b.txt\""), Some("a b.txt".into()));
    }

    #[test]
    fn reads_an_rfc_5987_extended_filename() {
        assert_eq!(
            name("attachment; filename*=UTF-8''caf%C3%A9.pdf"),
            Some("café.pdf".into())
        );
        // Language tag present, as the grammar allows.
        assert_eq!(
            name("attachment; filename*=UTF-8'en'caf%C3%A9.pdf"),
            Some("café.pdf".into())
        );
        assert_eq!(
            name("attachment; filename*=ISO-8859-1''na%EFve.txt"),
            Some("naïve.txt".into())
        );
    }

    #[test]
    fn the_extended_form_wins_when_both_are_present() {
        // RFC 6266: `filename*` is the one that can express non-ASCII, so a
        // server sending both means the plain one to be the degraded fallback.
        assert_eq!(
            name("attachment; filename=\"cafe.pdf\"; filename*=UTF-8''caf%C3%A9.pdf"),
            Some("café.pdf".into())
        );
        // Order in the header must not change the outcome.
        assert_eq!(
            name("attachment; filename*=UTF-8''caf%C3%A9.pdf; filename=\"cafe.pdf\""),
            Some("café.pdf".into())
        );
    }

    #[test]
    fn a_broken_extended_form_falls_back_to_the_plain_one() {
        assert_eq!(
            name("attachment; filename=\"ok.pdf\"; filename*=UTF-8''bad%ZZ.pdf"),
            Some("ok.pdf".into())
        );
        assert_eq!(
            name("attachment; filename=\"ok.pdf\"; filename*=SHIFT_JIS''x.pdf"),
            Some("ok.pdf".into())
        );
    }

    #[test]
    fn traversal_cannot_survive_the_parser() {
        // Even before the filesystem sanitiser sees it, nothing that looks like
        // a path gets through with its directory component intact.
        assert_eq!(name("attachment; filename=\"../../evil.exe\""), Some("evil.exe".into()));
        assert_eq!(name("attachment; filename=\"..\\\\..\\\\file.txt\""), Some("file.txt".into()));
        assert_eq!(name("attachment; filename=\"C:\\\\Windows\\\\evil.exe\""), Some("evil.exe".into()));
        assert_eq!(name("attachment; filename=\"/etc/passwd\""), Some("passwd".into()));
        // Percent-encoded separators are decoded *before* the segment split, so
        // hiding them in the extended form does not help either.
        assert_eq!(
            name("attachment; filename*=UTF-8''..%2F..%2Fevil.exe"),
            Some("evil.exe".into())
        );
        assert_eq!(
            name("attachment; filename*=UTF-8''..%5C..%5Cevil.exe"),
            Some("evil.exe".into())
        );
    }

    #[test]
    fn a_value_that_is_only_a_path_yields_no_suggestion() {
        // "no usable name" rather than "" — the caller must fall back, not
        // create a file with an empty or relative name.
        assert_eq!(name("attachment; filename=\"..\""), None);
        assert_eq!(name("attachment; filename=\".\""), None);
        assert_eq!(name("attachment; filename=\"\""), None);
        assert_eq!(name("attachment; filename=\"/\""), None);
        assert_eq!(name("attachment; filename=\"dir/\""), None);
    }

    #[test]
    fn a_missing_or_malformed_header_yields_no_suggestion() {
        assert_eq!(suggested_file_name(None), None);
        assert_eq!(name("attachment"), None);
        assert_eq!(name(""), None);
        assert_eq!(name(";;;"), None);
        assert_eq!(name("attachment; size=1234"), None);
        assert_eq!(name("attachment; filename"), None);
        // Unterminated quote: take what is there rather than discard the header.
        assert_eq!(name("attachment; filename=\"abc.txt"), Some("abc.txt".into()));
    }

    #[test]
    fn carries_unicode_and_emoji_through_unharmed() {
        assert_eq!(
            name("attachment; filename*=UTF-8''%D8%B1%D8%B3%D8%A7%D9%84%D8%A9.pdf"),
            Some("رسالة.pdf".into())
        );
        assert_eq!(
            name("attachment; filename*=UTF-8''%F0%9F%93%81%20notes.txt"),
            Some("📁 notes.txt".into())
        );
    }

    fn raw(h: &[u8]) -> Option<String> {
        suggested_file_name(Some(&HeaderValue::from_bytes(h).unwrap()))
    }

    #[test]
    fn a_raw_utf8_filename_is_read_not_discarded() {
        // ENG-038: what many servers send for a non-ASCII name — the UTF-8
        // bytes straight in `filename=`, no `filename*`. `to_str` refused
        // the whole header, so the download fell back to the URL's name.
        assert_eq!(
            raw("attachment; filename=\"رسالة.pdf\"".as_bytes()),
            Some("رسالة.pdf".into())
        );
        assert_eq!(raw("attachment; filename=報告書.zip".as_bytes()), Some("報告書.zip".into()));
        assert_eq!(raw("inline; filename=\"📁 notes.txt\"".as_bytes()), Some("📁 notes.txt".into()));
    }

    #[test]
    fn a_raw_latin1_filename_is_read_as_latin1() {
        // `na\xEFve.txt` is not UTF-8: read as ISO-8859-1, as browsers do.
        assert_eq!(raw(b"attachment; filename=\"na\xEFve.txt\""), Some("naïve.txt".into()));
    }

    #[test]
    fn a_raw_byte_beside_a_valid_extended_name_does_not_lose_it() {
        // The extended form still wins, whichever encoding the plain one was in.
        assert_eq!(
            raw(b"attachment; filename=\"caf\xE9.pdf\"; filename*=UTF-8''caf%C3%A9.pdf"),
            Some("café.pdf".into())
        );
        assert_eq!(
            raw("attachment; filename=\"ملف.pdf\"; filename*=UTF-8''%D8%B1%D8%B3%D8%A7%D9%84%D8%A9.pdf".as_bytes()),
            Some("رسالة.pdf".into())
        );
        // A broken extended form falls back to the raw plain name.
        assert_eq!(
            raw("attachment; filename=\"ملف.pdf\"; filename*=UTF-8''bad%ZZ.pdf".as_bytes()),
            Some("ملف.pdf".into())
        );
    }

    #[test]
    fn raw_bytes_do_not_open_a_path_through_the_parser() {
        assert_eq!(raw("attachment; filename=\"../../ملف.exe\"".as_bytes()), Some("ملف.exe".into()));
        assert_eq!(raw(b"attachment; filename=\"..\\\\\xE9vil.exe\""), Some("évil.exe".into()));
    }

    #[test]
    fn a_semicolon_inside_quotes_does_not_split_the_parameter() {
        assert_eq!(name("attachment; filename=\"a;b.txt\""), Some("a;b.txt".into()));
        assert_eq!(name("attachment; filename=\"say \\\"hi\\\".txt\""), Some("say \"hi\".txt".into()));
    }

    #[test]
    fn hostile_names_are_passed_on_intact_for_the_sanitiser_to_handle() {
        // This layer decodes; it does not judge. Windows reserved names and
        // trailing dots must arrive at the caller *recognisable*, because a
        // parser that quietly rewrote them would mean the sanitiser's own tests
        // no longer covered the real input.
        assert_eq!(name("attachment; filename=\"CON\""), Some("CON".into()));
        assert_eq!(name("attachment; filename=\"NUL.txt\""), Some("NUL.txt".into()));
        assert_eq!(name("attachment; filename=\"file<bad>.zip\""), Some("file<bad>.zip".into()));
    }
}
