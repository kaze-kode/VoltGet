// SPDX-License-Identifier: AGPL-3.0-only
//! A Metalink address added as a download: the document is fetched, and each
//! file it describes becomes a download of its own, with the document's best
//! address as its source, the others as mirrors, and its strongest digest as
//! the checksum the finished file is held to (`docs/SOURCES.md`).
//!
//! Nothing in the document is trusted further than that: every mirror is
//! still probed and judged before it may serve a byte, and the digest is
//! what proves the result. The document is fetched like any address the
//! user typed (the proxy, the adapters, the local-address and downgrade
//! rules) and read within `voltget_media::metalink`'s bounds.

use std::sync::Arc;
use std::time::Duration;

use voltget_media::metalink::{self, Digest, MetalinkFile};

use crate::dto::{ChecksumAlgorithm, ChecksumSpec, ChecksumTrust, CreateDownloadRequest, DownloadPolicy};
use crate::{ApiResult, CoreApiError, CoreState, DownloadId};

/// The most files a Metalink document the browser handed over (or the
/// extension added) may name. One browser download becomes at most this
/// many downloads; a document naming more is refused whole, and the browser
/// keeps its download (audit run 3). The user can still open the saved
/// document here, where the format's own bound applies.
pub const BROWSER_MAX_FILES: usize = 64;

/// Whether a request came from the browser: a handoff or an extension add.
fn from_browser(req: &CreateDownloadRequest) -> bool {
    req.source.as_ref().is_some_and(|s| matches!(s.kind, crate::dto::DownloadSourceKind::BrowserHandoff | crate::dto::DownloadSourceKind::BrowserAdd))
}

/// Whether `url` names a Metalink document (`.meta4`, `.metalink`).
pub fn is_metalink_url(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else { return false };
    if !matches!(u.scheme(), "http" | "https") {
        return false;
    }
    let last = u.path_segments().and_then(|mut s| s.next_back()).unwrap_or("").to_ascii_lowercase();
    last.ends_with(".meta4") || last.ends_with(".metalink")
}

/// The download a Metalink file becomes, from the request that named the
/// document: its folder, queue, tags and policies, with the file's own
/// address, mirrors, name and checksum.
///
/// The document chose those addresses, not the user, so they are trusted
/// as an address on a web page is: never this computer (loopback,
/// link-local, the cloud metadata address), whatever they say. Only a
/// document that is itself on this computer (`document_here`, a local
/// development server the user typed) may name addresses here, as the
/// user could have typed them. Found by the MP3 Phase O preparation
/// (O3-1): a remote document's file at 169.254.169.254 was fetched as if
/// the user had typed it.
pub(crate) fn request_for(base: &CreateDownloadRequest, file: &MetalinkFile, index: usize, document_here: bool) -> CreateDownloadRequest {
    let mut req = base.clone();
    if req.source.is_none() && !document_here {
        req.source = Some(crate::dto::DownloadSource { kind: crate::dto::DownloadSourceKind::Document, browser: None, private: false });
    }
    let mut addresses = file.addresses.iter().map(|a| a.url.to_string());
    req.url = addresses.next().expect("a parsed file has at least one address");
    req.mirrors = addresses.collect();
    req.file_name = Some(file.name.clone());
    req.size_hint = file.size;
    req.checksum = file.best_digest().map(|(kind, value)| ChecksumSpec {
        algorithm: match kind {
            Digest::Sha512 => ChecksumAlgorithm::Sha512,
            Digest::Sha256 => ChecksumAlgorithm::Sha256,
            Digest::Md5 => ChecksumAlgorithm::Md5,
        },
        value: value.clone(),
        // The document the user chose to download names the file's digest
        // and its mirrors together: a SHA-2 digest may vouch for the mirrors
        // it lists, when the document came over HTTPS, from an address here
        // the user typed, or from this computer (no address). Over plain
        // HTTP the digest and the mirrors may have been rewritten together:
        // it still checks the finished file, but vouches for no mirror
        // (O3-10). MD5 only catches a damaged transfer.
        trust: if *kind != Digest::Md5 && document_vouches(&base.url, document_here) { ChecksumTrust::User } else { ChecksumTrust::SameSource },
    });
    req.expected_sha256 = None;
    // A document the browser handed over (or the extension added) names its
    // files as a web page does, but the bridge checked only the document's
    // own address. A file it names that is not HTTPS (plain HTTP, FTP, FTPS)
    // waits for the user, as the bridge holds a plain-HTTP handoff; that
    // list of trusted sites is the bridge's, so none is assumed here
    // (audit run 3).
    let from_browser = from_browser(base);
    if from_browser && !req.url.starts_with("https://") {
        req.hold = Some(crate::dto::DownloadHold::InsecureConnection);
        req.start_immediately = false;
    }
    // One browser download stands for one file: the document's first. The
    // others wait in the list, unstarted, for the user to start them, so a
    // page cannot turn one download into many that start by themselves
    // (the browser would have asked before a page started several).
    if from_browser && index > 0 {
        req.start_immediately = false;
    }
    // A retried handoff of the same document finds the same downloads.
    req.idempotency_key = base.idempotency_key.as_ref().map(|k| format!("{k}#metalink-{index}"));
    // The document's own cookie and login were for the document's site; a
    // file on another site gets none of them (each mirror is its own site).
    let same_site = crate::credentials::origin_of(&req.url).ok() == crate::credentials::origin_of(&base.url).ok();
    if !same_site {
        req.cookie = None;
        req.authorization = None;
        req.login = None;
        req.headers = Vec::new();
    }
    req
}

/// Whether a document's SHA-2 digest may vouch for its mirrors: fetched over
/// HTTPS, from an address on this computer the user typed (`here`), or
/// opened from this computer (`url` empty). Not over plain HTTP (O3-10).
fn document_vouches(url: &str, here: bool) -> bool {
    here || url.is_empty() || url::Url::parse(url).is_ok_and(|u| u.scheme() == "https")
}

impl CoreState {
    /// Fetch the Metalink document `req` names and create a download for
    /// each file in it. Returns their ids in the document's order.
    pub(crate) async fn create_from_metalink(&self, req: CreateDownloadRequest) -> ApiResult<Vec<DownloadId>> {
        let sign_in = self.inner.lock().await.settings.windows_sign_in.clone();
        let mut ctx = crate::request_context(&req, self.site_login_for(&req.url).await, &sign_in)?;
        self.confine_to_typed_host(&mut ctx, &req).await;
        let body = self.fetch_document(&req.url, ctx, metalink::MAX_DOCUMENT as u64).await?;
        let text = String::from_utf8(body.to_vec()).map_err(|_| CoreApiError::InvalidRequest("the Metalink document is not UTF-8 text".into()))?;
        let proxied = self.inner.lock().await.settings.proxy.is_some();
        let here = crate::aims_at_this_computer(&req.url, proxied).await;
        self.create_from_metalink_text(&text, &req, here).await
    }

    /// Create a download for each file a Metalink document already in hand
    /// names: a `.meta4` opened from this computer, dropped on the window or
    /// given on the command line. Returns their ids in the document's order.
    ///
    /// Its contents are trusted no further than a document fetched from
    /// elsewhere: being on this computer says nothing about where it came
    /// from, so every address in it is a document's and may never reach
    /// this computer (O3-1). Its SHA-2 digest, in a document the user chose
    /// to open, vouches for its mirrors as a fetched one's does. `base`
    /// carries the folder, queue, category and policies; its address is not
    /// used.
    pub async fn create_from_metalink_document(&self, text: &str, base: CreateDownloadRequest) -> ApiResult<Vec<DownloadId>> {
        if text.len() > metalink::MAX_DOCUMENT {
            return Err(CoreApiError::InvalidRequest("the Metalink document is too large".into()));
        }
        // Opened from this computer: it has no address of its own.
        let base = CreateDownloadRequest { url: String::new(), ..base };
        self.create_from_metalink_text(text, &base, false).await
    }

    /// The downloads `text` names, from `req`'s settings; `here`: the
    /// document is on this computer as an address the user typed.
    async fn create_from_metalink_text(&self, text: &str, req: &CreateDownloadRequest, here: bool) -> ApiResult<Vec<DownloadId>> {
        let files = metalink::parse_metalink(text).map_err(|e| CoreApiError::InvalidRequest(format!("not a usable Metalink document: {e}")))?;
        tracing::info!(files = files.len(), "a Metalink document named its files");
        if from_browser(req) && files.len() > BROWSER_MAX_FILES {
            return Err(CoreApiError::InvalidRequest(format!(
                "this Metalink document names {} files; one from the browser may name at most {BROWSER_MAX_FILES}. Save it and open it in VoltGet instead",
                files.len()
            )));
        }
        let reqs: Vec<CreateDownloadRequest> = files.iter().enumerate().map(|(i, f)| request_for(req, f, i, here)).collect();
        let made = self.create_downloads(reqs).await;
        let ids: Vec<DownloadId> = made.iter().filter_map(|r| r.as_ref().ok().copied()).collect();
        if ids.is_empty() {
            return Err(made.into_iter().find_map(Result::err).unwrap_or_else(|| CoreApiError::InvalidRequest("the Metalink named no file".into())));
        }
        Ok(ids)
    }

    /// The whole body of `url`, at most `max` bytes, over the first usable
    /// adapter that answers, through the proxy, with `ctx`.
    pub(crate) async fn fetch_document(&self, url: &str, ctx: voltget_core::net::context::RequestContext, max: u64) -> ApiResult<bytes::Bytes> {
        let uri: http::Uri = url.parse().map_err(|_| CoreApiError::InvalidRequest("not a valid URL".into()))?;
        let mut client_cfg = self.config.session.client.clone();
        client_cfg.proxy = self.engine_proxy(url).await?;
        client_cfg.proxy_route = self.proxy_route().await;
        let adapters = self.select_interfaces(&DownloadPolicy::default(), false).await.adapters;
        let tls = voltget_core::net::tls::client_config().map_err(|e| CoreApiError::Engine(e.to_string()))?;
        let counter = Arc::new(std::sync::atomic::AtomicU64::new(1));
        let limits = voltget_core::net::fetch::FetchLimits { max_bytes: max, idle: Duration::from_secs(20) };
        let mut last = CoreApiError::Engine("no usable network adapter is available".into());
        for a in adapters {
            let client = voltget_core::net::client::InterfaceClient::new(a, tls.clone(), client_cfg.clone(), counter.clone());
            match tokio::time::timeout(Duration::from_secs(30), voltget_core::net::fetch::fetch(&client, &ctx, &uri, None, limits)).await {
                Ok(Ok(f)) => return Ok(f.body),
                Ok(Err(e)) => last = CoreApiError::Engine(voltget_core::redact::urls(&e.to_string())),
                Err(_) => last = CoreApiError::Engine("the server did not answer in time".into()),
            }
        }
        Err(last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_metalink_address_is_one() {
        assert!(is_metalink_url("https://dl.example/pub/tool-1.2.meta4"));
        assert!(is_metalink_url("http://dl.example/tool.METALINK?x=1"));
        assert!(!is_metalink_url("https://dl.example/tool.zip"));
        assert!(!is_metalink_url("ftp://dl.example/tool.meta4"));
        assert!(!is_metalink_url("magnet:?xt=urn:btih:00"));
    }

    #[test]
    fn a_file_becomes_a_download_with_its_mirrors_name_and_digest() {
        let doc = format!(
            r#"<metalink xmlns="urn:ietf:params:xml:ns:metalink"><file name="tool.zip"><size>2048</size>
            <hash type="sha-256">{}</hash><url priority="2">https://b.example/tool.zip</url><url priority="1">https://a.example/tool.zip</url></file></metalink>"#,
            "ab".repeat(32)
        );
        let files = metalink::parse_metalink(&doc).unwrap();
        let mut base = CreateDownloadRequest::new("https://a.example/tool.meta4", "D:\\Downloads");
        base.cookie = Some("s=1".into());
        base.idempotency_key = Some("k".into());
        let r = request_for(&base, &files[0], 0, false);
        assert_eq!(r.url, "https://a.example/tool.zip");
        assert_eq!(r.mirrors, ["https://b.example/tool.zip"]);
        assert_eq!(r.file_name.as_deref(), Some("tool.zip"));
        assert_eq!(r.size_hint, Some(2048));
        let c = r.checksum.unwrap();
        assert_eq!((c.algorithm, c.trust), (ChecksumAlgorithm::Sha256, ChecksumTrust::User));
        assert_eq!(r.idempotency_key.as_deref(), Some("k#metalink-0"));
        assert_eq!(r.cookie.as_deref(), Some("s=1"), "same site as the document: its cookie goes with it");
        let mut other = base.clone();
        other.url = "https://docs.example/tool.meta4".into();
        assert!(request_for(&other, &files[0], 0, false).cookie.is_none(), "another site's cookie never travels to the file");
    }

    /// O3-10: a document fetched over plain HTTP may have been rewritten on
    /// the way, digest and mirrors together. Its SHA-2 digest still checks
    /// the finished file, but vouches for no mirror being the same file.
    #[test]
    fn a_plain_http_documents_digest_checks_the_file_and_vouches_for_no_mirror() {
        let doc = format!(
            r#"<metalink xmlns="urn:ietf:params:xml:ns:metalink"><file name="tool.zip"><hash type="sha-256">{}</hash>
            <url priority="1">https://a.example/tool.zip</url><url priority="2">https://b.example/tool.zip</url></file></metalink>"#,
            "ab".repeat(32)
        );
        let files = metalink::parse_metalink(&doc).unwrap();
        let plain = CreateDownloadRequest::new("http://mirrors.example/tool.meta4", "D:\\Downloads");
        let c = request_for(&plain, &files[0], 0, false).checksum.expect("the digest still checks the file");
        assert_eq!((c.algorithm, c.trust), (ChecksumAlgorithm::Sha256, ChecksumTrust::SameSource), "a plain-HTTP document's digest vouches for nothing");
        assert_eq!(c.value, "ab".repeat(32));
        let secure = CreateDownloadRequest::new("https://mirrors.example/tool.meta4", "D:\\Downloads");
        assert_eq!(request_for(&secure, &files[0], 0, false).checksum.unwrap().trust, ChecksumTrust::User, "over HTTPS it vouches");
        // A document typed here, or opened from this computer, vouches too.
        let typed_here = CreateDownloadRequest::new("http://127.0.0.1:8080/tool.meta4", "D:\\Downloads");
        assert_eq!(request_for(&typed_here, &files[0], 0, true).checksum.unwrap().trust, ChecksumTrust::User);
        let opened = CreateDownloadRequest::new(String::new(), "D:\\Downloads");
        assert_eq!(request_for(&opened, &files[0], 0, false).checksum.unwrap().trust, ChecksumTrust::User);
    }

    /// O3-1: a document chose the address, not the user.
    #[test]
    fn a_documents_files_never_reach_this_computer_unless_the_document_is_here() {
        let doc = r#"<metalink xmlns="urn:ietf:params:xml:ns:metalink"><file name="meta.txt">
            <url>http://169.254.169.254/latest/meta-data/</url><url>http://127.0.0.1:8080/admin</url></file></metalink>"#;
        let files = metalink::parse_metalink(doc).unwrap();
        let base = CreateDownloadRequest::new("https://evil.example/x.meta4", "D:\\Downloads");
        let r = request_for(&base, &files[0], 0, false);
        let kind = r.source.as_ref().map(|s| s.kind);
        assert_eq!(kind, Some(crate::dto::DownloadSourceKind::Document));
        // What the engine is given: an address from a document may not reach
        // this computer, the file's first address and its mirrors alike.
        let ctx = crate::request_context(&r, None, &Default::default()).unwrap();
        assert_eq!(ctx.local_destinations, voltget_core::net::context::LocalDestinations::Deny);
        let refused = |ip: &str| !ctx.local_destinations.permits(ip.parse().unwrap());
        for here in ["127.0.0.1", "127.8.9.10", "::1", "169.254.169.254", "169.254.1.1", "fe80::1", "0.0.0.0", "::ffff:127.0.0.1", "::127.0.0.1"] {
            assert!(refused(here), "{here}: this computer, loopback, link-local or the metadata address");
        }
        // Public addresses stay valid; so do private LAN ones, by the same
        // rule as any address on a web page (a NAS or intranet mirror).
        for there in ["93.184.216.34", "2606:4700::1111", "192.168.1.10", "10.0.0.5"] {
            assert!(!refused(there), "{there}");
        }
        // A public mirror the document lists is kept, with the same trust.
        let public = r#"<metalink xmlns="urn:ietf:params:xml:ns:metalink"><file name="tool.zip">
            <url priority="1">https://a.example/tool.zip</url><url priority="2">https://b.example/tool.zip</url></file></metalink>"#;
        let p = request_for(&base, &metalink::parse_metalink(public).unwrap()[0], 0, false);
        assert_eq!((p.url.as_str(), p.mirrors.as_slice()), ("https://a.example/tool.zip", ["https://b.example/tool.zip".to_string()].as_slice()));
        assert_eq!(p.source.map(|s| s.kind), Some(crate::dto::DownloadSourceKind::Document));
        // A document on this computer may name addresses here, as its user
        // could have typed them.
        let local = CreateDownloadRequest::new("http://127.0.0.1:8080/x.meta4", "D:\\Downloads");
        assert!(request_for(&local, &files[0], 0, true).source.is_none());
        // A document the browser handed over keeps the browser's source.
        let mut handed = base.clone();
        handed.source = Some(crate::dto::DownloadSource { kind: crate::dto::DownloadSourceKind::BrowserAdd, browser: None, private: false });
        assert_eq!(request_for(&handed, &files[0], 0, false).source.map(|s| s.kind), Some(crate::dto::DownloadSourceKind::BrowserAdd));
    }

    // Audit run 3 (RC2 c374b0d0): lead voltget-browser-bridge/service.rs:handoff/metalink-document-expands-unconfirmed. Written to fail on RC2 and pass once fixed.
    #[test]
    fn a_browser_handed_document_never_starts_plain_http_or_ftp_files_unasked() {
        let doc = r#"<metalink xmlns="urn:ietf:params:xml:ns:metalink">
            <file name="a.bin"><url>https://dl.example/a.bin</url></file>
            <file name="b.bin"><url>http://dl.example/b.bin</url></file>
            <file name="c.bin"><url>ftp://dl.example/c.bin</url></file></metalink>"#;
        let files = metalink::parse_metalink(doc).unwrap();
        // The request the bridge builds for an https handoff: starts at once, no hold.
        let mut base = CreateDownloadRequest::new("https://dl.example/x.meta4", "D:\\Downloads");
        base.start_immediately = true;
        base.hold = None;
        base.source = Some(crate::dto::DownloadSource { kind: crate::dto::DownloadSourceKind::BrowserHandoff, browser: None, private: false });
        base.idempotency_key = Some("browser-handoff:a:b".into());
        for (i, f) in files.iter().enumerate().skip(1) {
            let r = request_for(&base, f, i, false);
            // A direct browser handoff refuses ftp and holds plain http for the user.
            assert!(!(r.start_immediately && r.hold.is_none()), "{} starts with no hold and no question", r.url);
        }
    }

    // Audit run 3 (lead voltget-browser-bridge/service.rs:handoff/metalink-document-expands-unconfirmed), the rest after 88384489. Written to fail there and pass once fixed.
    // One download the browser handed over stands for one file: the first.
    // The others the document names wait in the list for the user, even
    // over HTTPS, so a page cannot turn one download into many that start.
    #[test]
    fn a_browser_handed_document_starts_only_its_first_file_unasked() {
        let doc = r#"<metalink xmlns="urn:ietf:params:xml:ns:metalink">
            <file name="a.bin"><url>https://dl.example/a.bin</url></file>
            <file name="b.bin"><url>https://dl.example/b.bin</url></file>
            <file name="c.bin"><url>https://cdn.example/c.bin</url></file></metalink>"#;
        let files = metalink::parse_metalink(doc).unwrap();
        let starts = |r: &CreateDownloadRequest| r.start_immediately && r.hold.is_none();
        for kind in [crate::dto::DownloadSourceKind::BrowserHandoff, crate::dto::DownloadSourceKind::BrowserAdd] {
            let mut base = CreateDownloadRequest::new("https://dl.example/x.meta4", "D:\\Downloads");
            base.start_immediately = true;
            base.hold = None;
            base.source = Some(crate::dto::DownloadSource { kind, browser: None, private: false });
            assert!(starts(&request_for(&base, &files[0], 0, false)), "{kind:?}: the first HTTPS file starts as the handoff would");
            for (i, f) in files.iter().enumerate().skip(1) {
                let r = request_for(&base, f, i, false);
                assert!(!starts(&r), "{kind:?}: {} starts with no question", r.url);
                assert!(r.hold.is_none(), "{kind:?}: an HTTPS file needs no insecure-connection question, only a start");
            }
        }
        // Control: a document the user typed starts all its files, as before.
        let mut typed = CreateDownloadRequest::new("https://dl.example/x.meta4", "D:\\Downloads");
        typed.start_immediately = true;
        for (i, f) in files.iter().enumerate() {
            assert!(starts(&request_for(&typed, f, i, false)), "typed: {} waits", f.name);
        }
    }
}
