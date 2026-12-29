// SPDX-License-Identifier: AGPL-3.0-only
//! Which hosters a provider serves, and how long that answer is good for.
//!
//! The list runs to hundreds of domains and changes slowly. Fetching it on
//! every Add would make the window wait on the network for a question whose
//! answer was the same an hour ago, so it is fetched once and kept.
//!
//! Two things follow from that, and both are deliberate:
//!
//! * **A stale list is still used.** When the refresh fails — the provider is
//!   down, the machine is offline — the previous answer goes on being used
//!   rather than being thrown away. A list a day old is a far better guide
//!   than no list, and the only cost of being wrong is one download taking
//!   the native path.
//! * **No list means no routing.** An empty cache that has never been filled
//!   matches nothing, so Auto quietly stays native until the list arrives.
//!   Guessing that a host is supported would spend the user's account on a
//!   call that was going to fail.
//!
//! The list belongs here, not in the frontend: a hard-coded list of hosters
//! in React would be wrong the week after it was written.

use std::time::{Duration, Instant};

/// How long a fetched list is used before a refresh is attempted.
pub const FRESH_FOR: Duration = Duration::from_secs(6 * 60 * 60);

/// Hosters a provider serves.
#[derive(Debug, Clone, Default)]
pub struct HostList {
    /// Lower-case domains, sorted, without duplicates.
    domains: Vec<String>,
    fetched: Option<Instant>,
}

impl HostList {
    pub fn new(domains: impl IntoIterator<Item = String>) -> Self {
        let mut domains: Vec<String> = domains
            .into_iter()
            .map(|d| d.trim().trim_start_matches('.').trim_end_matches('.').to_ascii_lowercase())
            .filter(|d| !d.is_empty() && d.contains('.') && !d.contains('/'))
            .collect();
        domains.sort();
        domains.dedup();
        Self { domains, fetched: Some(Instant::now()) }
    }

    /// Nothing has ever been fetched.
    pub fn is_empty(&self) -> bool {
        self.domains.is_empty()
    }

    pub fn len(&self) -> usize {
        self.domains.len()
    }

    pub fn domains(&self) -> &[String] {
        &self.domains
    }

    /// Whether a refresh is due. A list that has never been fetched always is.
    pub fn is_stale(&self) -> bool {
        self.fetched.map(|t| t.elapsed() >= FRESH_FOR).unwrap_or(true)
    }

    /// Whether the provider serves this host.
    ///
    /// A listed domain covers its subdomains, because that is how hosters
    /// work: `example.com` in the list means `www.example.com` and
    /// `dl4.example.com` too. It must not mean `notexample.com`, so the match
    /// is on a label boundary, never on a suffix of the text.
    pub fn serves(&self, host: &str) -> bool {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        self.domains.iter().any(|d| host == *d || host.ends_with(&format!(".{d}")))
    }

    /// The listed domain that matched, for showing where a download went.
    pub fn matching(&self, host: &str) -> Option<&str> {
        let host = host.trim_end_matches('.').to_ascii_lowercase();
        self.domains
            .iter()
            .filter(|d| host == **d || host.ends_with(&format!(".{d}")))
            // The most specific listing wins, so `a.example.com` beats
            // `example.com` when both are listed.
            .max_by_key(|d| d.len())
            .map(String::as_str)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list() -> HostList {
        HostList::new(["Example.com".into(), "files.example.org".into(), " rapid.example.net ".into(), "".into()])
    }

    #[test]
    fn domains_are_normalised_and_rubbish_is_dropped() {
        let l = list();
        assert_eq!(l.domains(), ["example.com", "files.example.org", "rapid.example.net"]);
    }

    #[test]
    fn a_listed_domain_covers_its_subdomains_and_nothing_else() {
        let l = list();
        assert!(l.serves("example.com"));
        assert!(l.serves("dl4.example.com"));
        assert!(l.serves("EXAMPLE.COM"));
        assert!(!l.serves("notexample.com"), "a suffix of the text is not a subdomain");
        assert!(!l.serves("example.com.evil.test"));
        assert!(!l.serves("example.org"));
    }

    #[test]
    fn the_most_specific_listing_is_the_one_reported() {
        let l = HostList::new(["example.org".into(), "files.example.org".into()]);
        assert_eq!(l.matching("dl.files.example.org"), Some("files.example.org"));
        assert_eq!(l.matching("other.example.org"), Some("example.org"));
        assert_eq!(l.matching("example.net"), None);
    }

    #[test]
    fn a_list_that_was_never_fetched_serves_nothing_and_is_stale() {
        let l = HostList::default();
        assert!(l.is_empty());
        assert!(l.is_stale());
        assert!(!l.serves("example.com"), "an empty cache must not guess");
    }

    #[test]
    fn a_fetched_list_is_fresh() {
        assert!(!list().is_stale());
    }
}
