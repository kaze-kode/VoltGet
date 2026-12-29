// SPDX-License-Identifier: AGPL-3.0-only
//! What is installed already, and what installing now would mean.
//!
//! VoltGet's uninstall entry has one name in both hives, so an install by
//! this setup, by Tauri's NSIS installer (per machine) or by an earlier
//! per-user build is found the same way. A user sees at most one VoltGet:
//! installing in one scope while the other scope holds VoltGet is refused
//! with an explanation, never migrated silently.

use std::cmp::Ordering;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::scope::Scope;
use crate::sys::System;
use crate::{names, Hive, RegValue};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Installed {
    pub scope: Scope,
    pub dir: PathBuf,
    pub version: String,
    /// Installed by this setup (`VoltGetInstaller=direct`), not NSIS.
    pub direct: bool,
}

fn sz(v: Option<RegValue>) -> Option<String> {
    match v {
        Some(RegValue::Sz(s)) => Some(s),
        _ => None,
    }
}

fn unquote(s: &str) -> String {
    s.trim().trim_matches('"').trim_end_matches('\\').to_string()
}

/// The installs visible to this user: theirs (HKCU) and the machine's.
pub fn find(sys: &System) -> Vec<Installed> {
    let mut out = Vec::new();
    for (hive, scope) in [(Hive::User, Scope::User), (Hive::Machine, Scope::Machine)] {
        let get = |n: &str| sz(sys.reg.get(hive, names::UNINSTALL_KEY, n));
        let Some(dir) = get("InstallLocation").map(|d| unquote(&d)).filter(|d| !d.is_empty()) else { continue };
        out.push(Installed {
            scope,
            dir: PathBuf::from(dir),
            version: get("DisplayVersion").unwrap_or_default(),
            direct: get("VoltGetInstaller").as_deref() == Some("direct"),
        });
    }
    out
}

/// Dotted numeric versions; a pre-release (`-beta`) sorts before its release.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    let split = |v: &str| -> (Vec<u64>, Option<String>) {
        let (core, pre) = match v.split_once('-') {
            Some((c, p)) => (c, Some(p.to_string())),
            None => (v, None),
        };
        (core.split('.').map(|n| n.parse().unwrap_or(0)).collect(), pre)
    };
    let (mut ca, pa) = split(a);
    let (mut cb, pb) = split(b);
    let n = ca.len().max(cb.len());
    ca.resize(n, 0);
    cb.resize(n, 0);
    ca.cmp(&cb).then_with(|| match (pa, pb) {
        (None, None) => Ordering::Equal,
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (Some(x), Some(y)) => compare_pre(&x, &y),
    })
}

/// Round 97 (I5): pre-release tails in semver order (§11), as the in-app
/// updater compares them: dot-separated identifiers, numbers numerically
/// and before words, a shorter list first when the rest is equal. A plain
/// string order made `beta.10` older than `beta.9`, so Setup refused the
/// update the updater offered.
fn compare_pre(a: &str, b: &str) -> Ordering {
    let ids = |v: &str| v.split('+').next().unwrap_or("").split('.').map(str::to_string).collect::<Vec<_>>();
    let (xa, xb) = (ids(a), ids(b));
    for (x, y) in xa.iter().zip(&xb) {
        let o = match (x.parse::<u64>(), y.parse::<u64>()) {
            (Ok(m), Ok(n)) => m.cmp(&n),
            (Ok(_), Err(_)) => Ordering::Less,
            (Err(_), Ok(_)) => Ordering::Greater,
            (Err(_), Err(_)) => x.cmp(y),
        };
        if o != Ordering::Equal {
            return o;
        }
    }
    xa.len().cmp(&xb.len())
}

/// What installing `version` for `scope` means here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Decision {
    Fresh,
    Upgrade { from: String, dir: PathBuf },
    Reinstall { dir: PathBuf },
    /// A newer VoltGet is installed: refused.
    Downgrade { installed: String },
    /// VoltGet is installed in the other scope: refused, explained.
    OtherScope { installed: Scope, dir: PathBuf },
}

impl Decision {
    pub fn allowed(&self) -> bool {
        matches!(self, Decision::Fresh | Decision::Upgrade { .. } | Decision::Reinstall { .. })
    }

    /// The folder an upgrade or reinstall must use (the installed one).
    pub fn fixed_dir(&self) -> Option<&PathBuf> {
        match self {
            Decision::Upgrade { dir, .. } | Decision::Reinstall { dir } => Some(dir),
            _ => None,
        }
    }

    pub fn message(&self) -> Option<String> {
        match self {
            Decision::Downgrade { installed } => Some(format!("A newer VoltGet ({installed}) is already installed. Uninstall it first to install this version.")),
            Decision::OtherScope { installed: Scope::Machine, .. } => {
                Some("VoltGet is installed for all users on this PC. Update it by choosing \u{201c}All users on this PC\u{201d}, or have an administrator uninstall it first.".into())
            }
            Decision::OtherScope { installed: Scope::User, .. } => {
                Some("VoltGet is installed just for you. Update it by choosing \u{201c}Just me\u{201d}, or uninstall your copy first to install it for all users.".into())
            }
            _ => None,
        }
    }
}

pub fn decide(installed: &[Installed], scope: Scope, version: &str) -> Decision {
    if let Some(i) = installed.iter().find(|i| i.scope == scope) {
        return match compare_versions(version, &i.version) {
            Ordering::Greater => Decision::Upgrade { from: i.version.clone(), dir: i.dir.clone() },
            Ordering::Equal => Decision::Reinstall { dir: i.dir.clone() },
            Ordering::Less => Decision::Downgrade { installed: i.version.clone() },
        };
    }
    if let Some(i) = installed.iter().find(|i| i.scope != scope) {
        return Decision::OtherScope { installed: i.scope, dir: i.dir.clone() };
    }
    Decision::Fresh
}

/// The scope the setup offers first: what is installed, else Just me.
pub fn default_scope(installed: &[Installed]) -> Scope {
    installed.iter().find(|i| i.scope == Scope::User).or_else(|| installed.first()).map(|i| i.scope).unwrap_or(Scope::User)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::txn::tests::Sandbox;

    #[test]
    fn versions_compare_numerically() {
        assert_eq!(compare_versions("1.10.0", "1.9.9"), Ordering::Greater);
        assert_eq!(compare_versions("1.0", "1.0.0"), Ordering::Equal);
        assert_eq!(compare_versions("1.0.0-beta", "1.0.0"), Ordering::Less);
        assert_eq!(compare_versions("0.1.1", "0.1.0"), Ordering::Greater);
    }

    /// Round 97 (I5): pre-releases in semver order, as the updater has them.
    #[test]
    fn pre_releases_compare_as_the_updater_does() {
        assert_eq!(compare_versions("1.1.0-beta.10", "1.1.0-beta.9"), Ordering::Greater);
        assert_eq!(compare_versions("1.0.0-rc.2", "1.0.0-rc.10"), Ordering::Less);
        assert_eq!(compare_versions("1.0.0-alpha", "1.0.0-alpha.1"), Ordering::Less);
        assert_eq!(compare_versions("1.0.0-alpha.1", "1.0.0-alpha.beta"), Ordering::Less);
        assert_eq!(compare_versions("1.0.0-beta", "1.0.0-rc.1"), Ordering::Less);
        assert_eq!(compare_versions("1.0.0-rc.1", "1.0.0-rc.1"), Ordering::Equal);
    }

    fn inst(scope: Scope, v: &str) -> Installed {
        Installed { scope, dir: PathBuf::from(format!(r"C:\{scope:?}\VoltGet")), version: v.into(), direct: true }
    }

    #[test]
    fn every_combination_has_one_honest_answer() {
        assert_eq!(decide(&[], Scope::User, "1.0.0"), Decision::Fresh);
        assert!(matches!(decide(&[inst(Scope::User, "0.9.0")], Scope::User, "1.0.0"), Decision::Upgrade { .. }));
        assert!(matches!(decide(&[inst(Scope::Machine, "1.0.0")], Scope::Machine, "1.0.0"), Decision::Reinstall { .. }));
        assert!(matches!(decide(&[inst(Scope::User, "2.0.0")], Scope::User, "1.0.0"), Decision::Downgrade { .. }));
        let other = decide(&[inst(Scope::Machine, "1.0.0")], Scope::User, "1.0.0");
        assert!(!other.allowed() && other.message().unwrap().contains("all users"));
        let other = decide(&[inst(Scope::User, "1.0.0")], Scope::Machine, "1.0.0");
        assert!(!other.allowed() && other.message().unwrap().contains("just for you"));
        // An upgrade keeps its folder.
        assert_eq!(decide(&[inst(Scope::User, "0.9.0")], Scope::User, "1.0.0").fixed_dir(), Some(&PathBuf::from(r"C:\User\VoltGet")));
        assert_eq!(default_scope(&[inst(Scope::Machine, "1.0.0")]), Scope::Machine);
        assert_eq!(default_scope(&[]), Scope::User);
    }

    #[test]
    fn an_nsis_install_is_found_by_its_entry() {
        let sb = Sandbox::new("nsis-find");
        let sys = sb.sys();
        // What Tauri's NSIS template writes (per machine).
        sys.reg.set(Hive::Machine, names::UNINSTALL_KEY, "InstallLocation", &RegValue::Sz(r#""C:\Program Files\VoltGet""#.into())).unwrap();
        sys.reg.set(Hive::Machine, names::UNINSTALL_KEY, "DisplayVersion", &RegValue::Sz("0.1.0".into())).unwrap();
        let found = find(sys);
        assert_eq!(found, vec![Installed { scope: Scope::Machine, dir: PathBuf::from(r"C:\Program Files\VoltGet"), version: "0.1.0".into(), direct: false }]);
    }
}
