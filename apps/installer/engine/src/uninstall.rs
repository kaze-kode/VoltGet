// SPDX-License-Identifier: AGPL-3.0-only
//! Removing VoltGet.
//!
//! Two halves, like an install:
//!
//! * [`remove_install`]: the program — exactly the files of the install
//!   record (each checked to be a plain relative path inside the folder), the
//!   work folder, the record, the scope's two shortcut files when they point
//!   at this install, the uninstall entry, the toast identity and the NSIS
//!   installer's leftover keys. The folder itself only if nothing else is in
//!   it. For *All users* this runs elevated.
//! * [`remove_mine`]: what the person uninstalling registered for
//!   themselves — browser hosts pointing into this install, Start with
//!   Windows when it starts this install, VoltGet's protocol and file
//!   registrations, legacy per-user keys. Always unelevated.
//!
//! Never removed: any user's app data (settings, the job store, history,
//! credentials, torrent state), downloads, or another user's registrations.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use voltget_browser::registration::TargetBrowser;

use crate::existing;
use crate::payload::check_relative;
use crate::plan;
use crate::scope::{is_within, same_path, Scope};
use crate::sys::{self, System};
use crate::txn::{work_dir, Record};
use crate::{names, Hive, RegValue};

/// The ProgIDs VoltGet registers for itself (protocol.rs).
const PROG_IDS: [&str; 2] = [r"Software\Classes\VoltGet.Magnet", r"Software\Classes\VoltGet.Torrent"];

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub removed: Vec<String>,
    /// Things left behind, and why (a file in use until the next restart).
    pub left: Vec<String>,
}

/// Read and check an install record: its own folder, relative paths only.
pub fn read_record(dir: &Path) -> Result<Record, String> {
    let bytes = std::fs::read(dir.join(names::RECORD)).map_err(|e| format!("VoltGet's install record is missing: {e}"))?;
    let r: Record = serde_json::from_slice(&bytes).map_err(|e| format!("VoltGet's install record is unreadable: {e}"))?;
    if !same_path(&r.dir, dir) {
        return Err("the install record belongs to another folder".into());
    }
    for f in &r.files {
        check_relative(f).map_err(|e| e.to_string())?;
    }
    Ok(r)
}

fn remove_file(p: &Path, report: &mut Report) {
    if !p.exists() && !sys::fs::is_reparse_point(p) {
        return;
    }
    match std::fs::remove_file(p) {
        Ok(()) => report.removed.push(p.display().to_string()),
        Err(e) => report.left.push(format!("{}: {e}", p.display())),
    }
}

/// Whether `hive`'s registered VoltGet is an install other than `dir`. The
/// hive's VoltGet keys (uninstall entry, toast identity, installer language)
/// belong to that install: a stray copy of a folder, record and all, never
/// takes them away from it.
fn registered_elsewhere(sys: &System, hive: Hive, dir: &Path) -> bool {
    let scope = if hive == Hive::Machine { Scope::Machine } else { Scope::User };
    existing::find(sys).into_iter().any(|i| i.scope == scope && !same_path(&i.dir, dir))
}

/// Round 97 (I4): `Software\VoltGet` with nothing left in it. Deleting the
/// key deletes its tree, so a `Capabilities` key `remove_mine` kept for
/// another VoltGet copy (its ProgIDs start that copy) keeps the key too;
/// otherwise that copy is left registered with nothing behind it and drops
/// out of Default apps.
fn bare_voltget_key(sys: &System, hive: Hive) -> bool {
    sys.reg.values(hive, names::VOLTGET_KEY).map(|v| v.is_empty()).unwrap_or(false)
        && sys.reg.values(hive, &format!(r"{}\Capabilities", names::VOLTGET_KEY)).is_none()
}

/// The executable a `"C:\…\VoltGet.exe" --magnet "%1"` command starts.
fn command_exe(cmd: &str) -> PathBuf {
    let c = cmd.trim();
    PathBuf::from(match c.strip_prefix('"') {
        Some(rest) => rest.split('"').next().unwrap_or(""),
        None => c.split(' ').next().unwrap_or(""),
    })
}

/// Move the running uninstaller `me` into the work folder of `dir`, when it
/// could not be moved to the temp folder (another drive, RC4). A name no
/// later install uses, so what deletes it then cannot hit that install.
pub fn set_aside(dir: &Path, me: &Path) -> Option<PathBuf> {
    let work = work_dir(dir);
    std::fs::create_dir_all(&work).ok()?;
    let aside = work.join(format!("uninstall-{}.exe", std::process::id()));
    if std::fs::rename(me, &aside).is_err() {
        let _ = std::fs::remove_dir(&work);
        return None;
    }
    Some(aside)
}

/// What a copy of the uninstaller in the temp folder does once the original
/// has ended: delete that (a file `set_aside` made, the same program as
/// `copy`), and the folders it was in when they are empty. Whether it is gone.
pub fn finish(aside: &Path, copy: &Path) -> bool {
    let name = aside.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    let Some(work) = aside.parent().filter(|w| w.ends_with(names::WORK_DIR)) else { return true };
    if !(name.starts_with("uninstall-") && name.ends_with(".exe")) || sys::fs::is_reparse_point(aside) || sys::fs::is_reparse_point(work) {
        return true;
    }
    if aside.exists() {
        let same = matches!((std::fs::read(aside), std::fs::read(copy)), (Ok(a), Ok(b)) if a == b);
        if !same {
            return true;
        }
        if std::fs::remove_file(aside).is_err() {
            return false;
        }
    }
    let _ = std::fs::remove_dir(work);
    if let Some(dir) = work.parent() {
        let _ = std::fs::remove_dir(dir);
    }
    true
}

/// Remove the program. `scope` is the install's; for a machine install the
/// caller is the elevated uninstaller. The file list comes from the record;
/// a folder without one (an NSIS install) is removed by the payload's names.
pub fn remove_install(sys: &System, dir: &Path, scope: Scope, known_files: &[&str]) -> Result<Report, String> {
    let mut report = Report::default();
    let hive = Hive::from(scope);
    if scope == Scope::Machine {
        // The same guard as installing: nothing redirects a privileged delete.
        sys::fs::check_canonical(dir)?;
        sys::fs::check_no_reparse_inside(dir)?;
    }
    let record = read_record(dir).ok();
    let files: Vec<String> = match &record {
        Some(r) => r.files.clone(),
        None => known_files.iter().map(|s| s.to_string()).collect(),
    };
    for f in &files {
        let p = dir.join(f.replace('/', "\\"));
        if is_within(&p, dir) {
            remove_file(&p, &mut report);
        }
    }
    // Folders the payload made (deepest first), when empty: every folder
    // between a file and the install folder, not only the file's own, since a
    // folder may hold only folders (`extension\_locales\` holds `en\`, `ar\`).
    let mut dirs: Vec<PathBuf> = Vec::new();
    for f in &files {
        let mut p = dir.join(f.replace('/', "\\"));
        while let Some(parent) = p.parent().map(Path::to_path_buf) {
            if same_path(&parent, dir) || !is_within(&parent, dir) {
                break;
            }
            dirs.push(parent.clone());
            p = parent;
        }
    }
    dirs.sort_by(|a, b| b.components().count().cmp(&a.components().count()).then_with(|| a.cmp(b)));
    dirs.dedup();
    for d in dirs {
        let _ = std::fs::remove_dir(&d);
    }
    // A backup a browser still runs (the old host) keeps it.
    if let Err(e) = std::fs::remove_dir_all(work_dir(dir)) {
        if work_dir(dir).exists() {
            report.left.push(format!("{}: {e}", work_dir(dir).display()));
        }
    }
    remove_file(&dir.join(names::RECORD), &mut report);

    // Shortcuts: only the scope's own two, only when they start this install.
    let (start, desktop) = plan::shortcut_paths(scope, &sys.places);
    let exe = plan::app_exe(dir);
    for lnk in [start, desktop] {
        if lnk.is_file() && !sys::fs::is_reparse_point(&lnk) {
            let ours = sys::shell::shortcut_target(&lnk).map(|t| same_path(&t, &exe)).unwrap_or(false);
            if ours {
                remove_file(&lnk, &mut report);
            }
        }
    }

    if !registered_elsewhere(sys, hive, dir) {
        for key in [names::UNINSTALL_KEY, names::AUMID_KEY, names::NSIS_FOLDER_KEY] {
            sys.reg.delete_key(hive, key)?;
        }
        sys.reg.delete_value(hive, names::VOLTGET_KEY, "InstallerLanguage")?;
        if bare_voltget_key(sys, hive) {
            sys.reg.delete_key(hive, names::VOLTGET_KEY)?;
        }
    }

    // The folder, only when nothing else is left in it (the uninstaller
    // itself is removed by its caller after it exits).
    if keeps_folder(sys, dir, scope) {
        report.left.push(format!("{} (empty, kept so that no other user can put a program where other accounts' VoltGet links point)", dir.display()));
    } else {
        let _ = std::fs::remove_dir(dir);
    }
    Ok(report)
}

/// An all-users install outside Program Files keeps its (empty) folder when
/// it is removed. This uninstall cleans only its own user's registrations;
/// another account's Start with Windows value, links and browser host
/// manifests still name the folder, and a standard user may create a
/// folder there again (`C:\VoltGet`) and put a program in it for the other
/// accounts to run. Kept, the folder still has the administrators-only
/// permissions the install gave it (audit run 3). In Program Files a
/// standard user cannot create it again, so it goes.
pub fn keeps_folder(sys: &System, dir: &Path, scope: Scope) -> bool {
    plan::needs_protection(scope, dir, &sys.places)
}

/// Remove what this user registered for the install in `dir`.
pub fn remove_mine(sys: &System, dir: &Path) -> Report {
    let mut report = Report::default();
    let r = sys.registrar();
    let host = dir.join(names::HOST_EXE);
    for b in TargetBrowser::ALL {
        // Only a registration whose manifest names this install's host.
        let ours = r
            .registered_manifest(b)
            .and_then(|m| std::fs::read(m).ok())
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|v| v.get("path").and_then(|p| p.as_str()).map(PathBuf::from))
            .map(|p| same_path(&p, &host))
            .unwrap_or(false);
        if ours {
            match r.unregister(b) {
                Ok(()) => report.removed.push(format!("{} browser integration", b.id())),
                Err(e) => report.left.push(format!("{} browser integration: {e}", b.id())),
            }
        }
    }
    // Start with Windows, when it starts this install.
    if let Some(RegValue::Sz(cmd)) = sys.reg.get(Hive::User, names::RUN_KEY, names::RUN_VALUE) {
        if cmd.eq_ignore_ascii_case(&plan::run_command(dir)) {
            let _ = sys.reg.delete_value(Hive::User, names::RUN_KEY, names::RUN_VALUE);
            let _ = sys.reg.delete_value(Hive::User, names::APPROVED_KEY, names::RUN_VALUE);
            report.removed.push("Start with Windows".into());
        }
    }
    // VoltGet's own protocol and file registrations (protocol.rs); never the
    // shared magnet/.torrent keys or the user's default choice. Only when no
    // ProgID starts another VoltGet: they are that install's.
    let exe = plan::app_exe(dir);
    let elsewhere = PROG_IDS.iter().any(|k| match sys.reg.get(Hive::User, &format!(r"{k}\shell\open\command"), "") {
        Some(RegValue::Sz(cmd)) => !same_path(&command_exe(&cmd), &exe),
        _ => false,
    });
    if !elsewhere {
        for key in PROG_IDS.iter().copied().chain([r"Software\VoltGet\Capabilities"]) {
            let _ = sys.reg.delete_key(Hive::User, key);
        }
        let _ = sys.reg.delete_value(Hive::User, r"Software\Classes\.torrent\OpenWithProgids", "VoltGet.Torrent");
        let _ = sys.reg.delete_value(Hive::User, r"Software\RegisteredApplications", "VoltGet");
        report.removed.push("VoltGet's links and file types".into());
    }
    // Per-user leftovers of earlier installers; while this user's own VoltGet
    // lives in another folder, they are its keys.
    if !registered_elsewhere(sys, Hive::User, dir) {
        let _ = sys.reg.delete_key(Hive::User, names::AUMID_KEY);
        let _ = sys.reg.delete_key(Hive::User, names::NSIS_FOLDER_KEY);
        let _ = sys.reg.delete_value(Hive::User, names::VOLTGET_KEY, "InstallerLanguage");
        if bare_voltget_key(sys, Hive::User) {
            let _ = sys.reg.delete_key(Hive::User, names::VOLTGET_KEY);
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::payload::{tests::fixture_payload, Payload};
    use crate::txn::tests::{request, Sandbox};
    use crate::txn::Txn;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn uninstall_removes_the_program_and_keeps_every_users_data() {
        let sb = Sandbox::new("uninstall");
        let sys = sb.sys();
        let bytes = fixture_payload("uninstall", "1.0.0");
        let p = Payload::parse(&bytes).unwrap();
        let req = request(sys, Scope::User);
        let mut t = Txn::begin(sys, &p, req.clone(), None).unwrap();
        t.run_all(&AtomicBool::new(false), &mut |_| {}).unwrap();
        t.commit().unwrap();
        // The user's data and a file they keep in the folder.
        std::fs::create_dir_all(sys.app_data.join("state")).unwrap();
        std::fs::write(sys.app_data.join(r"state\voltget-jobs.json"), b"{}").unwrap();
        std::fs::write(req.dir.join("my-notes.txt"), b"mine").unwrap();
        // Another program's shortcut of the same name elsewhere is not ours.
        let report = remove_install(sys, &req.dir, Scope::User, &[]).unwrap();
        assert!(report.left.is_empty(), "{report:?}");
        let mine = remove_mine(sys, &req.dir);
        assert!(mine.removed.iter().any(|r| r == "Start with Windows"));
        for f in &p.manifest.files {
            assert!(!req.dir.join(f.path.replace('/', "\\")).exists(), "{}", f.path);
        }
        assert_eq!(std::fs::read(req.dir.join("my-notes.txt")).unwrap(), b"mine", "a file VoltGet did not install stays");
        assert!(req.dir.is_dir(), "so the folder stays");
        assert!(sys.app_data.join(r"state\voltget-jobs.json").is_file(), "app data is never removed");
        assert!(sys.reg.values(Hive::User, names::UNINSTALL_KEY).is_none());
        assert!(sys.reg.get(Hive::User, names::RUN_KEY, names::RUN_VALUE).is_none());
        assert!(!sys.places.start_menu_user.join("VoltGet.lnk").exists() && !sys.places.desktop_user.join("VoltGet.lnk").exists());
    }

    /// INST-5 (Program 07, found by the real-payload e2e): the real payload
    /// has folders that hold only folders (`extension\_locales\` holds `ar\`
    /// and `en\`); they, and so the install folder, were left behind.
    #[test]
    fn uninstall_leaves_no_folder_of_a_real_shaped_payload() {
        let sb = Sandbox::new("uninstall-nested");
        let sys = sb.sys();
        let src = crate::payload::tests::scratch("uninstall-nested-src");
        crate::payload::tests::fixture_dir(&src);
        for (p, data) in [
            ("extension/_locales/en/messages.json", &b"{}"[..]),
            ("extension/_locales/ar/messages.json", &b"{}"[..]),
            ("media/ffmpeg/ffmpeg.exe", &b"MZ ffmpeg"[..]),
            ("media/LICENSES/LGPL-3.0.txt", &b"LGPL"[..]),
            ("media/NOTICE.txt", &b"notice"[..]),
        ] {
            let path = src.join(p.replace('/', "\\"));
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, data).unwrap();
        }
        let bytes = crate::payload::pack(&src, "1.0.0", 3).unwrap();
        std::fs::remove_dir_all(&src).unwrap();
        let p = Payload::parse(&bytes).unwrap();
        let req = request(sys, Scope::User);
        let mut t = Txn::begin(sys, &p, req.clone(), None).unwrap();
        t.run_all(&AtomicBool::new(false), &mut |_| {}).unwrap();
        t.commit().unwrap();
        assert!(req.dir.join(r"extension\_locales\ar\messages.json").is_file());

        let report = remove_install(sys, &req.dir, Scope::User, &[]).unwrap();
        assert!(report.left.is_empty(), "{report:?}");
        assert!(!req.dir.join("extension").exists(), "a folder holding only folders goes too");
        assert!(!req.dir.join("media").exists());
        assert!(!req.dir.exists(), "and with them the install folder");

        // A file of the user's in a nested folder keeps that folder and the
        // ones above it, and nothing else of ours.
        let mut t = Txn::begin(sys, &p, req.clone(), None).unwrap();
        t.run_all(&AtomicBool::new(false), &mut |_| {}).unwrap();
        t.commit().unwrap();
        std::fs::write(req.dir.join(r"extension\_locales\mine.txt"), b"mine").unwrap();
        remove_install(sys, &req.dir, Scope::User, &[]).unwrap();
        assert_eq!(std::fs::read(req.dir.join(r"extension\_locales\mine.txt")).unwrap(), b"mine");
        assert!(!req.dir.join(r"extension\_locales\en").exists() && !req.dir.join("media").exists());
    }

    #[test]
    fn a_record_cannot_steer_removal_outside_the_folder() {
        let sb = Sandbox::new("uninstall-record");
        let sys = sb.sys();
        let dir = sb.root.join(r"Apps\VoltGet");
        std::fs::create_dir_all(&dir).unwrap();
        let victim = sb.root.join("victim.txt");
        std::fs::write(&victim, b"precious").unwrap();
        for files in [vec!["../../victim.txt".to_string()], vec![r"..\..\victim.txt".into()], vec!["C:/victim.txt".into()]] {
            let r = Record { product: "VoltGet".into(), version: "1".into(), scope: Scope::User, dir: dir.clone(), files, shortcuts: vec![] };
            std::fs::write(dir.join(names::RECORD), serde_json::to_vec(&r).unwrap()).unwrap();
            assert!(read_record(&dir).is_err());
            let _ = remove_install(sys, &dir, Scope::User, &[]);
            assert!(victim.is_file());
            std::fs::create_dir_all(&dir).unwrap();
        }
        // Another folder's record.
        let r = Record { product: "VoltGet".into(), version: "1".into(), scope: Scope::User, dir: sb.root.clone(), files: vec!["victim.txt".into()], shortcuts: vec![] };
        std::fs::write(dir.join(names::RECORD), serde_json::to_vec(&r).unwrap()).unwrap();
        assert!(read_record(&dir).is_err());
        assert!(victim.is_file());
    }

    #[test]
    fn a_stray_copy_never_unregisters_the_installed_voltget() {
        let sb = Sandbox::new("uninstall-stray");
        let sys = sb.sys();
        let bytes = fixture_payload("uninstall-stray", "1.0.0");
        let p = Payload::parse(&bytes).unwrap();
        let req = request(sys, Scope::User);
        let mut t = Txn::begin(sys, &p, req.clone(), None).unwrap();
        t.run_all(&AtomicBool::new(false), &mut |_| {}).unwrap();
        t.commit().unwrap();
        // What the installed app registers for its links (protocol.rs).
        let magnet = r"Software\Classes\VoltGet.Magnet\shell\open\command";
        let cmd = |exe: &Path| RegValue::Sz(format!("\"{}\" --magnet \"%1\"", exe.display()));
        sys.reg.set(Hive::User, magnet, "", &cmd(&plan::app_exe(&req.dir))).unwrap();
        sys.reg.set(Hive::User, r"Software\RegisteredApplications", "VoltGet", &RegValue::Sz(r"Software\VoltGet\Capabilities".into())).unwrap();

        // A copy of the folder elsewhere, its record rewritten to match it.
        let stray = sb.root.join(r"Copies\VoltGet");
        std::fs::create_dir_all(&stray).unwrap();
        std::fs::copy(req.dir.join("VoltGet.exe"), stray.join("VoltGet.exe")).unwrap();
        let r = Record { product: "VoltGet".into(), version: "1.0.0".into(), scope: Scope::User, dir: stray.clone(), files: vec!["VoltGet.exe".into()], shortcuts: vec![] };
        std::fs::write(stray.join(names::RECORD), serde_json::to_vec(&r).unwrap()).unwrap();
        remove_install(sys, &stray, Scope::User, &[]).unwrap();
        let mine = remove_mine(sys, &stray);
        assert!(!stray.join("VoltGet.exe").exists(), "the copy's own files go");
        let entry = existing::find(sys);
        assert_eq!(entry.len(), 1, "the installed VoltGet's entry stays");
        assert!(same_path(&entry[0].dir, &req.dir));
        assert!(sys.reg.values(Hive::User, names::AUMID_KEY).is_some(), "its toast identity stays");
        assert_eq!(sys.reg.get(Hive::User, names::VOLTGET_KEY, "InstallerLanguage"), Some(RegValue::Sz("1025".into())), "its language stays");
        assert_eq!(sys.reg.get(Hive::User, magnet, ""), Some(cmd(&plan::app_exe(&req.dir))), "its links stay");
        assert!(sys.reg.get(Hive::User, r"Software\RegisteredApplications", "VoltGet").is_some());
        assert!(sys.reg.get(Hive::User, names::RUN_KEY, names::RUN_VALUE).is_some(), "Start with Windows starts the installed copy: stays");
        assert!(!mine.removed.iter().any(|r| r.contains("links")), "{mine:?}");

        // The installed VoltGet's own uninstall takes all of it.
        remove_install(sys, &req.dir, Scope::User, &[]).unwrap();
        let mine = remove_mine(sys, &req.dir);
        assert!(existing::find(sys).is_empty());
        assert!(sys.reg.values(Hive::User, names::AUMID_KEY).is_none());
        assert!(sys.reg.get(Hive::User, names::VOLTGET_KEY, "InstallerLanguage").is_none());
        assert!(sys.reg.get(Hive::User, magnet, "").is_none() && sys.reg.get(Hive::User, r"Software\RegisteredApplications", "VoltGet").is_none());
        assert!(mine.removed.iter().any(|r| r.contains("links")), "{mine:?}");
    }

    /// Round 97 (I4): uninstalling the registered VoltGet keeps the
    /// `Capabilities` that another copy's links rely on.
    #[test]
    fn uninstalling_keeps_the_capabilities_another_copy_owns() {
        let sb = Sandbox::new("uninstall-caps");
        let sys = sb.sys();
        let bytes = fixture_payload("uninstall-caps", "1.0.0");
        let p = Payload::parse(&bytes).unwrap();
        let req = request(sys, Scope::User);
        let mut t = Txn::begin(sys, &p, req.clone(), None).unwrap();
        t.run_all(&AtomicBool::new(false), &mut |_| {}).unwrap();
        t.commit().unwrap();
        // The links belong to a copy run from another folder.
        let magnet = r"Software\Classes\VoltGet.Magnet\shell\open\command";
        sys.reg.set(Hive::User, magnet, "", &RegValue::Sz(r#""D:\Other\VoltGet.exe" --magnet "%1""#.into())).unwrap();
        let assoc = r"Software\VoltGet\Capabilities\URLAssociations";
        sys.reg.set(Hive::User, assoc, "magnet", &RegValue::Sz("VoltGet.Magnet".into())).unwrap();
        sys.reg.set(Hive::User, r"Software\RegisteredApplications", "VoltGet", &RegValue::Sz(r"Software\VoltGet\Capabilities".into())).unwrap();

        remove_install(sys, &req.dir, Scope::User, &[]).unwrap();
        let _ = remove_mine(sys, &req.dir);
        assert!(sys.reg.values(Hive::User, assoc).is_some(), "the other copy's Capabilities were deleted");
        assert!(sys.reg.get(Hive::User, r"Software\RegisteredApplications", "VoltGet").is_some());
        assert!(sys.reg.get(Hive::User, names::VOLTGET_KEY, "InstallerLanguage").is_none(), "the uninstalled one's language goes");
    }

    #[test]
    fn a_command_names_its_executable() {
        assert_eq!(command_exe(r#""C:\Program Files\VoltGet\VoltGet.exe" --magnet "%1""#), PathBuf::from(r"C:\Program Files\VoltGet\VoltGet.exe"));
        assert_eq!(command_exe(r#"C:\Apps\VoltGet.exe "%1""#), PathBuf::from(r"C:\Apps\VoltGet.exe"));
    }

    #[test]
    fn a_shortcut_that_starts_something_else_is_left_alone() {
        let sb = Sandbox::new("uninstall-lnk");
        let sys = sb.sys();
        let dir = sys.places.default_dir(Scope::User);
        std::fs::create_dir_all(&dir).unwrap();
        let other = sb.root.join("Other.exe");
        std::fs::write(&other, b"MZ").unwrap();
        let lnk = sys.places.start_menu_user.join("VoltGet.lnk");
        let spec = sys::shell::ShortcutSpec { target: other.clone(), args: String::new(), workdir: sb.root.clone(), icon: other.clone(), description: String::new(), aumid: "x".into() };
        sys::shell::create_shortcut(&lnk, &spec).unwrap();
        remove_install(sys, &dir, Scope::User, &[]).unwrap();
        assert!(lnk.is_file());
    }

    // Audit run 3 (RC2 c374b0d0), lead
    // installer/uninstall-machine-leaves-other-users-registrations-on-recreatable-folder.
    // remove_mine cleans only the uninstalling user's hive; another user's Run
    // value (and links, host manifests) keep naming the all-users folder,
    // which the uninstall then removes, so a standard user may recreate it.
    // Written to fail on RC2 and pass once the folder (or a protected
    // tombstone) stays while other users still point at it.
    #[test]
    fn an_all_users_uninstall_never_leaves_another_user_pointing_at_a_removed_folder() {
        let sb = Sandbox::new("r3-other-users");
        let sys = sb.sys();
        let bytes = fixture_payload("r3-other-users", "1.0.0");
        let p = Payload::parse(&bytes).unwrap();
        let mut req = request(sys, Scope::Machine);
        // An all-users folder outside Program Files, as SEC-02 allows (C:\VoltGet).
        req.dir = sb.root.join("VoltGet");
        req.start_with_windows = false;
        let mut t = Txn::begin(sys, &p, req.clone(), None).unwrap();
        t.run_all(&AtomicBool::new(false), &mut |_| {}).unwrap();
        t.commit().unwrap();
        // Another user of this PC turned on Start with Windows for the installed copy.
        let other = System::sandbox(&sb.root.join("other-user"), &format!("r3-other-{}", std::process::id()));
        other.reg.set(Hive::User, names::RUN_KEY, names::RUN_VALUE, &RegValue::Sz(plan::run_command(&req.dir))).unwrap();

        remove_install(sys, &req.dir, Scope::Machine, &[]).unwrap();
        remove_mine(sys, &req.dir);
        let gone = !req.dir.exists();
        let still = other.reg.get(Hive::User, names::RUN_KEY, names::RUN_VALUE) == Some(RegValue::Sz(plan::run_command(&req.dir)));
        let _ = other.remove_sandbox();
        assert!(!(gone && still), "the folder is gone while another user's Run value still starts {}", plan::app_exe(&req.dir).display());
    }

    /// RC4: on another drive than the temp folder the uninstaller cannot move
    /// itself there. It moves aside, and a copy deletes it afterwards.
    #[test]
    fn an_uninstaller_that_cannot_leave_the_drive_is_removed_by_its_copy() {
        let sb = Sandbox::new("set-aside");
        let dir = sb.root.join(r"Apps\VoltGet");
        std::fs::create_dir_all(&dir).unwrap();
        let me = dir.join("uninstall.exe");
        std::fs::write(&me, b"MZ uninstall").unwrap();
        let copy = sb.root.join("copy.exe");
        std::fs::copy(&me, &copy).unwrap();
        let aside = set_aside(&dir, &me).unwrap();
        assert!(!me.exists() && aside.is_file());
        // Anything else is left alone: another program, another place.
        let other = sb.root.join("other.exe");
        std::fs::write(&other, b"MZ other").unwrap();
        assert!(finish(&aside, &other) && aside.is_file());
        let elsewhere = dir.join("uninstall-1.exe");
        std::fs::copy(&copy, &elsewhere).unwrap();
        assert!(finish(&elsewhere, &copy) && elsewhere.is_file());
        std::fs::remove_file(&elsewhere).unwrap();
        assert!(finish(&aside, &copy));
        assert!(!dir.exists(), "the folder stayed");
    }
}
