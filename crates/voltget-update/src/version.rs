// SPDX-License-Identifier: AGPL-3.0-only
//! Release versions: `MAJOR.MINOR.PATCH`, compared as numbers.
//!
//! Stable releases only, so a pre-release or build suffix is refused rather
//! than ordered: `1.2.3-beta` is not a Stable version at all. A leading `v`
//! is accepted because release tags are commonly written that way.

use std::cmp::Ordering;
use std::fmt;

use crate::{FaultCode, Result, UpdateError};

/// Longest version string considered. `18446744073709551615.x.y` is 45.
const MAX_LEN: usize = 48;

/// A Stable release version.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AppVersion(semver::Version);

impl AppVersion {
    /// Strictly `MAJOR.MINOR.PATCH`, optionally prefixed with `v`.
    pub fn parse(s: &str) -> Result<Self> {
        let bad = || UpdateError::new(FaultCode::MalformedManifest, "not a MAJOR.MINOR.PATCH version");
        if s.is_empty() || s.len() > MAX_LEN {
            return Err(bad());
        }
        let bare = s.strip_prefix('v').unwrap_or(s);
        // semver itself refuses leading zeros and non-digits; this refuses
        // the suffixes it would otherwise accept.
        if !bare.chars().all(|c| c.is_ascii_digit() || c == '.') || bare.split('.').count() != 3 {
            return Err(bad());
        }
        let v = semver::Version::parse(bare).map_err(|_| bad())?;
        Ok(Self(v))
    }

    pub fn major(&self) -> u64 {
        self.0.major
    }
}

impl Ord for AppVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        // Numeric, component by component: 1.0.10 > 1.0.9, 1.10.0 > 1.9.0.
        (self.0.major, self.0.minor, self.0.patch).cmp(&(other.0.major, other.0.minor, other.0.patch))
    }
}

impl PartialOrd for AppVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for AppVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0.major, self.0.minor, self.0.patch)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> AppVersion {
        AppVersion::parse(s).unwrap()
    }

    #[test]
    fn versions_compare_as_numbers_never_as_text() {
        assert!(v("1.0.9") < v("1.0.10"));
        assert!(v("1.9.0") < v("1.10.0"));
        assert!(v("0.9.9") < v("1.0.0"));
        assert!(v("2.0.0") > v("1.99.99"));
        // The mistake this guards against.
        assert!("1.0.9" > "1.0.10", "as text the order is wrong");
    }

    #[test]
    fn equal_and_older_versions_are_recognised() {
        assert_eq!(v("1.2.3").cmp(&v("1.2.3")), Ordering::Equal);
        assert_eq!(v("v1.2.3"), v("1.2.3"));
        assert!(v("1.2.2") < v("1.2.3"));
    }

    #[test]
    fn only_plain_stable_versions_parse() {
        for bad in [
            "", "1", "1.2", "1.2.3.4", "1.2.3-beta", "1.2.3+build", "01.2.3", "1.02.3", "a.b.c", " 1.2.3", "1.2.3 ",
            "vv1.2.3", "-1.2.3", "1..3", "1.2.", "１.２.３",
        ] {
            assert!(AppVersion::parse(bad).is_err(), "{bad:?} parsed");
        }
        assert!(AppVersion::parse(&"9".repeat(60)).is_err());
        assert_eq!(v("10.20.30").to_string(), "10.20.30");
    }
}
