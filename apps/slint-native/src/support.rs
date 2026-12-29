// SPDX-License-Identifier: AGPL-3.0-only
//! Copy Support Information (help/support.ts, help/useSupportInfo.ts): what
//! someone helping with a problem needs to know about this VoltGet, and
//! nothing private. One action for the Help menu and the Guide.
//!
//! Included: the version and channel, Windows and the architecture, the
//! language and detail level, counts of downloads by status, the browser
//! integration summary, whether a proxy and quotas are set, and the typed
//! error codes of recent failures. Never included: a URL, a host name, a file
//! name or path, a cookie, a password, a token, a proxy address or its login.
//! The report is in English, the language support reads, whatever the
//! interface's language. (Export Diagnostics is the fuller, saved bundle.)

use voltget_app_api::journal::{EventKind, JournalQuery};

use crate::app;

pub struct SupportInput {
    pub version: String,
    pub channel: &'static str,
    /// What the system line is called: "Windows" there; elsewhere a neutral "System".
    pub os_label: &'static str,
    /// "Windows 11", "Windows 10", or "Windows" when the version is not known;
    /// on Linux the distribution's own name (os-release `PRETTY_NAME`).
    pub os: String,
    /// Further lines about the system, after it: on Linux the kernel, the
    /// desktop and the session type. None on Windows.
    pub system: Vec<(&'static str, String)>,
    /// "x64", "arm64", or "" when not known.
    pub arch: &'static str,
    pub language: String,
    pub detail_level: String,
    pub contract: u32,
    /// Each download's status bucket (`presentation(d).bucket`).
    pub buckets: Vec<&'static str>,
    pub browsers: String,
    pub proxy: bool,
    pub quotas: usize,
    /// Typed codes of recent failures, e.g. `http_404`.
    pub recent_errors: Vec<String>,
}

/// An error code is a short machine word (`^[a-z0-9_.-]{1,48}$`, any case);
/// anything else is left out rather than risk copying text from a server.
fn is_code(c: &str) -> bool {
    (1..=48).contains(&c.len()) && c.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// `supportText`: the report, as plain text. Pure, so what it may contain is tested.
pub fn support_text(i: &SupportInput) -> String {
    let mut buckets: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    for b in &i.buckets {
        *buckets.entry(b).or_default() += 1;
    }
    let by_status = if buckets.is_empty() { "none".to_string() } else { buckets.iter().map(|(b, n)| format!("{b} {n}")).collect::<Vec<_>>().join(", ") };
    let mut codes: Vec<&str> = Vec::new();
    for c in i.recent_errors.iter().map(String::as_str).filter(|c| is_code(c)) {
        if !codes.contains(&c) {
            codes.push(c);
        }
    }
    let mut lines = vec![
        "VoltGet support information".to_string(),
        format!("Version: {} ({})", if i.version.is_empty() { "unknown" } else { &i.version }, i.channel),
        format!("{}: {}{}", i.os_label, i.os, if i.arch.is_empty() { String::new() } else { format!(" {}", i.arch) }),
    ];
    lines.extend(i.system.iter().map(|(k, v)| format!("{k}: {v}")));
    lines.extend([
        format!("Language: {}", i.language),
        format!("Detail level: {}", i.detail_level),
        format!("Core contract: {}", i.contract),
        format!("Downloads: {} ({by_status})", i.buckets.len()),
        format!("Browser integration: {}", i.browsers),
        format!("Proxy: {}", if i.proxy { "set" } else { "none" }),
        format!("Data quotas: {}", i.quotas),
        format!("Recent error codes: {}", if codes.is_empty() { "none".to_string() } else { codes.join(", ") }),
    ]);
    lines.join("\r\n")
}

/// The status bucket's name, as status.ts spells it.
pub fn bucket_name(b: crate::model::Bucket) -> &'static str {
    use crate::model::Bucket as B;
    match b {
        B::Active => "active",
        B::Queued => "queued",
        B::Paused => "paused",
        B::Completed => "completed",
        B::Failed => "failed",
        B::Seeding => "seeding",
    }
}

/// Windows by its build (11 from build 22000, as the web view's client
/// hints tell them apart), unknown rather than guessed.
#[cfg(windows)]
fn windows_name() -> String {
    let build = crate::hkcu::get_machine_string(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion", "CurrentBuildNumber").and_then(|b| b.trim().parse::<u32>().ok());
    match build {
        Some(b) if b >= 22000 => "Windows 11".into(),
        Some(_) => "Windows 10".into(),
        None => "Windows".into(),
    }
}

/// The system's line and the lines after it: Windows by its build.
#[cfg(windows)]
fn system() -> (&'static str, String, Vec<(&'static str, String)>) {
    ("Windows", windows_name(), Vec::new())
}

/// Linux: the distribution's name, the kernel, the desktop and the session
/// type ("unknown" for what is not known). Nothing about the user or the
/// machine's name.
#[cfg(not(windows))]
fn system() -> (&'static str, String, Vec<(&'static str, String)>) {
    let read = |p: &str| std::fs::read_to_string(p).ok();
    let os = read("/etc/os-release").or_else(|| read("/usr/lib/os-release")).and_then(|t| pretty_name(&t)).unwrap_or_else(|| "Linux".into());
    let kernel = read("/proc/sys/kernel/osrelease").map(|k| plain(&k)).filter(|k| !k.is_empty()).unwrap_or_else(|| "unknown".into());
    let var = |k: &str| std::env::var(k).ok().map(|v| plain(&v)).filter(|v| !v.is_empty()).unwrap_or_else(|| "unknown".into());
    ("System", os, vec![("Kernel", kernel), ("Desktop", var("XDG_CURRENT_DESKTOP")), ("Session", var("XDG_SESSION_TYPE"))])
}

/// One line of text: no control characters, at most 80 characters.
#[cfg_attr(windows, allow(dead_code))]
fn plain(s: &str) -> String {
    s.trim().chars().filter(|c| !c.is_control()).take(80).collect()
}

/// os-release's `PRETTY_NAME`, its shell quoting taken off (os-release(5)).
#[cfg_attr(windows, allow(dead_code))]
fn pretty_name(os_release: &str) -> Option<String> {
    let v = os_release.lines().find_map(|l| l.trim().strip_prefix("PRETTY_NAME="))?.trim();
    let v = if v.len() >= 2 && ((v.starts_with('"') && v.ends_with('"')) || (v.starts_with('\'') && v.ends_with('\''))) { &v[1..v.len() - 1] } else { v };
    let mut out = String::new();
    let mut it = v.chars();
    while let Some(c) = it.next() {
        if c == '\\' {
            if let Some(n) = it.next() {
                out.push(n);
            }
        } else {
            out.push(c);
        }
    }
    Some(plain(&out)).filter(|s| !s.is_empty())
}

fn arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "x86",
        _ => "",
    }
}

/// Gather the facts, copy them, and say so.
pub fn copy() {
    let core = app::core();
    app::spawn(
        async move {
            let snap = core.snapshot().await;
            let quotas = core.quotas().await.len();
            let failures = core.journal(JournalQuery { download: None, since_ms: None, kinds: vec![EventKind::Failed], limit: Some(10) }).await;
            (snap, quotas, failures)
        },
        |(snap, quotas, failures)| {
            let t = app::lang();
            let (os_label, os, system) = system();
            let text = support_text(&SupportInput {
                version: app::shared().version.clone(),
                channel: if cfg!(debug_assertions) { "development" } else { "release" },
                os_label,
                os,
                system,
                arch: arch(),
                language: t.locale.to_string(),
                detail_level: app::pref_str("detailLevel").unwrap_or_else(|| "advanced".into()),
                contract: voltget_app_api::CONTRACT_VERSION,
                buckets: snap.downloads.iter().map(|d| bucket_name(crate::model::status_of(d, None).def().bucket)).collect(),
                browsers: crate::browser::support_line(),
                proxy: snap.settings.proxy.is_some(),
                quotas,
                recent_errors: failures.into_iter().filter_map(|f| f.code).collect(),
            });
            // round 98 (R14): "copied" only when it is on the clipboard (another program may hold it)
            if crate::shellops::copy_text(&text) {
                crate::windows::in_app_toast(t.s("help.support.copied"), String::new(), crate::notice::NoticeKind::Success, None, |_| {});
            } else {
                crate::windows::in_app_toast(t.s("error.command.generic"), String::new(), crate::notice::NoticeKind::Warn, None, |_| {});
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> SupportInput {
        SupportInput {
            version: "1.0.0".into(),
            channel: "release",
            os_label: "Windows",
            os: "Windows 11".into(),
            system: Vec::new(),
            arch: "x64",
            language: "ar".into(),
            detail_level: "advanced".into(),
            contract: 3,
            buckets: vec!["completed", "failed", "completed"],
            browsers: "not in this build".into(),
            proxy: true,
            quotas: 2,
            recent_errors: vec!["http_404".into(), "https://evil.example/x?token=1".into(), "http_404".into(), "connection reset by peer".into(), "dns.nxdomain".into()],
        }
    }

    #[test]
    fn the_report_says_the_facts_in_english_and_nothing_private() {
        let s = support_text(&input());
        assert_eq!(
            s,
            "VoltGet support information\r\nVersion: 1.0.0 (release)\r\nWindows: Windows 11 x64\r\nLanguage: ar\r\nDetail level: advanced\r\n\
             Core contract: 3\r\nDownloads: 3 (completed 2, failed 1)\r\nBrowser integration: not in this build\r\nProxy: set\r\n\
             Data quotas: 2\r\nRecent error codes: http_404, dns.nxdomain"
        );
        assert!(!s.contains("evil") && !s.contains("peer"));
    }

    #[test]
    fn nothing_known_is_said_as_unknown_or_none() {
        let s = support_text(&SupportInput { version: String::new(), arch: "", buckets: vec![], recent_errors: vec![], proxy: false, ..input() });
        assert!(s.contains("Version: unknown (release)") && s.contains("Windows: Windows 11\r\n") && s.contains("Downloads: 0 (none)"));
        assert!(s.contains("Proxy: none") && s.ends_with("Recent error codes: none"));
    }

    /// Linux: a neutral label, the distribution's own name, the kernel, the
    /// desktop and the session type.
    #[test]
    fn linux_says_its_distribution_kernel_desktop_and_session() {
        let s = support_text(&SupportInput {
            os_label: "System",
            os: "Ubuntu 22.04.4 LTS".into(),
            system: vec![("Kernel", "6.5.0-35-generic".into()), ("Desktop", "ubuntu:GNOME".into()), ("Session", "wayland".into())],
            ..input()
        });
        assert!(s.contains("\r\nSystem: Ubuntu 22.04.4 LTS x64\r\nKernel: 6.5.0-35-generic\r\nDesktop: ubuntu:GNOME\r\nSession: wayland\r\nLanguage: ar\r\n"), "{s}");
        assert!(!s.contains("Windows"));
        assert_eq!(pretty_name("NAME=\"Ubuntu\"\nPRETTY_NAME=\"Ubuntu 22.04.4 LTS\"\nID=ubuntu\n").as_deref(), Some("Ubuntu 22.04.4 LTS"));
        assert_eq!(pretty_name("PRETTY_NAME='Fedora Linux 40 (Workstation Edition)'").as_deref(), Some("Fedora Linux 40 (Workstation Edition)"));
        assert_eq!(pretty_name("PRETTY_NAME=Arch\\ Linux").as_deref(), Some("Arch Linux"));
        assert_eq!(pretty_name("ID=debian\n"), None);
        assert_eq!(pretty_name("PRETTY_NAME=\"\""), None);
        assert_eq!(plain("  6.5.0\n"), "6.5.0");
    }

    /// Round 98 (R14): nothing is called copied that is not on the clipboard.
    #[test]
    fn a_copy_that_failed_is_not_called_copied() {
        for (name, src) in [("support.rs", include_str!("support.rs")), ("browser.rs", include_str!("browser.rs"))] {
            let src = src.replace("\r\n", "\n");
            let code = src.split("\n#[cfg(test)]\nmod tests").next().unwrap();
            assert!(code.contains("if crate::shellops::copy_text("), "{name}");
            assert!(!code.contains("\n            crate::shellops::copy_text("), "{name}: the answer is read");
        }
        assert!(crate::i18n::I18n::new("en").has("error.command.generic"));
    }
}
