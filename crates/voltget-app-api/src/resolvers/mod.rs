// SPDX-License-Identifier: AGPL-3.0-only
//! Specialised resolvers: the rare sources the engine's universal resolver
//! cannot understand from behaviour alone.
//!
//! Every HTTP download already gets the universal resolver
//! (`voltget_core::source::universal`): its address followed again, the page
//! it lands on read for the file, the page the browser came from read the
//! same way, each candidate probed and every link proven the same file before
//! it writes. A new file host that behaves like the web usually does needs
//! nothing here.
//!
//! A resolver belongs here only when a source's behaviour cannot be inferred:
//! a proprietary API, a page whose address cannot be derived from anything
//! the download knows, a non-standard confirmation protocol. It is handed to
//! the engine as a fallback, tried after every generic stage, and the engine
//! never learns whose it is. This is the one place a download's address is
//! matched to one.
//!
//! Today there is one: MediaFire's direct link pasted without the page it
//! came from (see `mediafire`).

mod mediafire;

use std::sync::Arc;

use voltget_core::source::SourceResolver;

pub use mediafire::MediaFireResolver;

/// The specialised fallback for a download from `url`, or `None` — the
/// usual answer, and then the universal resolver alone serves it.
pub fn select(url: &str) -> Option<Arc<dyn SourceResolver>> {
    MediaFireResolver::for_url(url).map(|r| Arc::new(r) as Arc<dyn SourceResolver>)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fallback_is_chosen_only_for_what_the_generic_stages_cannot_infer() {
        let mf = select("https://download2294.mediafire.com/t0k/abc123key/file.zip").expect("a direct link, no page known");
        assert_eq!(mf.provider(), "mediafire");
        for other in [
            // A file's page, a share page, a signed link: all generic.
            "https://www.mediafire.com/file/abc123key/file.zip/file",
            "https://example.com/file.zip",
            "https://cdn.example.net/signed/abc?token=1",
            "https://drive.example.com/uc?export=download&id=1AbC",
            "ftp://example.com/x",
            "https://mediafire.com.example.org/file/abc123key",
        ] {
            assert!(select(other).is_none(), "{other}");
        }
    }
}
