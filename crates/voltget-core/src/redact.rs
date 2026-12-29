// SPDX-License-Identifier: AGPL-3.0-only
//! What an error may say about a URL.
//!
//! Error text is stored in the job record, sent to the UI, and logged. A URL
//! in it can carry a signed query string, a token in its path, or a user
//! name and password in its authority, none of which may end up in any of
//! those places. So every URL in error text is cut down to where it pointed:
//! its scheme and host (and port), with `/…` standing for whatever followed.
//! That is enough to tell which server said no, and never enough to use.
//!
//! Deliberately blunt: a path or query that is harmless is cut too. Nothing
//! that reads an error needs the full URL; the download's own record keeps
//! the link the user gave.

/// `text` with every `scheme://…` in it reduced to `scheme://host/…`, and
/// any user name and password dropped.
pub fn urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let scheme_start = rest[..at]
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
            .map(|i| i + c_len(rest, i))
            .unwrap_or(0);
        out.push_str(&rest[..scheme_start]);
        let after = &rest[at + 3..];
        // A URL ends at whitespace or a quote or an angle bracket. Anything
        // else may be part of it, a comma or a bracket in a query included,
        // so it is cut rather than left to show.
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>'))
            .unwrap_or(after.len());
        let (url, tail) = after.split_at(end);
        let authority = url.split(['/', '?', '#']).next().unwrap_or("");
        let host = authority.rsplit('@').next().unwrap_or(authority);
        out.push_str(&rest[scheme_start..at + 3]);
        out.push_str(host);
        if url.len() > authority.len() {
            out.push_str("/…");
        }
        rest = tail;
    }
    out.push_str(rest);
    out
}

/// The byte length of the character at `i`, so a scheme is sliced on a
/// character boundary.
fn c_len(text: &str, i: usize) -> usize {
    text[i..].chars().next().map_or(1, char::len_utf8)
}

/// `url` with the value of every query parameter that signs or expires a
/// link (`classify::is_signature_key`: `signature`, `token`, `X-Amz-*`,
/// `Expires`, ...) replaced by `REDACTED`. The rest of the address stays as
/// written, so it still says which file it is; what made it usable by
/// anyone who reads it does not. For an address a user gave that is itself
/// a signed link, wherever it is shown outside the app's own record.
pub fn signed_query(url: &str) -> String {
    let Some((head, rest)) = url.split_once('?') else { return url.to_string() };
    let (query, fragment) = match rest.split_once('#') {
        Some((q, f)) => (q, Some(f)),
        None => (rest, None),
    };
    let masked: Vec<String> = query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((k, _)) if crate::source::classify::is_signature_key(k) || is_credential_key(k) => format!("{k}=REDACTED"),
            _ => pair.to_string(),
        })
        .collect();
    let mut out = format!("{head}?{}", masked.join("&"));
    if let Some(f) = fragment {
        out.push('#');
        out.push_str(f);
    }
    out
}

/// Query parameters that carry a credential rather than sign a link: a
/// private tracker's passkey, an API key, a password or a session (O-LEAK-D3).
/// Masked wherever an address is shown; they do not make a link temporary.
fn is_credential_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "passkey" | "pass_key" | "torrent_pass" | "authkey" | "auth_key" | "apikey" | "api_key" | "key" | "password" | "passwd" | "pass" | "pwd" | "secret"
            | "client_secret" | "session" | "sessionid" | "session_id" | "sid"
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_signed_query_keeps_its_names_and_loses_its_values() {
        assert_eq!(
            super::signed_query("https://cdn.example/f.iso?X-Amz-Signature=abc&X-Amz-Expires=60&name=f.iso#t"),
            "https://cdn.example/f.iso?X-Amz-Signature=REDACTED&X-Amz-Expires=REDACTED&name=f.iso#t"
        );
        assert_eq!(super::signed_query("https://h.example/a?token=s3cr3t"), "https://h.example/a?token=REDACTED");
        assert_eq!(super::signed_query("https://h.example/a?page=2"), "https://h.example/a?page=2");
        assert_eq!(super::signed_query("https://h.example/a"), "https://h.example/a");
    }

    #[test]
    fn a_credential_in_a_query_is_masked_too() {
        assert_eq!(
            super::signed_query("https://tracker.example/announce?passkey=0123abcd&info_hash=x"),
            "https://tracker.example/announce?passkey=REDACTED&info_hash=x"
        );
        assert_eq!(super::signed_query("https://api.example/f?apikey=K&id=7&Key=K2"), "https://api.example/f?apikey=REDACTED&id=7&Key=REDACTED");
        assert_eq!(super::signed_query("https://h.example/dl?sid=S&file=a.iso"), "https://h.example/dl?sid=REDACTED&file=a.iso");
    }

    use super::*;

    #[test]
    fn a_url_keeps_where_it_pointed_and_nothing_else() {
        assert_eq!(
            urls("HTTP 403 — probing https://b.s3.amazonaws.com/x/y.bin?X-Amz-Signature=SECRET&e=1"),
            "HTTP 403 — probing https://b.s3.amazonaws.com/…"
        );
        assert_eq!(urls("ftp://alice:pa55@files.example:2121/pub/a.iso"), "ftp://files.example:2121/…");
        assert_eq!(urls("see https://example.com"), "see https://example.com");
        assert_eq!(
            urls("from http://a.example/1?t=X and «https://b.example/2?t=Y»"),
            "from http://a.example/… and «https://b.example/…"
        );
        // A comma or bracket inside a query is still the query.
        assert!(!urls("x https://h.example/p?a=1,2)&sig=SECRET y").contains("SECRET"));
        assert_eq!(urls("no url here"), "no url here");
        assert_eq!(urls(""), "");
        assert!(!urls("mmsh://user:pw@media.example/live?auth=TOKEN: Connection refused").contains("pw"));
    }
}
