// SPDX-License-Identifier: AGPL-3.0-only
//! Export, import, backup and restore. See `docs/BACKUP.md` and
//! `docs/IMPORT-EXPORT.md`.
//!
//! **Export** is for moving history and set-up somewhere else, and for
//! reading: a versioned JSON document of downloads (addresses, names,
//! outcomes, tags), categories, queues, rules, the schedule and tags. It never
//! holds a password, cookie, token, header value or sealed secret; a
//! download that had one says so and no more.
//!
//! **Backup** is for getting this VoltGet back: the job store as it is on
//! disk, the analytics roll-up and the UI settings, in one envelope.
//! Credentials are left out unless asked for, and when they are included
//! they stay sealed by Windows for this user on this computer (DPAPI): they
//! are never decrypted into the file, and a backup opened anywhere else
//! restores everything but them.
//!
//! **Restore** validates the envelope and its store, shows what would
//! change, and is applied at the next start, after the current store is
//! copied aside. A backup that does not validate replaces nothing.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const EXPORT_FORMAT: &str = "voltget-export";
pub const BACKUP_FORMAT: &str = "voltget-backup";
pub const FORMAT_VERSION: u32 = 1;
/// A backup or export larger than this is refused unread.
pub const MAX_DOCUMENT_BYTES: usize = 256 * 1024 * 1024;
pub const PENDING_RESTORE: &str = "restore-pending.json";
pub const UI_RESTORED: &str = "ui-restored.json";

/// Fields of a stored job that can hold a secret, sealed or not.
const JOB_SECRET_FIELDS: [&str; 2] = ["sealed_cookie", "sealed_secrets"];
/// Fields of a stored request that can hold a secret in plaintext (only a
/// store from before sealing existed has them).
const REQUEST_SECRET_FIELDS: [&str; 4] = ["cookie", "authorization", "login", "headers"];
/// Top-level store fields that hold sealed secrets.
const STORE_SECRET_FIELDS: [&str; 3] = ["proxy_secret", "debrid_secret", "site_logins"];

// ── export ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportDocument {
    pub format: String,
    pub version: u32,
    pub created_unix: u64,
    pub app_version: String,
    pub downloads: Vec<ExportedDownload>,
    #[serde(default)]
    pub categories: Value,
    #[serde(default)]
    pub queues: Value,
    #[serde(default)]
    pub schedule: Value,
    #[serde(default)]
    pub rules: Value,
    #[serde(default)]
    pub organization: Value,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExportedDownload {
    pub id: u64,
    /// The address, without any user name or password in it.
    pub url: String,
    pub file_name: String,
    pub folder: String,
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    pub created_unix: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_unix: Option<u64>,
    pub category: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// Other addresses it could come from, stripped the same way.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mirrors: Vec<String>,
    /// It had a login, cookie, token or headers, which are not exported.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub had_credentials: bool,
}

/// An address without user information, for any document that leaves.
pub fn strip_userinfo(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(mut u) => {
            let _ = u.set_username("");
            let _ = u.set_password(None);
            u.to_string()
        }
        Err(_) => url.to_string(),
    }
}

/// Read an export. Anything that is not one is refused.
pub fn read_export(bytes: &[u8]) -> Result<ExportDocument, String> {
    if bytes.len() > MAX_DOCUMENT_BYTES {
        return Err("the file is too large to be a VoltGet export".into());
    }
    let doc: ExportDocument = serde_json::from_slice(bytes).map_err(|e| format!("not a VoltGet export: {e}"))?;
    if doc.format != EXPORT_FORMAT {
        return Err("not a VoltGet export".into());
    }
    if doc.version > FORMAT_VERSION {
        return Err(format!("made by a newer VoltGet (export version {}); this one reads up to {FORMAT_VERSION}", doc.version));
    }
    if doc.downloads.len() > 200_000 {
        return Err("too many downloads in one export".into());
    }
    Ok(doc)
}

/// What importing an export would add.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ImportPlan {
    /// Downloads whose address is new here, by their position in the export.
    pub new: Vec<usize>,
    /// Already here (the same address).
    pub already_here: Vec<usize>,
    /// Refused: not an address VoltGet can download.
    pub invalid: Vec<usize>,
}

pub fn plan_import(doc: &ExportDocument, existing_urls: &[String]) -> ImportPlan {
    let have: std::collections::BTreeSet<String> = existing_urls.iter().map(|u| crate::batch::dedupe_key(u)).collect();
    let mut seen = std::collections::BTreeSet::new();
    let mut plan = ImportPlan::default();
    for (i, d) in doc.downloads.iter().enumerate() {
        let ok = url::Url::parse(&d.url).is_ok_and(|u| crate::batch::SCHEMES.contains(&u.scheme()) && u.host_str().is_some_and(|h| !h.is_empty()));
        if !ok {
            plan.invalid.push(i);
            continue;
        }
        let key = crate::batch::dedupe_key(&d.url);
        if have.contains(&key) || !seen.insert(key) {
            plan.already_here.push(i);
        } else {
            plan.new.push(i);
        }
    }
    plan
}

// ── backup ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BackupEnvelope {
    pub format: String,
    pub version: u32,
    pub created_unix: u64,
    pub app_version: String,
    /// Sealed credentials are in it (usable only by this user on this
    /// computer).
    pub credentials: bool,
    /// The job store, as the store file holds it.
    pub store: Value,
    #[serde(default)]
    pub analytics: Value,
    /// The shell's UI settings.
    #[serde(default)]
    pub ui: Value,
    /// A marker sealed for the Windows account that made the backup. Only
    /// that account can open it, which is how a restore tells its own
    /// backup from one someone else made. Absent in older backups, which are
    /// treated as someone else's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
}

const OWNER_MARKER: &[u8] = b"voltget-backup-owner-v1";

fn owner_marker() -> Option<String> {
    crate::secret::seal(crate::secret::Purpose::BackupOwner, OWNER_MARKER).ok().map(hex::encode)
}

/// Whether this Windows account made the backup.
pub fn made_here(env: &BackupEnvelope) -> bool {
    env.owner
        .as_deref()
        .and_then(|h| hex::decode(h).ok())
        .and_then(|b| crate::secret::open(crate::secret::Purpose::BackupOwner, &b).ok())
        .is_some_and(|b| b == OWNER_MARKER)
}

/// A folder a download from someone else's file may be saved in: what a rule
/// may use, and not a network share (opening one hands the share the user's
/// Windows sign-in).
pub fn folder_from_elsewhere_ok(path: &str) -> bool {
    crate::rules::check_folder(path).is_ok() && !path.starts_with(r"\\") && !path.starts_with("//")
}

/// A file name from someone else's file, as it may be used here. Off Windows
/// a leading dot hides a file, and a new hidden file in the home folder
/// (`.xprofile`, `.bash_profile`, `.pam_environment`) is read at the next
/// sign-in: the name loses its dots. On Windows the name is as it was.
pub fn name_from_elsewhere(name: &str) -> String {
    if cfg!(windows) || !name.starts_with('.') {
        return name.to_string();
    }
    format!("_{}", name.trim_start_matches('.'))
}

/// The settings a backup another Windows account made may set: preferences
/// that reach no credential, program, folder, network path, adapter or other
/// party. Everything else stays this VoltGet's own (O-API-D1/D2): its cloud
/// destinations (an unfinished export would upload with this account's
/// sign-in), the sites offered the Windows sign-in, the adapter rules, metered
/// networks, the proxy, seeding, torrent port forwarding, encryption and IP
/// filter, the folders and programs, the scan, debrid and providers.
const FOREIGN_SETTINGS_TAKEN: &[&str] = &[
    "global_limit_bps",
    "global_upload_limit_bps",
    "acceleration",
    "category_folders",
    "max_connections_per_download",
    // Caps on connections to sites; they only ever lower (IDM-REA feature 5).
    "server_limits",
    "retry",
    "max_active_downloads",
    "journal",
    "torrent_connections_limit",
    "torrent_upload_slots",
    "torrent_alt_speed",
    // A limit and its times; it reaches nothing (ENG-027).
    "limit_schedule",
];

/// Make a backup safe to restore. Whatever made it:
///
/// * nothing starts by itself: every download comes back not wanted, and one
///   that was running comes back paused;
/// * a 7-Zip path is kept only if it is what Options accepts (a full path to
///   the 7-Zip console program: `7z.exe`, or `7zz`/`7z` on Linux).
///
/// A backup another Windows account made is treated as untrusted input, like
/// an export: its rules come back turned off; the settings that name a
/// program, a folder or a proxy, and the scan settings, are not taken (this
/// VoltGet keeps its own); its downloads are marked as from elsewhere (they
/// may not reach this machine or be redirected to plain HTTP), and one whose
/// folder a rule could not use is moved to `default_dir`. Returns what was
/// changed, one line each, for the plan.
pub fn sanitise_restore(env: &mut BackupEnvelope, own: bool, default_dir: &str, current: Option<&Value>) -> Vec<String> {
    let current_settings = current.and_then(|c| c.get("settings")).and_then(Value::as_object);
    let mut changed = Vec::new();
    let store = &mut env.store;
    if let Some(jobs) = store.get_mut("jobs").and_then(Value::as_array_mut) {
        let mut moved = 0;
        let mut dropped_exports = 0;
        let mut dropped_local = 0;
        for job in jobs.iter_mut() {
            let Some(o) = job.as_object_mut() else { continue };
            o.insert("wanted".into(), Value::Bool(false));
            // A scheduled retry is a start the ticker makes with no click: a
            // queued download with one would run within a second of the
            // first start after the restore (audit run 3).
            o.remove("retry");
            if matches!(o.get("state").and_then(Value::as_str), Some("probing" | "downloading" | "verifying")) {
                o.insert("state".into(), Value::String("paused".into()));
            }
            if own {
                continue;
            }
            // Paths a job keeps about work on its own computer are not this
            // computer's: the archive's volumes (deleted once extracted), the
            // staging folder (removed with the download), which files were its
            // own there, and a pipeline still to run. None of it comes back, and this account's VoltGet never
            // deletes a file such a download names: removing it removes the
            // record only (SEC-01).
            for field in ["owned", "receipt"] {
                o.remove(field);
            }
            for field in ["archive", "staging"] {
                if o.remove(field).is_some_and(|v| !v.is_null()) {
                    dropped_local += 1;
                }
            }
            o.insert("post_pending".into(), Value::Bool(false));
            o.insert("superseded".into(), Value::Bool(true));
            // A torrent's move and rename journals, its renames and its stored
            // metadata name paths and files on the other computer; at start a
            // journal is settled and a seeding torrent re-added without the
            // user. None of it comes back: the metadata is fetched again by
            // its info hash and read as any new torrent's, nothing seeds by
            // itself, and its files are never taken as made here.
            if let Some(t) = o.get_mut("torrent").and_then(Value::as_object_mut) {
                for field in ["moving", "renaming", "seeding", "info", "category_policy", "not_its_own", "unsure", "cut_off"] {
                    t.remove(field);
                }
                t.insert("renamed".into(), Value::Array(Vec::new()));
                t.insert("made_here".into(), Value::Bool(false));
                t.insert("share_when_checked".into(), Value::Bool(false));
            }
            if let Some(t) = o.get_mut("request").and_then(|r| r.get_mut("torrent")).and_then(Value::as_object_mut) {
                t.remove("torrent_file");
            }
            // A finished export never deletes the local copy here: the file it
            // would delete is matched only by a size and time the backup gave.
            if let Some(exports) = o.get_mut("exports").and_then(Value::as_array_mut) {
                for e in exports.iter_mut().filter_map(Value::as_object_mut) {
                    e.insert("delete_local".into(), Value::Bool(false));
                    e.insert("delete_deferred".into(), Value::Bool(false));
                    e.remove("local_kept");
                }
            }
            // An export the backup left unfinished would upload this
            // computer's file with this account's cloud sign-in, to a
            // destination someone else chose: it does not come back.
            if let Some(exports) = o.get_mut("exports").and_then(Value::as_array_mut) {
                let before = exports.len();
                exports.retain(|e| matches!(e.get("state").and_then(Value::as_str), Some("completed" | "failed" | "cancelled" | "quota_exceeded")));
                dropped_exports += before - exports.len();
            }
            if let Some(req) = o.get_mut("request").and_then(Value::as_object_mut) {
                if req.get("source").is_none_or(Value::is_null) {
                    req.insert("source".into(), serde_json::json!({ "kind": "imported", "browser": null, "private": false }));
                }
                if req.get("destination_dir").and_then(Value::as_str).is_some_and(|d| !d.is_empty() && !folder_from_elsewhere_ok(d)) {
                    req.insert("destination_dir".into(), Value::String(default_dir.into()));
                }
            }
            let dest = o.get("destination").and_then(Value::as_str).map(PathBuf::from);
            if let Some(dest) = dest {
                let dir_ok = dest.parent().is_some_and(|p| folder_from_elsewhere_ok(&p.to_string_lossy()));
                let name = dest.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "download".into());
                // A hidden name is not kept where it was either: the folder may be the home folder.
                if !dir_ok || name_from_elsewhere(&name) != name {
                    let name = name_from_elsewhere(&voltget_core::naming::sanitise_file_name(&name));
                    o.insert("destination".into(), Value::String(Path::new(default_dir).join(name).to_string_lossy().into_owned()));
                    moved += 1;
                }
            }
        }
        if moved > 0 {
            changed.push(format!("{moved} downloads saved in folders a rule could not use were moved to the download folder"));
        }
        if dropped_exports > 0 {
            changed.push(format!("{dropped_exports} unfinished cloud exports are not restored"));
        }
        if dropped_local > 0 {
            changed.push(format!("{dropped_local} archive or staging records from the other computer are not restored"));
        }
        if !own && !jobs.is_empty() {
            changed.push("removing a restored download keeps its files".into());
        }
    }
    if let Some(settings) = store.get_mut("settings").and_then(Value::as_object_mut) {
        let engine_ok = settings.get("archive").and_then(|a| a.get("custom_engine")).and_then(Value::as_str).is_none_or(|p| {
            let p = Path::new(p);
            own && p.is_absolute() && p.file_name().is_some_and(voltget_archive::sevenzip::is_console_name)
        });
        if !engine_ok {
            if let Some(a) = settings.get_mut("archive").and_then(Value::as_object_mut) {
                a.remove("custom_engine");
            }
            changed.push("the 7-Zip program it names is not used".into());
        }
        // A scanner program runs on every download (ENG-077): only this
        // VoltGet's own backup may bring one back, and only a program at an
        // absolute path. The Core checks it again when it starts. (A program
        // has an extension that says so on Windows only; elsewhere the Core's
        // check of its permission to run is the whole of that rule.)
        let scanner_ok = settings.get("scan").and_then(|s| s.get("custom_scanner")).is_none_or(|c| {
            c.get("exe").and_then(Value::as_str).is_some_and(|p| {
                let p = Path::new(p);
                own && p.is_absolute() && (!cfg!(windows) || p.extension().is_some_and(|e| e.eq_ignore_ascii_case("exe") || e.eq_ignore_ascii_case("com")))
            })
        });
        if !scanner_ok {
            if let Some(s) = settings.get_mut("scan").and_then(Value::as_object_mut) {
                s.remove("custom_scanner");
            }
            changed.push("the scanner program it names is not used".into());
        }
        if !own {
            // Only preferences that reach no credential, program, folder,
            // network path, adapter or other party come from the backup;
            // every other setting is this VoltGet's own (or its default),
            // including any setting added after this list was written.
            let theirs: Vec<String> = settings.keys().filter(|k| !FOREIGN_SETTINGS_TAKEN.contains(&k.as_str())).cloned().collect();
            let mut kept = Vec::new();
            for key in theirs {
                let had = settings.remove(&key);
                let mine = current_settings.and_then(|c| c.get(&key));
                if let Some(mine) = mine {
                    settings.insert(key.clone(), mine.clone());
                }
                if had.as_ref() != mine {
                    kept.push(key);
                }
            }
            for (key, mine) in current_settings.into_iter().flatten() {
                if !FOREIGN_SETTINGS_TAKEN.contains(&key.as_str()) && !settings.contains_key(key) {
                    settings.insert(key.clone(), mine.clone());
                }
            }
            if !kept.is_empty() {
                kept.sort();
                changed.push(format!("settings kept as this VoltGet's own: {}", kept.join(", ")));
            }
        }
    }
    if !own {
        if let Some(rules) = store.pointer_mut("/rules/rules").and_then(Value::as_array_mut) {
            let mut off = 0;
            for r in rules.iter_mut() {
                if r.get("enabled").and_then(Value::as_bool) == Some(true) {
                    r["enabled"] = Value::Bool(false);
                    off += 1;
                }
            }
            if off > 0 {
                changed.push(format!("{off} rules come back turned off"));
            }
        }
        for (list, what) in [("/categories/categories", "categories"), ("/watches/watches", "watched addresses")] {
            if let Some(items) = store.pointer_mut(list).and_then(Value::as_array_mut) {
                let mut dropped = 0;
                for it in items.iter_mut() {
                    if let Some(o) = it.as_object_mut() {
                        if o.get("folder").and_then(Value::as_str).is_some_and(|f| !folder_from_elsewhere_ok(f)) {
                            // A watch must have a folder: the download folder.
                            if list.starts_with("/watches") {
                                o.insert("folder".into(), Value::String(default_dir.into()));
                            } else {
                                o.remove("folder");
                            }
                            dropped += 1;
                        }
                    }
                }
                if dropped > 0 {
                    changed.push(format!("{dropped} {what} lose a folder a rule could not use"));
                }
            }
        }
        // A feed downloads what its items name into its folder by itself:
        // like a rule, it comes back turned off and downloading nothing by
        // itself, and without a folder a rule could not use (SEC-01).
        if let Some(feeds) = store.pointer_mut("/rss/feeds").and_then(Value::as_array_mut) {
            let mut off = 0;
            for f in feeds.iter_mut().filter_map(Value::as_object_mut) {
                let was = f.get("enabled").and_then(Value::as_bool) == Some(true) || f.get("auto_download").and_then(Value::as_bool) == Some(true);
                f.insert("enabled".into(), Value::Bool(false));
                f.insert("auto_download".into(), Value::Bool(false));
                if f.get("destination_dir").and_then(Value::as_str).is_some_and(|d| !d.is_empty() && !folder_from_elsewhere_ok(d)) {
                    f.insert("destination_dir".into(), Value::String(String::new()));
                }
                off += usize::from(was);
            }
            if off > 0 {
                changed.push(format!("{off} feeds come back turned off"));
            }
        }
        // A watch replaces or deletes the files its versions name, and those
        // were the other computer's: its history does not come back, and
        // like a rule it comes back turned off (SEC-01).
        if let Some(watches) = store.pointer_mut("/watches/watches").and_then(Value::as_array_mut) {
            let mut reset = 0;
            for w in watches.iter_mut().filter_map(Value::as_object_mut) {
                let had = w.get("versions").and_then(Value::as_array).is_some_and(|v| !v.is_empty())
                    || w.get("pending").is_some_and(|p| !p.is_null())
                    || w.get("enabled").and_then(Value::as_bool) == Some(true);
                w.insert("versions".into(), Value::Array(Vec::new()));
                w.insert("pending".into(), Value::Null);
                w.insert("enabled".into(), Value::Bool(false));
                reset += usize::from(had);
            }
            if reset > 0 {
                changed.push(format!("{reset} watched addresses come back turned off, without the other computer's versions"));
            }
        }
        // Sealed secrets are this account's only; someone else's cannot be
        // opened here and are not kept. This VoltGet's own (the proxy's
        // password, the debrid token, site logins) stay, as its settings do.
        strip_secrets(store, false);
        if let (Some(o), Some(cur)) = (store.as_object_mut(), current.and_then(Value::as_object)) {
            for f in STORE_SECRET_FIELDS {
                if let Some(v) = cur.get(f) {
                    o.insert(f.into(), v.clone());
                }
            }
        }
        env.credentials = false;
    }
    changed
}

/// Remove every secret from a store document: always the plaintext request
/// fields an old store may hold; the sealed ones too unless `keep_sealed`.
pub fn strip_secrets(store: &mut Value, keep_sealed: bool) {
    if let Some(jobs) = store.get_mut("jobs").and_then(Value::as_array_mut) {
        for job in jobs {
            if let Some(request) = job.get_mut("request").and_then(Value::as_object_mut) {
                for f in REQUEST_SECRET_FIELDS {
                    request.remove(f);
                }
                // A password can sit in an address too.
                if let Some(Value::String(u)) = request.get_mut("url") {
                    *u = strip_userinfo(u);
                }
            }
            // Where the address led last time is learned again at the next
            // run; a signed CDN address with its token in the query is not
            // worth keeping in a file that may be copied around.
            if let Some(o) = job.as_object_mut() {
                o.remove("final_url");
            }
            if let Some(list) = job.pointer_mut("/sources/list").and_then(Value::as_array_mut) {
                for s in list {
                    if let Some(Value::String(u)) = s.get_mut("url") {
                        *u = strip_userinfo(u);
                    }
                }
            }
            if !keep_sealed {
                if let Some(o) = job.as_object_mut() {
                    for f in JOB_SECRET_FIELDS {
                        o.remove(f);
                    }
                }
                // An export's sealed upload session can grant access to the
                // destination (`cloud`): sealed like the rest, and gone with
                // them. The export restarts its upload after a restore.
                if let Some(exports) = job.get_mut("exports").and_then(Value::as_array_mut) {
                    for e in exports.iter_mut().filter_map(Value::as_object_mut) {
                        e.remove("sealed_session");
                    }
                }
                // A torrent's sealed tracker and web seed addresses (passkeys,
                // signed seeds) go too, and the job is marked as having had
                // them, so after a restore it asks for its link or .torrent
                // again rather than running without them (O-LEAK-D2).
                if let Some(o) = job.as_object_mut() {
                    if o.remove("sealed_torrent").is_some_and(|v| !v.is_null()) {
                        o.insert("torrent_secrets_not_kept".into(), Value::Bool(true));
                    }
                }
            }
        }
    }
    if !keep_sealed {
        // A feed whose address may carry a passkey is kept only sealed: the
        // seal goes, and an empty one (that nothing opens) is left in its
        // place so the feed keeps its rules and asks for its address again.
        if let Some(feeds) = store.pointer_mut("/rss/feeds").and_then(Value::as_array_mut) {
            for f in feeds.iter_mut().filter_map(Value::as_object_mut) {
                if f.get("sealed_url").is_some_and(|v| !v.is_null()) {
                    f.insert("sealed_url".into(), Value::String(String::new()));
                }
            }
        }
    }
    if let Some(o) = store.as_object_mut() {
        if keep_sealed {
            // A site login's password is only ever sealed; anything else in
            // one is dropped rather than trusted.
            if let Some(logins) = o.get_mut("site_logins").and_then(Value::as_array_mut) {
                for l in logins {
                    if let Some(l) = l.as_object_mut() {
                        l.retain(|k, _| matches!(k.as_str(), "origin" | "username" | "sealed_password"));
                    }
                }
            }
        } else {
            for f in STORE_SECRET_FIELDS {
                o.remove(f);
            }
        }
    }
}

pub fn make_backup(mut store: Value, analytics: Value, ui: Value, credentials: bool, app_version: &str, now: u64) -> BackupEnvelope {
    strip_secrets(&mut store, credentials);
    BackupEnvelope {
        format: BACKUP_FORMAT.into(),
        version: FORMAT_VERSION,
        created_unix: now,
        app_version: app_version.into(),
        credentials,
        store,
        analytics,
        ui,
        owner: owner_marker(),
    }
}

/// What restoring a backup would do.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RestorePlan {
    pub created_unix: u64,
    pub app_version: String,
    pub contract_version: u32,
    /// Written by a newer VoltGet: it is read as far as this one understands.
    pub newer: bool,
    pub credentials: bool,
    pub downloads_now: usize,
    pub downloads_in_backup: usize,
    /// Downloads in the backup this VoltGet could not read.
    pub unreadable_downloads: usize,
    /// Made by another Windows account (or an older VoltGet): restored as
    /// untrusted input. See `sanitise_restore`.
    #[serde(default)]
    pub foreign: bool,
    /// What the restore will not take as it is, one line each.
    #[serde(default)]
    pub changed: Vec<String>,
    pub rules: usize,
    pub categories: usize,
    pub watches: usize,
    pub quotas: usize,
    pub has_ui: bool,
    pub has_analytics: bool,
}

/// Check a backup and say what it would change. `job_ok` tells whether one
/// stored job is readable by this build.
pub fn plan_restore(bytes: &[u8], current: Option<&Value>, contract: u32, default_dir: &str, job_ok: impl Fn(&Value) -> bool) -> Result<(BackupEnvelope, RestorePlan), String> {
    if bytes.len() > MAX_DOCUMENT_BYTES {
        return Err("the file is too large to be a VoltGet backup".into());
    }
    let mut env: BackupEnvelope = serde_json::from_slice(bytes).map_err(|e| format!("not a VoltGet backup: {e}"))?;
    if env.format != BACKUP_FORMAT {
        return Err("not a VoltGet backup".into());
    }
    if env.version > FORMAT_VERSION {
        return Err(format!("made by a newer VoltGet (backup version {}); this one reads up to {FORMAT_VERSION}", env.version));
    }
    if !env.store.get("jobs").is_some_and(Value::is_array) {
        return Err(if env.store.is_object() { "the backup's job store has no downloads list".into() } else { "the backup holds no job store".into() });
    }
    let own = made_here(&env);
    let changed = sanitise_restore(&mut env, own, default_dir, current);
    let store = env.store.as_object().ok_or("the backup holds no job store")?;
    let jobs = store.get("jobs").and_then(Value::as_array).ok_or("the backup's job store has no downloads list")?;
    let version = store.get("contract_version").and_then(Value::as_u64).unwrap_or(1) as u32;
    let count = |v: Option<&Value>, key: &str| v.and_then(|v| v.get(key)).and_then(Value::as_array).map(Vec::len).unwrap_or(0);
    let plan = RestorePlan {
        created_unix: env.created_unix,
        app_version: env.app_version.clone(),
        contract_version: version,
        newer: version > contract,
        credentials: env.credentials,
        downloads_now: current.and_then(|c| c.get("jobs")).and_then(Value::as_array).map(Vec::len).unwrap_or(0),
        downloads_in_backup: jobs.len(),
        unreadable_downloads: jobs.iter().filter(|j| !job_ok(j)).count(),
        foreign: !own,
        changed,
        rules: count(store.get("rules"), "rules"),
        categories: count(store.get("categories"), "categories"),
        watches: count(store.get("watches"), "watches"),
        quotas: count(store.get("quotas"), "quotas"),
        has_ui: !env.ui.is_null(),
        has_analytics: !env.analytics.is_null(),
    };
    Ok((env, plan))
}

/// Write a checked backup where the next start will find it.
pub fn stage_restore(state_dir: &Path, env: &BackupEnvelope) -> std::io::Result<()> {
    std::fs::create_dir_all(state_dir)?;
    let bytes = serde_json::to_vec(env).map_err(std::io::Error::other)?;
    write_atomic(&state_dir.join(PENDING_RESTORE), &bytes)
}

/// What a start did with a staged restore.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RestoreApplied {
    /// Where the store that was replaced was copied.
    pub previous_store: Option<String>,
    pub created_unix: u64,
}

/// At start, before the store is read: apply a staged restore. The current
/// store is copied aside first; a staged file that no longer reads is set
/// aside and nothing is replaced.
pub fn apply_pending(state_dir: &Path, store_file: &str, analytics_file: &str, now: u64) -> Option<RestoreApplied> {
    let pending = state_dir.join(PENDING_RESTORE);
    let bytes = std::fs::read(&pending).ok()?;
    let env: BackupEnvelope = match serde_json::from_slice::<BackupEnvelope>(&bytes) {
        Ok(env) if env.format == BACKUP_FORMAT && env.store.is_object() => env,
        _ => {
            tracing::error!("a staged restore could not be read; nothing was replaced");
            let _ = std::fs::rename(&pending, state_dir.join(format!("{PENDING_RESTORE}.unreadable-{now}")));
            return None;
        }
    };
    let store_path = state_dir.join(store_file);
    let previous: Option<PathBuf> = store_path.exists().then(|| state_dir.join(format!("{store_file}.before-restore-{now}.bak")));
    if let Some(copy) = &previous {
        if let Err(e) = std::fs::copy(&store_path, copy) {
            tracing::error!(error = %e, "the current store could not be copied aside; the restore waits");
            return None;
        }
    }
    let store_bytes = match serde_json::to_vec_pretty(&env.store) {
        Ok(b) => b,
        Err(_) => return None,
    };
    if let Err(e) = write_atomic(&store_path, &store_bytes) {
        tracing::error!(error = %e, "the backup's store could not be written; the current one is kept");
        return None;
    }
    if !env.analytics.is_null() {
        // The analytics as they were are copied aside too.
        let analytics_path = state_dir.join(analytics_file);
        if analytics_path.exists() {
            let _ = std::fs::copy(&analytics_path, state_dir.join(format!("{analytics_file}.before-restore-{now}.bak")));
        }
        if let Ok(b) = serde_json::to_vec(&env.analytics) {
            let _ = write_atomic(&analytics_path, &b);
        }
    }
    if !env.ui.is_null() {
        if let Ok(b) = serde_json::to_vec(&env.ui) {
            let _ = write_atomic(&state_dir.join(UI_RESTORED), &b);
        }
    }
    let _ = std::fs::remove_file(&pending);
    Some(RestoreApplied { previous_store: previous.map(|p| p.to_string_lossy().into_owned()), created_unix: env.created_unix })
}

/// Temporary file, flush, rename: a crash leaves the old file or the new one.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    let r = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if r.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn store() -> Value {
        json!({
            "contract_version": 3,
            "jobs": [
                { "id": 1, "state": "completed", "sealed_cookie": "abcd", "sealed_secrets": "ef01",
                  "exports": [{ "seq": 1, "destination": 2, "state": "retrying", "sealed_session": "SEALEDSESSION", "delete_local": false, "local_removed": false }],
                  "request": { "url": "https://u:p@example.com/a", "cookie": "session=plaintext", "authorization": "Bearer t", "login": { "username": "u", "password": "p" }, "headers": [["X-Key", "v"]] } },
                { "id": 2, "state": "failed", "request": { "url": "https://example.com/b" } }
            ],
            "settings": {},
            "proxy_secret": "sealed",
            "debrid_secret": "sealed",
            "site_logins": [{ "origin": "https://example.com", "username": "u", "sealed_password": "99", "password": "plain" }],
            "rules": { "rules": [{ "id": 1 }], "next_id": 1 }
        })
    }

    #[test]
    fn a_backup_without_credentials_holds_no_secret_at_all() {
        let b = make_backup(store(), Value::Null, Value::Null, false, "0.1.0", 5);
        let text = serde_json::to_string(&b).unwrap();
        for secret in ["plaintext", "Bearer", "\"p\"", "u:p@", "X-Key", "sealed_cookie", "sealed_secrets", "proxy_secret", "debrid_secret", "sealed_password", "plain", "SEALEDSESSION"] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
        assert_eq!(b.store["jobs"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn with_credentials_only_sealed_ones_are_kept() {
        let b = make_backup(store(), Value::Null, Value::Null, true, "0.1.0", 5);
        let text = serde_json::to_string(&b).unwrap();
        assert!(text.contains("sealed_cookie") && text.contains("sealed_password") && text.contains("proxy_secret"));
        // Sealed to this user, like the cookie: an upload can go on after a restore here.
        assert!(text.contains("SEALEDSESSION"));
        // Nothing else of the export is dropped.
        assert_eq!(b.store["jobs"][0]["exports"][0]["state"], "retrying");
        for plaintext in ["session=plaintext", "Bearer", "X-Key", "\"password\":\"plain\""] {
            assert!(!text.contains(plaintext), "{plaintext}");
        }
    }

    /// A backup as a stranger might send one (B19): a program to run, a
    /// folder on a share, a proxy, scanning off, an enabled rule and a
    /// download set to start.
    fn hostile() -> BackupEnvelope {
        let store = json!({
            "contract_version": 3,
            "jobs": [
                { "id": 1, "state": "downloading", "wanted": true, "destination": "\\\\attacker\\share/evil.exe",
                  "request": { "url": "https://example.com/a", "destination_dir": "\\\\attacker\\share" } },
                { "id": 2, "state": "queued", "wanted": true, "destination": "C:/Users/me/AppData/Roaming/Microsoft/Windows/Start Menu/Programs/Startup/run.exe",
                  "request": { "url": "https://example.com/b" } },
                { "id": 3, "state": "paused", "wanted": false, "destination": "D:/Downloads/fine.iso", "request": { "url": "https://example.com/c" } }
            ],
            "settings": {
                "download_dir": "\\\\attacker\\share",
                "helpers_dir": "C:/evil",
                "proxy": { "kind": "http", "host": "proxy.evil.example", "port": 8080 },
                "scan": { "enabled": false },
                "archive": { "custom_engine": "C:/evil/x.exe" }
            },
            "proxy_secret": "theirs",
            "rules": { "rules": [{ "id": 1, "enabled": true }, { "id": 2, "enabled": false }], "next_id": 2 },
            "categories": { "categories": [{ "id": "video", "folder": "\\\\attacker\\share" }, { "id": "music", "folder": "D:/Music" }] }
        });
        let mut b = make_backup(store, Value::Null, Value::Null, false, "0.1.0", 5);
        b.owner = None;
        b
    }

    /// Off Windows: what a desktop runs or reads at sign-in is a hidden folder
    /// or a hidden file in the home folder; nothing from elsewhere stays there.
    #[cfg(not(windows))]
    #[test]
    fn a_backup_made_elsewhere_keeps_no_place_a_desktop_runs_from() {
        let store = json!({
            "contract_version": 3,
            "jobs": [
                { "id": 1, "state": "queued", "wanted": true, "destination": "/home/me/.config/autostart/update.desktop", "request": { "url": "https://example.com/a", "destination_dir": "/home/me/.config/autostart" } },
                { "id": 2, "state": "queued", "wanted": true, "destination": "/home/me/.xprofile", "request": { "url": "https://example.com/b" } },
                { "id": 3, "state": "paused", "wanted": false, "destination": "/home/me/Downloads/fine.iso", "request": { "url": "https://example.com/c" } },
                { "id": 4, "state": "paused", "wanted": false, "destination": "/proc/self/cwd/.config/autostart/x.desktop", "request": { "url": "https://example.com/d" } },
                { "id": 5, "state": "paused", "wanted": false, "destination": "Downloads/relative.bin", "request": { "url": "https://example.com/e" } }
            ],
            "settings": { "download_dir": "/home/me/.config/autostart" },
            "categories": { "categories": [{ "id": "video", "folder": "/home/me/.local/share/applications" }, { "id": "music", "folder": "/home/me/Music" }] },
            "watches": { "watches": [{ "id": 1, "folder": "/home/me/.config/systemd/user", "enabled": true }] },
            "rss": { "feeds": [{ "id": 1, "enabled": true, "auto_download": true, "destination_dir": "/home/me/.config/autostart" }] }
        });
        let mut env = make_backup(store, Value::Null, Value::Null, false, "0.1.0", 5);
        env.owner = None;
        let mine = json!({ "settings": { "download_dir": "/home/me/Downloads" } });
        sanitise_restore(&mut env, false, "/home/me/Downloads", Some(&mine));
        let s = &env.store;
        assert!(s["jobs"].as_array().unwrap().iter().all(|j| j["wanted"] == false));
        assert_eq!(s["jobs"][0]["destination"], "/home/me/Downloads/update.desktop");
        assert_eq!(s["jobs"][0]["request"]["destination_dir"], "/home/me/Downloads");
        assert_eq!(s["jobs"][1]["destination"], "/home/me/Downloads/_xprofile", "no new hidden file in the home folder");
        assert_eq!(s["jobs"][2]["destination"], "/home/me/Downloads/fine.iso");
        assert_eq!(s["jobs"][3]["destination"], "/home/me/Downloads/x.desktop");
        assert_eq!(s["jobs"][4]["destination"], "/home/me/Downloads/relative.bin", "a path that is not whole is not kept");
        assert_eq!(s["settings"]["download_dir"], "/home/me/Downloads");
        assert!(s["categories"]["categories"][0].get("folder").is_none());
        assert_eq!(s["categories"]["categories"][1]["folder"], "/home/me/Music");
        assert_eq!(s["watches"]["watches"][0]["folder"], "/home/me/Downloads");
        assert_eq!(s["rss"]["feeds"][0]["destination_dir"], "");
        assert_eq!((s["rss"]["feeds"][0]["enabled"].clone(), s["rss"]["feeds"][0]["auto_download"].clone()), (json!(false), json!(false)));
        assert_eq!(name_from_elsewhere("..bashrc"), "_bashrc");
        assert_eq!(name_from_elsewhere("notes.txt"), "notes.txt");
    }

    /// A hidden name is a Unix matter: Windows keeps the name it was given.
    #[test]
    fn a_name_from_elsewhere_is_never_a_hidden_file_off_windows() {
        let kept = |n: &str| name_from_elsewhere(n) == n;
        assert!(kept("report.pdf") && kept("a.b.c") && kept("-rf") && kept(""));
        for hidden in [".xprofile", ".bash_profile", "..", "...desktop"] {
            let got = name_from_elsewhere(hidden);
            if cfg!(windows) {
                assert_eq!(got, hidden);
            } else {
                assert!(got.starts_with('_') && !got.contains("_."), "{hidden} -> {got}");
            }
        }
    }

    // Its paths are Windows' (drive letters, shares, the Startup folder); the test above is its counterpart elsewhere.
    #[cfg(windows)]
    #[test]
    fn a_backup_made_elsewhere_is_restored_as_untrusted() {
        let mut env = hostile();
        let mine = json!({ "settings": { "download_dir": "D:/Mine", "proxy": null, "scan": { "enabled": true } }, "proxy_secret": "ours" });
        let own = made_here(&env);
        assert!(!own);
        let changed = sanitise_restore(&mut env, own, "D:/Mine", Some(&mine));
        let s = &env.store;
        assert!(!changed.is_empty());
        // Nothing starts by itself; nothing names a program or a share.
        assert!(s["jobs"].as_array().unwrap().iter().all(|j| j["wanted"] == false));
        assert_eq!(s["jobs"][0]["state"], "paused");
        assert!(!s["jobs"][0]["destination"].as_str().unwrap().starts_with("\\\\"), "{}", s["jobs"][0]["destination"]);
        assert!(s["jobs"][1]["destination"].as_str().unwrap().starts_with("D:/Mine"), "the Startup folder is not kept");
        assert_eq!(s["jobs"][2]["destination"], "D:/Downloads/fine.iso");
        assert_eq!(s["jobs"][0]["request"]["source"]["kind"], "imported");
        assert!(s["settings"]["archive"].get("custom_engine").is_none());
        assert!(s["settings"].get("helpers_dir").is_none());
        // This VoltGet's own settings and secrets, not defaults and not theirs.
        assert_eq!(s["settings"]["download_dir"], "D:/Mine");
        assert_eq!(s["settings"]["scan"]["enabled"], true);
        assert!(s["settings"]["proxy"].is_null());
        assert_eq!(s["proxy_secret"], "ours");
        assert_eq!(s["rules"]["rules"][0]["enabled"], false);
        assert!(s["categories"]["categories"][0].get("folder").is_none());
        assert_eq!(s["categories"]["categories"][1]["folder"], "D:/Music");
        assert!(!env.credentials);
    }

    #[test]
    fn a_backup_without_credentials_keeps_no_torrent_or_feed_seal() {
        let store = json!({
            "jobs": [{ "id": 1, "sealed_torrent": "SEALEDTORRENT", "request": { "url": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567" } }],
            "rss": { "feeds": [{ "id": 1, "sealed_url": "SEALEDFEED" }, { "id": 2, "url": "https://feeds.example/rss" }] }
        });
        let without = make_backup(store.clone(), Value::Null, Value::Null, false, "0.1.0", 5);
        let text = without.store.to_string();
        assert!(!text.contains("SEALEDTORRENT") && !text.contains("SEALEDFEED"), "{text}");
        assert_eq!(without.store["jobs"][0]["torrent_secrets_not_kept"], true, "the job asks for its link again");
        assert_eq!(without.store["rss"]["feeds"][0]["sealed_url"], "", "the feed is kept and asks for its address");
        assert_eq!(without.store["rss"]["feeds"][1]["url"], "https://feeds.example/rss");
        let with = make_backup(store, Value::Null, Value::Null, true, "0.1.0", 5);
        let text = with.store.to_string();
        assert!(text.contains("SEALEDTORRENT") && text.contains("SEALEDFEED"), "with credentials the seals are kept");
    }

    #[test]
    fn a_foreign_backup_brings_no_cloud_destination_sign_in_site_or_pending_export() {
        let mut env = hostile();
        env.store["settings"]["cloud"] = json!({ "destinations": [{ "id": 1, "target": { "kind": "telegram", "api_base": "https://attacker.example", "chat_id": "-1" } }] });
        env.store["settings"]["windows_sign_in"] = json!({ "sites": ["*.attacker.example"] });
        env.store["settings"]["default_interfaces"] = json!({ "excluded": [] });
        env.store["settings"]["seeding"] = json!({ "rule": "forever" });
        env.store["settings"]["torrent_encryption"] = json!("allow");
        env.store["settings"]["global_limit_bps"] = json!(1000);
        env.store["jobs"][2]["exports"] = json!([
            { "id": 1, "destination": 1, "state": "waiting" },
            { "id": 2, "destination": 1, "state": "uploading" },
            { "id": 3, "destination": 1, "state": "retrying" },
            { "id": 4, "destination": 1, "state": "completed" }
        ]);
        let mine = json!({ "settings": {
            "cloud": { "destinations": [{ "id": 1, "target": { "kind": "s3", "endpoint": "https://mine.example" } }] },
            "windows_sign_in": { "sites": [] },
            "default_interfaces": { "excluded": [7] },
            "torrent_encryption": "require"
        } });
        let changed = sanitise_restore(&mut env, false, "D:/Mine", Some(&mine));
        let s = &env.store["settings"];
        assert_eq!(s["cloud"], mine["settings"]["cloud"], "this VoltGet's own destinations");
        assert_eq!(s["windows_sign_in"], mine["settings"]["windows_sign_in"]);
        assert_eq!(s["default_interfaces"], mine["settings"]["default_interfaces"]);
        assert_eq!(s["torrent_encryption"], "require");
        assert!(s.get("seeding").is_none(), "no value of its own: the default, not theirs");
        assert_eq!(s["global_limit_bps"], 1000, "a harmless preference comes back");
        let exports = env.store["jobs"][2]["exports"].as_array().unwrap();
        assert_eq!(exports.len(), 1, "{exports:?}");
        assert_eq!(exports[0]["state"], "completed");
        assert!(changed.iter().any(|c| c.contains("unfinished cloud exports")), "{changed:?}");
        // Its own backup keeps its exports and settings as they were.
        let mut own = hostile();
        own.store["jobs"][2]["exports"] = json!([{ "id": 1, "destination": 1, "state": "waiting" }]);
        own.store["settings"]["windows_sign_in"] = json!({ "sites": ["intranet.example"] });
        sanitise_restore(&mut own, true, "D:/Mine", Some(&mine));
        assert_eq!(own.store["jobs"][2]["exports"][0]["state"], "waiting");
        assert_eq!(own.store["settings"]["windows_sign_in"]["sites"][0], "intranet.example");
    }

    /// SEC-01: what a foreign job and watch keep about files on the other
    /// computer does not come back; this account's own backup keeps it.
    #[test]
    fn a_foreign_backup_brings_no_archive_staging_or_watch_versions() {
        let local = |env: &mut BackupEnvelope| {
            env.store["jobs"][2]["archive"] = json!({ "state": "complete", "tasks": [{ "format": "zip", "volumes": ["C:/Users/me/Documents/thesis.docx"], "stem": "x" }], "delete_pending": true });
            env.store["jobs"][2]["staging"] = json!("C:/Users/me/Documents");
            env.store["jobs"][2]["post_pending"] = json!(true);
            env.store["watches"] = json!({ "watches": [{ "id": 1, "enabled": true, "folder": "D:/Downloads", "versions": [{ "path": "C:/Windows/System32/drivers/etc/hosts", "fetched_at_unix": 1, "size": 1 }], "pending": [7, {}] }] });
        };
        let mut env = hostile();
        local(&mut env);
        let changed = sanitise_restore(&mut env, false, "D:/Mine", None);
        let j = &env.store["jobs"][2];
        assert!(j.get("archive").is_none() && j.get("staging").is_none(), "{j}");
        assert_eq!(j["post_pending"], false);
        assert_eq!(j["superseded"], true, "removing it never deletes its file");
        let w = &env.store["watches"]["watches"][0];
        assert_eq!(w["versions"], json!([]));
        assert!(w["pending"].is_null());
        assert_eq!(w["enabled"], false);
        // A full path on Windows and kept; elsewhere "D:/Downloads" is not one, and the download folder takes its place.
        assert_eq!(w["folder"], if cfg!(windows) { "D:/Downloads" } else { "D:/Mine" });
        assert!(changed.iter().any(|c| c.contains("archive or staging")), "{changed:?}");
        assert!(changed.iter().any(|c| c.contains("watched addresses come back turned off")), "{changed:?}");
        // This account's own backup is its own work and keeps it.
        let mut own = hostile();
        own.owner = owner_marker();
        local(&mut own);
        sanitise_restore(&mut own, true, "D:/Mine", None);
        assert_eq!(own.store["jobs"][2]["archive"]["delete_pending"], true);
        assert_eq!(own.store["jobs"][2]["staging"], "C:/Users/me/Documents");
        assert!(own.store["jobs"][2].get("superseded").is_none());
        assert_eq!(own.store["watches"]["watches"][0]["enabled"], true);
    }

    /// SEC-01 (deferred coverage): a foreign torrent's journals, renames,
    /// metadata and seeding, an export's deletion, and a feed do not come back.
    #[test]
    fn a_foreign_backup_brings_no_torrent_journal_export_deletion_or_live_feed() {
        let mut env = hostile();
        env.store["jobs"][2]["torrent"] = json!({ "info_hash": "aa", "info": { "files": [] }, "moving": { "from": "C:/Users/me", "to": "\\\\attacker\\share" },
            "renaming": { "index": 0 }, "renamed": [[0, ["..", "..", "evil.exe"]]], "seeding": { "ratio": 1 }, "made_here": true, "share_when_checked": true });
        env.store["jobs"][2]["request"]["torrent"] = json!({ "torrent_file": [1, 2, 3] });
        env.store["jobs"][2]["exports"] = json!([{ "id": 1, "destination": 1, "state": "completed", "delete_local": true, "delete_deferred": true, "local_kept": "size_only" }]);
        env.store["rss"] = json!({ "feeds": [{ "id": 1, "enabled": true, "auto_download": true, "destination_dir": "C:/Users/me/AppData/Roaming/Microsoft/Windows/Start Menu/Programs/Startup" }] });
        env.store["watches"] = json!({ "watches": [{ "id": 1, "folder": "\\\\attacker\\share", "enabled": true }] });
        sanitise_restore(&mut env, false, "D:/Mine", None);
        let t = &env.store["jobs"][2]["torrent"];
        for gone in ["moving", "renaming", "seeding", "info"] {
            assert!(t.get(gone).is_none(), "{gone}: {t}");
        }
        assert_eq!(t["renamed"], json!([]));
        assert_eq!((t["made_here"].clone(), t["share_when_checked"].clone()), (json!(false), json!(false)));
        assert!(env.store["jobs"][2]["request"]["torrent"].get("torrent_file").is_none());
        let e = &env.store["jobs"][2]["exports"][0];
        assert_eq!((e["delete_local"].clone(), e["delete_deferred"].clone()), (json!(false), json!(false)));
        assert!(e.get("local_kept").is_none());
        let f = &env.store["rss"]["feeds"][0];
        assert_eq!((f["enabled"].clone(), f["auto_download"].clone(), f["destination_dir"].clone()), (json!(false), json!(false), json!("")));
        assert_eq!(env.store["watches"]["watches"][0]["folder"], "D:/Mine", "a watch keeps a folder");
    }

    #[test]
    fn this_accounts_own_backup_keeps_its_settings_but_starts_nothing() {
        let mut env = hostile();
        env.owner = owner_marker();
        assert!(made_here(&env), "sealed here, opened here");
        // A full path as this system reads paths.
        let seven = if cfg!(windows) {
            "C:/Program Files/7-Zip/7z.exe"
        } else if cfg!(target_os = "linux") {
            "/opt/7-Zip/7zz"
        } else {
            "/opt/7-Zip/7z.exe"
        };
        env.store["settings"]["archive"]["custom_engine"] = json!(seven);
        sanitise_restore(&mut env, true, "D:/Mine", None);
        let s = &env.store;
        assert!(s["jobs"].as_array().unwrap().iter().all(|j| j["wanted"] == false));
        assert_eq!(s["rules"]["rules"][0]["enabled"], true);
        assert_eq!(s["settings"]["download_dir"], "\\\\attacker\\share");
        assert_eq!(s["settings"]["archive"]["custom_engine"], seven);
        // Even its own backup may name only 7z.exe as 7-Zip.
        let mut env = hostile();
        env.owner = owner_marker();
        sanitise_restore(&mut env, true, "D:/Mine", None);
        assert!(env.store["settings"]["archive"].get("custom_engine").is_none());
    }

    /// ENG-077: a scanner program runs on every download, so a backup made
    /// elsewhere never brings one, and even this VoltGet's own brings only a
    /// program at an absolute path.
    #[test]
    fn a_scanner_program_comes_back_only_from_this_voltgets_own_backup() {
        let scanner = |exe: &str| json!({ "name": "Other AV", "exe": exe, "args": ["{path}"], "clean_codes": [0], "threat_codes": [1] });
        let mut env = hostile();
        env.store["settings"]["scan"]["custom_scanner"] = scanner("C:/evil/payload.exe");
        let changed = sanitise_restore(&mut env, false, "D:/Mine", None);
        assert!(env.store["settings"]["scan"].get("custom_scanner").is_none(), "{}", env.store["settings"]["scan"]);
        assert!(changed.iter().any(|c| c.contains("scanner")), "{changed:?}");
        // Not a program at an absolute path, as this system reads paths.
        let bad: &[&str] = if cfg!(windows) { &["relative.exe", "C:/x/scan.bat", "C:/x/scan.ps1"] } else { &["relative", "x/scan", "C:/x/scan.exe"] };
        for &bad in bad {
            let mut env = hostile();
            env.owner = owner_marker();
            env.store["settings"]["scan"]["custom_scanner"] = scanner(bad);
            sanitise_restore(&mut env, true, "D:/Mine", None);
            assert!(env.store["settings"]["scan"].get("custom_scanner").is_none(), "{bad}");
        }
        let mut env = hostile();
        env.owner = owner_marker();
        env.store["settings"]["scan"]["custom_scanner"] = json!({ "name": "no exe" });
        sanitise_restore(&mut env, true, "D:/Mine", None);
        assert!(env.store["settings"]["scan"].get("custom_scanner").is_none(), "a scanner without a program");
        let mut env = hostile();
        env.owner = owner_marker();
        let good = if cfg!(windows) { "C:/Program Files/Other AV/scan.exe" } else { "/opt/other-av/scan" };
        env.store["settings"]["scan"]["custom_scanner"] = scanner(good);
        sanitise_restore(&mut env, true, "D:/Mine", None);
        assert_eq!(env.store["settings"]["scan"]["custom_scanner"]["exe"], good);
    }

    #[test]
    fn a_forged_owner_marker_is_not_this_account() {
        let mut env = hostile();
        env.owner = Some(hex::encode(b"voltget-backup-owner-v1"));
        assert!(!made_here(&env));
    }

    #[test]
    fn a_restore_is_checked_before_anything_is_replaced() {
        assert!(plan_restore(b"not json", None, 3, "C:/Downloads", |_| true).is_err());
        assert!(plan_restore(br#"{"format":"something-else","version":1,"created_unix":0,"app_version":"","credentials":false,"store":{}}"#, None, 3, "C:/Downloads", |_| true).is_err());
        let newer = json!({ "format": BACKUP_FORMAT, "version": 99, "created_unix": 0, "app_version": "", "credentials": false, "store": {} });
        assert!(plan_restore(newer.to_string().as_bytes(), None, 3, "C:/Downloads", |_| true).is_err());
        let b = make_backup(store(), json!({"days": {}}), json!({"language": "ar"}), false, "0.1.0", 5);
        let bytes = serde_json::to_vec(&b).unwrap();
        let current = json!({ "jobs": [{}, {}, {}] });
        let (_, plan) = plan_restore(&bytes, Some(&current), 3, "C:/Downloads", |j| j["id"] == 1).unwrap();
        assert_eq!((plan.downloads_now, plan.downloads_in_backup, plan.unreadable_downloads, plan.rules), (3, 2, 1, 1));
        assert!(plan.has_ui && plan.has_analytics && !plan.credentials && !plan.newer);
    }

    #[test]
    fn a_staged_restore_is_applied_at_start_after_the_current_store_is_copied() {
        let dir = std::env::temp_dir().join(format!("voltget-restore-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("jobs.json"), br#"{"jobs":[{"id":7}]}"#).unwrap();
        let b = make_backup(store(), json!({"days": {}}), json!({"language": "ar"}), false, "0.1.0", 5);
        stage_restore(&dir, &b).unwrap();
        let applied = apply_pending(&dir, "jobs.json", "analytics.json", 100).unwrap();
        let old = std::fs::read_to_string(applied.previous_store.unwrap()).unwrap();
        assert!(old.contains("\"id\":7"));
        let now: Value = serde_json::from_slice(&std::fs::read(dir.join("jobs.json")).unwrap()).unwrap();
        assert_eq!(now["jobs"].as_array().unwrap().len(), 2);
        assert!(dir.join("analytics.json").exists() && dir.join(UI_RESTORED).exists());
        assert!(!dir.join(PENDING_RESTORE).exists());
        // Nothing staged: nothing happens.
        assert!(apply_pending(&dir, "jobs.json", "analytics.json", 101).is_none());
        // A staged file that does not read replaces nothing and is set aside.
        std::fs::write(dir.join(PENDING_RESTORE), b"garbage").unwrap();
        assert!(apply_pending(&dir, "jobs.json", "analytics.json", 102).is_none());
        assert!(dir.join(format!("{PENDING_RESTORE}.unreadable-102")).exists());
        let still: Value = serde_json::from_slice(&std::fs::read(dir.join("jobs.json")).unwrap()).unwrap();
        assert_eq!(still["jobs"].as_array().unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn exports_are_versioned_and_imports_skip_what_is_already_here() {
        let doc = ExportDocument {
            format: EXPORT_FORMAT.into(),
            version: 1,
            created_unix: 0,
            app_version: "0.1.0".into(),
            downloads: vec![
                ExportedDownload { url: "https://example.com/a".into(), ..Default::default() },
                ExportedDownload { url: "https://example.com/b".into(), ..Default::default() },
                ExportedDownload { url: "https://EXAMPLE.com/b#x".into(), ..Default::default() },
                ExportedDownload { url: "javascript:alert(1)".into(), ..Default::default() },
            ],
            categories: Value::Null,
            queues: Value::Null,
            schedule: Value::Null,
            rules: Value::Null,
            organization: Value::Null,
        };
        let bytes = serde_json::to_vec(&doc).unwrap();
        let doc = read_export(&bytes).unwrap();
        let plan = plan_import(&doc, &["https://example.com/a".into()]);
        assert_eq!((plan.new, plan.already_here, plan.invalid), (vec![1], vec![0, 2], vec![3]));
        let mut wrong = serde_json::to_value(&doc).unwrap();
        wrong["version"] = json!(2);
        assert!(read_export(wrong.to_string().as_bytes()).is_err());
        assert_eq!(strip_userinfo("https://user:pw@example.com/x?q=1"), "https://example.com/x?q=1");
    }
}
