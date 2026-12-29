// SPDX-License-Identifier: AGPL-3.0-only
//! MediaFire: a specialised fallback, for the one thing the universal
//! resolver cannot know by itself.
//!
//! What MediaFire does is generic, and handled generically: its direct link
//! (`https://downloadNNNN.mediafire.com/<token>/<key>/<name>`) is issued for
//! the address that opened the file's page, any other address is redirected
//! to a repair page, and the file's page hands whoever fetches it a link of
//! their own behind its download button. When the browser came from that
//! page (the download's `Referer`), or the download *is* that page, the
//! engine's universal resolver reads it like any other page
//! (`voltget_core::source::universal`) and nothing here runs.
//!
//! What it cannot know is where the page is when nobody said: a direct link
//! pasted on its own, with no `Referer`, names the file's key, and MediaFire
//! keeps that file's page at `https://www.mediafire.com/file/<key>`. That
//! address, and which links on the page are MediaFire's download servers, is
//! all this resolver adds; the page is read by the engine's own scanner.

use http::Uri;
use voltget_core::net::context::RequestContext;
use voltget_core::net::InterfaceClient;
use voltget_core::source::page::{scan, MAX_PAGE};
use voltget_core::source::{fetch_page, BoxFuture, ResolveError, SourceResolver};

#[derive(Debug, Clone)]
pub struct MediaFireResolver {
    /// The file's page.
    page: String,
    /// The file's key: the one thing a link for it must carry.
    key: String,
    /// Production: HTTPS, MediaFire's hosts, its download servers. Tests
    /// serve the same shapes from a local origin over plain HTTP.
    strict: bool,
}

impl MediaFireResolver {
    /// A resolver for the file a MediaFire direct link names, or `None` for
    /// any other address. (A file's page needs none: the engine reads it.)
    pub fn for_url(url: &str) -> Option<Self> {
        let key = key_of(url)?;
        Some(Self { page: format!("https://www.mediafire.com/file/{key}"), key, strict: true })
    }

    /// The same resolver over a local test origin: `page` is the file's page
    /// there, and links on it may be plain HTTP on any host.
    #[doc(hidden)]
    pub fn for_test(page: &str, key: &str) -> Self {
        Self { page: page.to_string(), key: key.to_string(), strict: false }
    }

    fn link_ok(&self, link: &str) -> bool {
        let Ok(u) = link.parse::<Uri>() else { return false };
        let names_the_file = u.path().split('/').any(|s| s == self.key);
        if !self.strict {
            return names_the_file && matches!(u.scheme_str(), Some("http" | "https"));
        }
        names_the_file && u.scheme_str() == Some("https") && u.host().is_some_and(is_download_host)
    }

    fn hop_ok(&self, u: &Uri) -> bool {
        !self.strict || (u.scheme_str() == Some("https") && u.host().is_some_and(|h| h.eq_ignore_ascii_case("mediafire.com") || h.to_ascii_lowercase().ends_with(".mediafire.com")))
    }
}

impl SourceResolver for MediaFireResolver {
    fn provider(&self) -> &'static str {
        "mediafire"
    }

    fn resolve<'a>(&'a self, client: &'a InterfaceClient, ctx: &'a RequestContext) -> BoxFuture<'a, Result<String, ResolveError>> {
        Box::pin(async move {
            let body = fetch_page(client, ctx, &self.page, &|u| self.hop_ok(u), MAX_PAGE).await?;
            let base: Uri = self.page.parse().map_err(|_| ResolveError::PageUnavailable(None))?;
            // The engine's scanner reads the page (anchors, entities, a link
            // written in base64); only a link on a download server that names
            // this file is taken.
            scan(&body, &base).candidates.into_iter().map(|c| c.url).find(|l| self.link_ok(l)).ok_or(ResolveError::NoLink)
        })
    }
}

/// The file key in a MediaFire direct link, if `url` is one.
fn key_of(url: &str) -> Option<String> {
    let u: Uri = url.parse().ok()?;
    if u.scheme_str() != Some("https") || !u.host().is_some_and(is_download_host) {
        return None;
    }
    // `/<token>/<key>/<name>`: the key is the second segment.
    let segs: Vec<&str> = u.path().split('/').filter(|s| !s.is_empty()).collect();
    let key = *segs.get(1).filter(|_| segs.len() >= 3)?;
    ((1..=64).contains(&key.len()) && key.chars().all(|c| c.is_ascii_alphanumeric())).then(|| key.to_string())
}

/// `downloadNNNN.mediafire.com`: MediaFire's download servers.
fn is_download_host(host: &str) -> bool {
    let host = host.to_ascii_lowercase();
    host.strip_suffix(".mediafire.com")
        .and_then(|h| h.strip_prefix("download"))
        .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_direct_link_needs_this_resolver() {
        let r = MediaFireResolver::for_url("https://download2294.mediafire.com/tok3n/abc123key/Topaz.zip").unwrap();
        assert_eq!(r.key, "abc123key");
        assert_eq!(r.page, "https://www.mediafire.com/file/abc123key");
        for not in [
            // A file's page is read by the engine itself.
            "https://www.mediafire.com/file/abc123key/Topaz.zip/file",
            "https://example.com/tok3n/abc123key/Topaz.zip",
            "http://download2294.mediafire.com/tok3n/abc123key/Topaz.zip",
            "https://download2294.mediafire.com.evil.example/tok3n/abc123key/x",
            "https://downloadx.mediafire.com/tok3n/abc123key/x",
            "https://download.mediafire.com/tok3n/abc123key/x",
            "https://download1.mediafire.com/tok3n/ab%2Fc/x",
            "https://download1.mediafire.com/abc123key",
        ] {
            assert!(MediaFireResolver::for_url(not).is_none(), "{not}");
        }
    }

    #[test]
    fn only_a_link_on_a_download_server_that_names_this_file_is_taken() {
        let r = MediaFireResolver::for_url("https://download1.mediafire.com/t/abc123key/f.zip").unwrap();
        let base: Uri = r.page.parse().unwrap();
        let pick = |page: &str| scan(page, &base).candidates.into_iter().map(|c| c.url).find(|l| r.link_ok(l));
        let page = r#"<a href="https://www.mediafire.com/help">Help</a>
            <a href="https://download9.mediafire.com/zz/otherkey/f.zip">Other</a>
            <a href="https://download5.mediafire.com.evil.example/zz/abc123key/f.zip">Evil</a>
            <a class="input popsok" aria-label="Download file" href="https://download1234.mediafire.com/n3w&amp;x/abc123key/f.zip" id="downloadButton">"#;
        assert_eq!(pick(page).as_deref(), Some("https://download1234.mediafire.com/n3w&x/abc123key/f.zip"));
        // Written in base64, as the page has also done: the engine's scanner
        // decodes it.
        let enc = "aHR0cHM6Ly9kb3dubG9hZDc3Lm1lZGlhZmlyZS5jb20vcy9hYmMxMjNrZXkvZi56aXA=";
        let page = format!(r#"<a href="javascript:void(0)" data-scrambled-url="{enc}" id="downloadButton">"#);
        assert_eq!(pick(&page).as_deref(), Some("https://download77.mediafire.com/s/abc123key/f.zip"));
        // Plain HTTP is not taken, and a page with no link gives none.
        assert!(pick(r#"<a href="http://download1.mediafire.com/t/abc123key/f.zip">"#).is_none());
        assert!(pick("<html>repair this link</html>").is_none());
    }
}
