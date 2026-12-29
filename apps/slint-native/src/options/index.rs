// SPDX-License-Identifier: AGPL-3.0-only
//! The settings search's index (windows/optionsIndex.ts, GUI-082): each
//! Options section, its page, and the messages inside it — labels, help and
//! choices — so a search finds a setting by any of its words in the reader's
//! language, plus each page's other words for what it holds.

use crate::i18n::I18n as Lang;

const INDEX: &[(&str, &str, &[&str])] = &[
    ("notifications", "options.notifications.desktop", &["options.notifications.enabled", "options.notifications.enabledHelp", "options.notifications.quiet", "options.notifications.quietHelp", "options.notifications.quietFrom", "options.notifications.quietTo"]),
    ("notifications", "options.notifications.events", &["options.notifications.eventsHelp", "options.notifications.done", "options.notifications.doneHelp", "options.notifications.fail", "options.notifications.clipboard", "options.notifications.extract", "options.notifications.extractFail", "options.notifications.threat", "options.notifications.scanFailed", "options.notifications.update"]),
    ("general", "options.general.startup", &["options.general.autostart", "options.general.autostartUnavailable", "options.general.autostartBlocked", "options.general.autostartMinimized", "options.general.autostartMinimizedHelp"]),
    ("browser", "options.windows.title", &["options.windows.help", "options.windows.magnet", "options.windows.torrent", "options.general.autostartUnavailable", "options.windows.openDefaults"]),
    ("general", "options.updates.title", &["options.updates.modeHelp", "options.updates.mode.automatic", "options.updates.mode.download", "options.updates.mode.notify", "options.updates.mode.manual", "options.updates.current", "options.updates.lastChecked", "options.updates.never"]),
    ("archives", "options.archive.title", &["options.archive.help", "options.archive.policy", "options.archive.policyHelp", "options.archive.policy.off", "options.archive.policy.ask", "options.archive.policy.auto", "options.archive.conflict", "options.archive.conflictHelp", "options.archive.conflict.rename", "options.archive.conflict.skip", "options.archive.conflict.overwrite", "options.archive.concurrency", "options.archive.concurrencyHelp", "options.archive.deleteAfter", "options.archive.deleteAfterHelp"]),
    ("archives", "options.archive.engine", &["options.archive.engineHelp", "props.status", "options.archive.engineFound", "options.archive.engineMissing", "archive.enginePath", "inspector.details", "options.archive.engineChosen", "options.archive.engineGet", "options.archive.engineChoose", "options.archive.engineSearch"]),
    ("integrations", "options.debrid.title", &["options.debrid.help", "options.debrid.service", "options.debrid.realDebrid", "props.status", "options.debrid.account", "options.debrid.plan", "options.debrid.expires", "options.debrid.sites", "options.debrid.sitesHelp", "options.debrid.sitesUnknown", "options.debrid.use", "options.debrid.useHelp", "options.debrid.verify", "options.debrid.disconnect", "options.debrid.token", "options.debrid.tokenHelp", "options.debrid.connect"]),
    ("general", "options.general.language", &["options.general.languageHelp", "options.general.systemLanguage"]),
    ("general", "options.general.detail", &["options.general.detailHelp"]),
    ("general", "options.general.appearance", &["options.general.appearanceAlso", "menu.theme", "theme.system", "theme.light", "theme.dark", "menu.density", "menu.densityComfortable", "menu.densityCompact"]),
    ("general", "options.general.window", &["options.general.closeAction", "options.general.closeToTray", "options.general.closeExits", "options.general.minimizeToTray", "options.general.minimizeToTrayHelp"]),
    ("browser", "options.general.clipboard", &["options.general.clipboardMonitor", "options.general.clipboardMonitorHelp", "options.clipboard.exclusions", "options.clipboard.exclusionsHelp", "options.clipboard.hosts", "options.clipboard.hostsHelp", "options.clipboard.extensions", "options.clipboard.extensionsHelp", "options.clipboard.patterns", "options.clipboard.patternsHelp"]),
    ("downloads", "options.downloads.folder", &["options.downloads.folderHelp", "options.downloads.folderChange", "options.downloads.categoryFolders", "options.downloads.categoryFoldersOn", "options.downloads.categoryFoldersOff", "options.downloads.duplicatesHelp"]),
    ("downloads", "options.downloads.power", &["options.downloads.keepAwake", "options.downloads.keepAwakeHelp", "options.downloads.wakeForSchedule", "options.downloads.wakeHelp"]),
    ("downloads", "options.downloads.windows", &["options.downloads.showProgress", "options.downloads.showProgressHelp", "options.downloads.showCompletion", "options.downloads.showCompletionHelp", "options.downloads.completionClose", "options.downloads.completionStay", "options.downloads.completionAutoBefore", "options.downloads.completionSeconds", "options.downloads.completionAutoAfter", "options.general.sound"]),
    ("connections", "options.atOnce.title", &["options.downloads.globalMaxHelp", "options.downloads.globalMax", "options.downloads.noGlobalMax", "options.downloads.simultaneous", "options.downloads.simultaneousHelp", "options.atOnce.nowNoCap", "options.atOnce.now", "options.atOnce.queues"]),
    ("privacy", "options.scan.title", &["options.scan.enabled", "options.scan.enabledHelp", "options.scan.extracted", "options.scan.scanner", "options.scan.none", "options.scan.extractedHelp", "options.scan.custom.title", "options.scan.custom.help", "options.scan.custom.name", "options.scan.custom.exe", "options.scan.custom.args", "options.scan.custom.clean", "options.scan.custom.threat", "options.scan.custom.timeout", "options.scan.custom.save", "options.scan.custom.remove"]),
    ("connections", "options.connections.speed", &["options.connections.speedHelp", "options.connections.speedLimit", "options.connections.speedAlso", "speed.unlimited", "speed.customValue", "options.connections.customLimit", "speed.customUnit", "options.connections.badLimit", "options.connections.uploadLimit", "options.connections.uploadHelp"]),
    ("connections", "options.connections.acceleration", &["options.connections.singleHelp", "options.connections.accelerationHelp", "options.connections.automatic", "options.connections.single", "options.connections.maxConnections", "options.connections.unusedSingle", "options.connections.maxConnectionsHelp", "options.connections.serverLimits", "options.connections.serverLimitsHelp", "options.connections.serverLimitsSave", "options.connections.http3", "options.connections.http3Help", "options.connections.http3Proxied"]),
    ("networks", "options.connections.networks", &["options.connections.networksHelp", "options.connections.networksSingle", "options.connections.noNetworks", "options.connections.useAdapter", "options.connections.metered", "options.connections.unmetered", "options.connections.lastAdapter", "options.connections.neverHelp", "options.connections.meteredPolicy", "options.connections.meteredHelp", "options.connections.meteredAsk", "options.connections.meteredNever", "options.connections.meteredAlways"]),
    ("connections", "options.connections.memory", &["options.connections.memoryHelp", "options.connections.memoryCount", "options.connections.forget"]),
    ("privacy", "options.connections.logins", &["options.connections.loginsHelp", "options.connections.loginsEmpty", "options.connections.loginRemove", "options.connections.loginSite", "options.connections.loginUser", "options.connections.loginPassword", "options.connections.loginSave"]),
    ("privacy", "options.connections.windowsSignIn", &["options.connections.windowsSignInHelp", "options.connections.windowsSignInIntranet", "options.connections.windowsSignInSites", "options.connections.windowsSignInSitesHelp", "options.connections.windowsSignInSave"]),
    ("connections", "options.connections.retry", &["options.connections.retryHelp", "options.connections.retryEnabled", "options.connections.retryAttempts", "options.connections.retryAttemptsHelp", "options.connections.retryTimes", "options.connections.retryIndefinite"]),
    ("proxy", "options.proxy.title", &["options.proxy.help", "options.proxy.none", "options.proxy.noneKeepsBypass", "options.proxy.system", "options.proxy.use", "options.proxy.systemHelp", "options.proxy.type", "options.proxy.httpsHelp", "options.proxy.host", "options.proxy.port", "options.proxy.user", "options.proxy.socks4User", "options.proxy.password", "options.proxy.passwordSaved", "options.proxy.passwordNone", "options.proxy.windowsSignIn", "options.proxy.windowsSignInHelp", "options.proxy.plainGet", "options.proxy.plainGetHelp", "options.proxy.bypass", "options.proxy.bypassHelp", "options.proxy.import", "options.proxy.testHint", "options.proxy.test", "options.proxy.clearPassword", "options.proxy.saveRestarts", "options.proxy.torrentsThrough", "options.proxy.torrentsDirect"]),
    ("browser", "browser.privacy", &["browser.private", "browser.privateHelp", "browser.accept", "browser.acceptHelp"]),
    ("browser", "browser.trusted", &["browser.trustedHelp", "browser.trustedEmpty", "browser.forget"]),
    // round 98 (O11): sections the pages show that the reference's index (optionsIndex.ts) leaves out, so a
    // search for "diagnostics", "IDM", "without asking" or "exit codes" found nothing: the sites that download
    // without asking, Diagnostics, the IDM list, the clipboard's exclusions and the custom scanner's form
    ("browser", "quick.title", &["quick.help", "quick.empty", "browser.forget"]),
    ("data", "diag.title", &["diag.help", "menu.exportDiagnostics"]),
    ("browser", "options.browser.setupTitle", &["options.browser.setupHelp", "options.browser.openCenter"]),
    ("categories", "options.categories.title", &["options.categories.help", "options.categories.helpOff", "options.categories.name", "options.categories.extensions", "options.categories.folder", "options.categories.removeTitle", "options.categories.removeBody", "options.categories.extensionsHelp", "options.categories.modeAuto", "options.categories.modeMain", "options.categories.modeCustom", "options.categories.subfolder", "options.categories.subfolderHelp", "options.categories.needName", "options.categories.needFolder", "options.categories.add"]),
    ("categories", "options.categories.bulk", &["options.categories.bulkHelp", "options.categories.allInMain", "options.categories.allInSubfolders"]),
    ("general", "options.advanced.layout", &["options.advanced.layoutHelp", "options.interface.columnsReset", "menu.resetColumns", "options.interface.toolbarReset", "options.interface.resetToolbar"]),
    ("media", "media.title", &["media.help", "media.ffmpegUses", "media.ytDlpUses", "media.accepted"]),
    ("media", "media.siteReader.title", &["media.siteReader.help", "media.siteReader.inUse", "media.siteReader.updated", "media.siteReader.installedWith", "media.siteReader.unavailable", "media.siteReader.check", "media.siteReader.rollBack"]),
    ("media", "media.folder", &["media.folderHelp", "media.noFolder", "media.clear", "media.check"]),
    ("torrents", "options.torrents.title", &["options.torrents.help", "options.torrents.after", "options.torrents.ratio", "options.torrents.ratioHelp", "options.torrents.minutes", "options.torrents.maxActive", "options.torrents.maxActiveHelp", "options.torrents.portForwarding", "options.torrents.portForwardingHelp", "options.torrents.listenPort", "options.torrents.listenPortHelp", "options.torrents.portReconnects", "options.torrents.listenPortRandom"]),
    ("torrents", "options.torrentNet.title", &["options.torrentNet.help", "options.torrentNet.connections", "options.torrentNet.connectionsHelp", "options.torrentNet.badCount", "options.torrentNet.slots", "options.torrentNet.slotsHelp", "options.torrentNet.encryption", "options.torrents.portReconnects", "options.torrentNet.ipFilter", "options.torrentNet.ipFilterHelp", "options.torrentNet.ipFilterOn", "options.torrentNet.ipFilterOff", "options.torrentNet.ipFilterLoad", "options.torrentNet.ipFilterRemove"]),
    ("torrents", "options.altSpeed.title", &["options.altSpeed.help", "options.altSpeed.switchOff", "options.altSpeed.switchOn", "options.altSpeed.mode", "options.altSpeed.modeHelp", "options.altSpeed.download", "options.altSpeed.upload", "options.altSpeed.schedule", "options.altSpeed.addWindow", "options.altSpeed.scheduleHelp", "options.altSpeed.needDays"]),
    ("torrents", "options.catTorrent.title", &["options.catTorrent.help", "options.categories.name", "options.catTorrent.download", "options.catTorrent.global", "options.catTorrent.upload", "options.catTorrent.after", "options.catTorrent.afterHelp", "options.torrents.ratio", "options.torrents.ratioHelp", "options.catTorrent.badRatio", "options.torrents.minutes", "options.catTorrent.badMinutes", "options.catTorrent.existing", "options.catTorrent.existingHelp"]),
    ("rules", "rules.title", &["rules.help", "rules.enabled", "rules.name", "rules.order", "rules.summary", "rules.none", "rules.shape", "rules.stops", "rules.removeTitle", "rules.add", "rules.match", "rules.matchAll", "rules.matchAny", "rules.when", "rules.condition", "rules.addCondition", "rules.then", "rules.action", "rules.addAction", "rules.stop", "rules.stopHelp"]),
    ("rules", "rules.tester", &["rules.testerHelp", "rules.testUrl", "rules.test", "rules.noneEnabled", "rules.matched", "rules.notMatched", "rules.stopped", "rules.act.set_folder", "rules.act.set_category", "rules.act.set_priority", "nav.tags", "rules.act.dont_start", "rules.conflicts"]),
    ("organization", "org.tags", &["org.tagsHelp", "org.color", "org.newTag"]),
    ("organization", "org.filters", &["org.filtersHelp", "org.noFilters", "org.addFilter", "org.filterName", "org.words", "org.domain", "nav.tags"]),
    ("providers", "providers.title", &["providers.help", "providers.on", "providers.name", "providers.serves", "providers.state", "providers.builtin", "providers.isolation", "providers.openFolder", "menu.refresh"]),
    ("data", "data.export", &["data.exportHelp", "data.exported", "data.exportButton", "data.importTitle", "data.importPlan", "data.importButton", "data.imported", "data.idmButton", "data.idmLoginsHelp"]),
    ("data", "data.backup", &["data.backupHelp", "data.withCredentials", "data.withCredentialsHelp", "data.backedUp", "data.backupButton", "data.restoreButton", "data.restoreTitle", "data.restorePlan", "data.restoreUnreadable", "data.restoreNewer", "data.restoreForeign", "data.restoreWithCredentials", "data.restoreNoCredentials", "data.restoreWhen", "data.restoreStaged", "data.restoreConfirm"]),
    ("data", "data.journal", &["data.journalHelp", "data.keepDays", "data.keepMb", "data.journalSize"]),
    ("mcp", "mcp.title", &["mcp.help", "mcp.enabled", "mcp.enabledHelp", "mcp.never"]),
    ("mcp", "mcp.may", &["mcp.add", "mcp.addHelp", "mcp.seeAll", "mcp.seeAllHelp", "mcp.manage", "mcp.limits"]),
    ("mcp", "mcp.folders", &["mcp.foldersHelp", "mcp.addFolder"]),
    ("mcp", "mcp.connect", &["mcp.connectHelp"]),
    ("mcp", "localApi.title", &["localApi.help", "localApi.enabled", "localApi.listening", "localApi.notListening", "localApi.pipe", "localApi.security", "localApi.where", "mcp.scriptsDelete", "mcp.scriptsDeleteHelp", "mcp.cliPath"]),
    ("quotas", "quota.title", &["quota.help", "quota.scope", "quota.period", "quota.used", "quota.resets", "quota.none", "quota.usedOf", "quota.spent", "quota.warning", "quota.action.warn", "quota.overridden", "quota.allowMore", "quota.removeTitle", "quota.add", "quota.scope.all", "quota.scope.queue", "quota.scope.adapter", "quota.scope.metered", "scheduler.queue", "quota.adapterName", "quota.resetDay", "quota.limit", "quota.unit", "quota.action", "quota.action.hold", "quota.warnAt", "quota.enabled"]),
    ("cloud", "cloud.services.title", &["cloud.help"]),
    ("cloud", "cloud.title", &["cloud.remove"]),
];

/// Controls a page shows only where they can work: Linux leaves these out.
pub mod shown {
    /// Windows sign-in (Negotiate/NTLM through SSPI), for a proxy and for sites.
    pub const WINDOWS_SIGN_IN: bool = cfg!(windows);
    /// Browser & Clipboard › Windows integration: registering for magnet links
    /// and `.torrent` files, and Windows' default apps. On Linux the package's
    /// desktop entry declares both.
    pub const WINDOWS_INTEGRATION: bool = cfg!(windows);
    /// The metered-network rule: Windows says which networks are metered.
    pub const METERED: bool = cfg!(windows);
}

/// A section the pages do not show on this system.
fn section_hidden(section: &str) -> bool {
    match section {
        "options.updates.title" => !crate::updater::offered(),
        "options.windows.title" => !shown::WINDOWS_INTEGRATION,
        "options.connections.windowsSignIn" => !shown::WINDOWS_SIGN_IN,
        _ => false,
    }
}

/// A control's message the pages do not show on this system.
fn key_hidden(key: &str) -> bool {
    match key {
        "options.proxy.windowsSignIn" | "options.proxy.windowsSignInHelp" => !shown::WINDOWS_SIGN_IN,
        "options.downloads.wakeForSchedule" | "options.downloads.wakeHelp" => !crate::automation::WAKE_TIMER,
        "options.notifications.update" => !crate::updater::offered(),
        "options.connections.meteredPolicy"
        | "options.connections.meteredHelp"
        | "options.connections.meteredAsk"
        | "options.connections.meteredNever"
        | "options.connections.meteredAlways"
        | "options.connections.metered"
        | "options.connections.unmetered" => !shown::METERED,
        _ => false,
    }
}

/// Other words for what a page holds, comma-separated in each language.
fn synonyms(page: &str) -> Option<&'static str> {
    Some(match page {
        "general" => "options.search.syn.general",
        "notifications" => "options.search.syn.notifications",
        "downloads" => "options.search.syn.downloads",
        "connections" => "options.search.syn.connections",
        "networks" => "options.search.syn.networks",
        "proxy" => "options.search.syn.proxy",
        "browser" => "options.search.syn.browser",
        "privacy" => "options.search.syn.privacy",
        _ => return None,
    })
}

#[derive(Clone, Debug)]
pub struct Hit {
    pub page: &'static str,
    /// The section's title, as shown.
    pub section: String,
    /// The matched control's label, when the match was a control rather than the section.
    pub label: Option<String>,
    pub score: u8,
}

/// Combining marks (`\p{M}`) as NFD leaves them: Latin, Greek and Cyrillic
/// accents, Arabic and Hebrew points, Indic and Thai vowel signs, kana voicing.
fn mark(c: char) -> bool {
    matches!(c as u32,
        0x0300..=0x036F | 0x0483..=0x0489 | 0x0591..=0x05BD | 0x05BF | 0x05C1..=0x05C2 | 0x05C4..=0x05C5 | 0x05C7
        | 0x0610..=0x061A | 0x064B..=0x065F | 0x0670 | 0x06D6..=0x06DC | 0x06DF..=0x06E4 | 0x06E7..=0x06E8 | 0x06EA..=0x06ED
        | 0x0900..=0x0903 | 0x093A..=0x093C | 0x093E..=0x094F | 0x0951..=0x0957 | 0x0962..=0x0963
        | 0x0E31 | 0x0E34..=0x0E3A | 0x0E47..=0x0E4E
        | 0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF | 0x20D0..=0x20FF | 0x3099..=0x309A | 0xFE20..=0xFE2F)
}

#[cfg(not(windows))]
fn nfd(s: &str) -> String {
    icu_normalizer::DecomposingNormalizerBorrowed::new_nfd().normalize(s).into_owned()
}

#[cfg(windows)]
fn nfd(s: &str) -> String {
    use windows_sys::Win32::Globalization::{NormalizeString, NormalizationD};
    let src: Vec<u16> = s.encode_utf16().collect();
    if src.is_empty() {
        return String::new();
    }
    // SAFETY: a measured call, then the conversion into a buffer of that size
    unsafe {
        let n = NormalizeString(NormalizationD, src.as_ptr(), src.len() as i32, std::ptr::null_mut(), 0);
        if n <= 0 {
            return s.to_string();
        }
        let mut out = vec![0u16; n as usize];
        let m = NormalizeString(NormalizationD, src.as_ptr(), src.len() as i32, out.as_mut_ptr(), n);
        if m <= 0 {
            return s.to_string();
        }
        String::from_utf16_lossy(&out[..m as usize])
    }
}

/// `fold`: case- and accent-insensitive, as a person types; a message's
/// `{placeholder}` counts as a space.
pub fn fold(s: &str) -> String {
    let mut out = String::new();
    let mut depth = 0;
    for c in nfd(s).chars() {
        match c {
            '{' => {
                depth += 1;
                if depth == 1 {
                    out.push(' ');
                }
            }
            '}' if depth > 0 => depth -= 1,
            _ if depth > 0 => {}
            c if mark(c) => {}
            c => out.extend(c.to_lowercase()),
        }
    }
    out
}

/// `{…}` taken out of a message shown as a label.
fn bare(s: &str) -> String {
    let mut out = String::new();
    let mut depth = 0;
    for c in s.chars() {
        match c {
            '{' => depth += 1,
            '}' if depth > 0 => depth -= 1,
            _ if depth > 0 => {}
            c => out.push(c),
        }
    }
    out.trim().to_string()
}

/// `searchSettings`: sections whose words hold every word of the query, best
/// first — a match in the section's title, then in a label, then anywhere in
/// its help or in the page's synonyms. A label that matched is named.
pub fn search(query: &str, t: &Lang) -> Vec<Hit> {
    let q = fold(query);
    let words: Vec<&str> = q.split_whitespace().collect();
    if words.is_empty() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for (page, section_key, keys) in INDEX {
        // what this system's pages do not show is not found (Linux: updates, Windows sign-in and integration)
        if section_hidden(section_key) {
            continue;
        }
        let section = t.s(section_key);
        let texts: Vec<String> = keys.iter().filter(|k| !key_hidden(k)).map(|k| t.s(k)).collect();
        let syn = synonyms(page).map(|k| t.s(k)).unwrap_or_default();
        let mut all = vec![section.clone()];
        all.extend(texts.iter().cloned());
        all.push(syn);
        let hay = fold(&all.join(" \u{1} "));
        if !words.iter().all(|w| hay.contains(w)) {
            continue;
        }
        let in_title = words.iter().all(|w| fold(&section).contains(w));
        // the shortest text holding the first word reads as the control's label
        let mut labels: Vec<&String> = texts.iter().filter(|x| x.chars().count() <= 60 && fold(x).contains(words[0])).collect();
        labels.sort_by_key(|x| x.encode_utf16().count());
        let label = if !in_title { labels.first().map(|l| bare(l)) } else { None };
        let score = if in_title { 3 } else if label.is_some() { 2 } else { 1 };
        hits.push(Hit { page, section, label, score });
    }
    // a stable sort, best first, as Array.prototype.sort is
    hits.sort_by(|a, b| b.score.cmp(&a.score));
    hits.truncate(24);
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folding_drops_accents_case_and_placeholders() {
        assert_eq!(fold("Téléchargements"), "telechargements");
        assert_eq!(fold("Wait {count} times"), "wait   times");
        assert_eq!(fold("ÇAĞRI"), "cagri");
    }

    #[test]
    fn a_search_finds_a_setting_by_its_words() {
        let t = Lang::new("en");
        let hits = search("proxy", &t);
        assert_eq!(hits[0].page, "proxy");
        assert_eq!(hits[0].score, 3);
        let hits = search("quiet", &t);
        assert!(hits.iter().any(|h| h.page == "notifications" && h.label.as_deref() == Some(t.s("options.notifications.quiet").as_str())));
        assert!(search("zzzzqq", &t).is_empty());
        assert!(search("   ", &t).is_empty());
    }

    /// Linux: what its pages leave out (the updater, Windows sign-in and
    /// integration, the wake timer, the metered rule) is not found; Windows
    /// finds all of it as before.
    #[test]
    fn what_this_system_does_not_show_is_not_found() {
        let t = Lang::new("en");
        let section_found = |key: &str| search(&t.s(key), &t).iter().any(|h| h.section == t.s(key));
        assert_eq!(section_found("options.updates.title"), crate::updater::offered());
        assert_eq!(section_found("options.windows.title"), shown::WINDOWS_INTEGRATION);
        assert_eq!(section_found("options.connections.windowsSignIn"), shown::WINDOWS_SIGN_IN);
        let label_found = |key: &str| search(&t.s(key), &t).iter().any(|h| h.label.as_deref() == Some(bare(&t.s(key)).as_str()));
        assert_eq!(label_found("options.downloads.wakeForSchedule"), crate::automation::WAKE_TIMER);
        assert_eq!(label_found("options.proxy.windowsSignIn"), shown::WINDOWS_SIGN_IN);
        assert_eq!(key_hidden("options.connections.meteredPolicy"), !shown::METERED);
        // what Linux keeps is still found there
        assert!(section_found("options.general.clipboard") && section_found("options.scan.title") && section_found("options.general.startup"));
    }

    /// Round 98 (O11): what the pages show is found: Diagnostics and the IDM list (Data and backup), the
    /// sites that download without asking and the clipboard's exclusions (Browser & Clipboard), the custom
    /// scanner's form (Privacy & Security). Each result names a section its page builds under that title.
    #[test]
    fn a_search_finds_diagnostics_the_idm_list_quick_sites_and_the_custom_scanner() {
        let t = Lang::new("en");
        let found = |q: &str, page: &str, section: &str| {
            let hits = search(q, &t);
            assert!(hits.iter().any(|h| h.page == page && h.section == t.s(section)), "{q}: {hits:?}");
        };
        found("diagnostics", "data", "diag.title");
        found("idm", "data", "data.export");
        found("without asking", "browser", "quick.title");
        found("exit codes", "privacy", "options.scan.title");
        found("antivirus", "privacy", "options.scan.title");
        found("link patterns", "browser", "options.general.clipboard");
        // every message the index names exists (a missing key reads as the key itself), in every language
        for &code in crate::i18n::SUPPORTED {
            let l = Lang::new(code);
            for (_, section, keys) in INDEX {
                for k in std::iter::once(section).chain(keys.iter()) {
                    assert_ne!(l.s(k), *k, "{code}: {k}");
                }
            }
        }
    }
}
