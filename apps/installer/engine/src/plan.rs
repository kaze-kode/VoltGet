// SPDX-License-Identifier: AGPL-3.0-only
//! What one install does, in order, by stage.
//!
//! A plan is built from the payload's manifest and the user's choices, never
//! from anything else; the elevated helper builds its own from its own
//! payload and the validated request. Each step says which stage it belongs
//! to, how much work it is (its units: bytes for a file, a fixed weight for a
//! system operation), and which side performs it:
//!
//! * [`Side::Install`]: the install folder and the scope's hive and shortcuts
//!   (the elevated helper for *All users*);
//! * [`Side::Me`]: the signed-in user's own registrations (HKCU), always done
//!   by the unelevated setup: an elevated helper's HKCU may be an
//!   administrator's.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::payload::Manifest;
use crate::scope::{is_within, Places, Scope};
use crate::{lang, names, Hive, RegValue, Stage};

/// What the user chose.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallRequest {
    pub scope: Scope,
    pub dir: PathBuf,
    pub desktop_shortcut: bool,
    pub start_with_windows: bool,
    /// The installer language, an LCID of [`lang::LANGUAGES`], recorded for
    /// VoltGet's first launch. `None` records nothing (a silent install
    /// without `/LANG=` and no earlier choice).
    #[serde(default)]
    pub language: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Install,
    Me,
}

/// One operation. Paths and keys are computed here from constants, the
/// validated folder and the shell's known folders, never received.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "op")]
pub enum Op {
    /// Create the install folder (and missing parents).
    CreateDir,
    /// Machine scope: owner Administrators, Program Files' DACL, then make
    /// sure nothing in it redirects elsewhere.
    SecureDir,
    /// Decompress and hash every file before the first is placed.
    VerifyPayload,
    /// Place one payload file.
    PlaceFile { path: String },
    /// Register (or repair) this user's browser native-messaging hosts.
    BrowserHosts,
    /// Write values into a key (`replace`: the key becomes exactly these).
    SetValues { hive: Hive, key: String, values: Vec<(String, RegValue)>, replace: bool },
    /// Remove a key VoltGet's earlier installer left (its own, flat).
    DeleteKey { hive: Hive, key: String },
    Shortcut { lnk: PathBuf },
    /// Hash every placed file again, from disk.
    VerifyInstalled,
    /// Write the install record (what the uninstaller removes).
    WriteRecord,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub stage: Stage,
    pub side: Side,
    pub op: Op,
    pub units: u64,
}

/// The weight of one system operation, in units (a file's units are its
/// bytes). Small: progress is mostly bytes, as the work is.
pub const OP_UNITS: u64 = 64 * 1024;

pub fn app_exe(dir: &Path) -> PathBuf {
    dir.join(names::APP_EXE)
}

/// The scope's two shortcut files.
pub fn shortcut_paths(scope: Scope, places: &Places) -> (PathBuf, PathBuf) {
    (places.start_menu(scope).join(names::SHORTCUT), places.desktop(scope).join(names::SHORTCUT))
}

/// The Start with Windows command line, exactly as the app writes it
/// (`autostart.rs` command_line).
pub fn run_command(dir: &Path) -> String {
    format!("\"{}\" {}", app_exe(dir).display(), names::STARTUP_ARG)
}

/// The uninstall entry's values.
pub fn uninstall_values(m: &Manifest, req: &InstallRequest) -> Vec<(String, RegValue)> {
    let dir = req.dir.display().to_string();
    let un = format!("\"{}\"", req.dir.join(names::UNINSTALL_EXE).display());
    let sz = |s: &str| RegValue::Sz(s.to_string());
    vec![
        ("DisplayName".into(), sz("VoltGet")),
        ("DisplayVersion".into(), sz(&m.version)),
        ("Publisher".into(), sz("KazeKode")),
        ("DisplayIcon".into(), RegValue::Sz(format!("{},0", app_exe(&req.dir).display()))),
        ("InstallLocation".into(), RegValue::Sz(dir)),
        ("UninstallString".into(), RegValue::Sz(un.clone())),
        ("QuietUninstallString".into(), RegValue::Sz(format!("{un} /S"))),
        ("EstimatedSize".into(), RegValue::Dword((m.total_size() / 1024) as u32)),
        ("NoModify".into(), RegValue::Dword(1)),
        ("NoRepair".into(), RegValue::Dword(1)),
        // Which installer and scope wrote it: what setup and the uninstaller
        // read to keep the scope across updates.
        ("VoltGetInstaller".into(), sz("direct")),
        ("VoltGetScope".into(), sz(req.scope.id())),
    ]
}

/// The plan for `req`. `machine_dir_outside_program_files` decides SecureDir.
pub fn plan(m: &Manifest, req: &InstallRequest, places: &Places) -> Vec<Step> {
    let hive = Hive::from(req.scope);
    let step = |stage, side, op, units| Step { stage, side, op, units };
    let mut s = Vec::new();

    // Core Engine.
    s.push(step(Stage::CoreEngine, Side::Install, Op::CreateDir, OP_UNITS));
    if req.scope == Scope::Machine {
        s.push(step(Stage::CoreEngine, Side::Install, Op::SecureDir, OP_UNITS));
    }
    s.push(step(Stage::CoreEngine, Side::Install, Op::VerifyPayload, m.total_size() / 4));
    let files = |stage: Stage, s: &mut Vec<Step>| {
        for f in m.files.iter().filter(|f| f.stage == stage) {
            s.push(step(stage, Side::Install, Op::PlaceFile { path: f.path.clone() }, f.size.max(1)));
        }
    };
    files(Stage::CoreEngine, &mut s);

    // Network Layer.
    files(Stage::NetworkLayer, &mut s);

    // Browser Integration.
    files(Stage::BrowserIntegration, &mut s);
    s.push(step(Stage::BrowserIntegration, Side::Me, Op::BrowserHosts, OP_UNITS));

    // System Integration.
    files(Stage::SystemIntegration, &mut s);
    s.push(step(
        Stage::SystemIntegration,
        Side::Install,
        Op::SetValues {
            hive,
            key: names::AUMID_KEY.into(),
            values: vec![
                ("DisplayName".into(), RegValue::Sz("VoltGet".into())),
                ("IconUri".into(), RegValue::Sz(req.dir.join(names::ICON).display().to_string())),
            ],
            replace: true,
        },
        OP_UNITS,
    ));
    let (start, desktop) = shortcut_paths(req.scope, places);
    s.push(step(Stage::SystemIntegration, Side::Install, Op::Shortcut { lnk: start }, OP_UNITS));
    if req.desktop_shortcut {
        s.push(step(Stage::SystemIntegration, Side::Install, Op::Shortcut { lnk: desktop }, OP_UNITS));
    }
    if req.start_with_windows {
        s.push(step(
            Stage::SystemIntegration,
            Side::Me,
            Op::SetValues { hive: Hive::User, key: names::RUN_KEY.into(), values: vec![(names::RUN_VALUE.into(), RegValue::Sz(run_command(&req.dir)))], replace: false },
            OP_UNITS,
        ));
    }

    // Final Configuration.
    s.push(step(Stage::FinalConfiguration, Side::Install, Op::VerifyInstalled, m.total_size() / 4));
    s.push(step(Stage::FinalConfiguration, Side::Install, Op::WriteRecord, OP_UNITS));
    // The installer language, where the NSIS installer kept it (SHCTX): read
    // by VoltGet's first launch only if the user never chose one in the app.
    if let Some(lcid) = req.language.filter(|l| lang::by_lcid(*l).is_some()) {
        s.push(step(
            Stage::FinalConfiguration,
            Side::Install,
            Op::SetValues { hive, key: names::VOLTGET_KEY.into(), values: vec![(lang::VALUE.into(), RegValue::Sz(lcid.to_string()))], replace: false },
            OP_UNITS,
        ));
    }
    s.push(step(Stage::FinalConfiguration, Side::Install, Op::SetValues { hive, key: names::UNINSTALL_KEY.into(), values: uninstall_values(m, req), replace: true }, OP_UNITS));
    // The NSIS installer's remembered folder: stale once this one owns the
    // install (it would send a later NSIS build back to a removed folder).
    s.push(step(Stage::FinalConfiguration, Side::Install, Op::DeleteKey { hive, key: names::NSIS_FOLDER_KEY.into() }, OP_UNITS));
    s
}

/// Units per side, to combine two sides' progress into one percentage.
pub fn units(steps: &[Step], side: Option<Side>) -> u64 {
    steps.iter().filter(|s| side.map(|x| s.side == x).unwrap_or(true)).map(|s| s.units).sum()
}

/// Whether a machine folder needs Program Files' protection applied
/// explicitly (it does not inherit it).
pub fn needs_protection(scope: Scope, dir: &Path, places: &Places) -> bool {
    scope == Scope::Machine && !is_within(dir, &places.program_files) && !is_within(dir, &places.program_files_x86)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::payload::{tests::fixture_payload, Payload};

    fn req(scope: Scope, desktop: bool, autostart: bool) -> InstallRequest {
        let places = Places::under(Path::new(r"C:\"));
        InstallRequest { scope, dir: places.default_dir(scope), desktop_shortcut: desktop, start_with_windows: autostart, language: None }
    }

    #[test]
    fn the_installer_language_goes_where_nsis_kept_it_and_nowhere_else() {
        let bytes = fixture_payload("plan-lang", "1.0.0");
        let p = Payload::parse(&bytes).unwrap();
        let places = Places::under(Path::new(r"C:\"));
        let lang_steps = |s: &[Step]| s.iter().filter(|s| matches!(&s.op, Op::SetValues { key, .. } if key == names::VOLTGET_KEY)).cloned().collect::<Vec<_>>();
        for (scope, hive) in [(Scope::User, Hive::User), (Scope::Machine, Hive::Machine)] {
            let mut r = req(scope, false, false);
            assert!(lang_steps(&plan(&p.manifest, &r, &places)).is_empty(), "none chosen: nothing written");
            r.language = Some(1025);
            let steps = plan(&p.manifest, &r, &places);
            let l = lang_steps(&steps);
            assert_eq!(l.len(), 1);
            assert_eq!(l[0].side, Side::Install, "the scope's hive, as SHCTX was");
            assert_eq!(l[0].op, Op::SetValues { hive, key: names::VOLTGET_KEY.into(), values: vec![("InstallerLanguage".into(), RegValue::Sz("1025".into()))], replace: false });
            // Before the uninstall entry, which stays the last registration.
            let at = steps.iter().position(|s| *s == l[0]).unwrap();
            let un = steps.iter().position(|s| matches!(&s.op, Op::SetValues { key, .. } if key == names::UNINSTALL_KEY)).unwrap();
            assert!(at < un);
            // An id outside the installer's languages is never written.
            r.language = Some(1045);
            assert!(lang_steps(&plan(&p.manifest, &r, &places)).is_empty());
        }
        // The value VoltGet reads, from its source: the native app (v1.0.0) and the WebView2 one.
        let native = include_str!("../../../slint-native/src/i18n.rs");
        assert!(native.contains(r#"get_string(r"Software\VoltGet", "InstallerLanguage")"#) && native.contains(r#"get_machine_string(r"Software\VoltGet", "InstallerLanguage")"#));
        let app = include_str!("../../../desktop/src-tauri/src/native.rs");
        assert!(app.contains(r#"get_string("Software\\VoltGet", "InstallerLanguage")"#) && app.contains(r#"get_machine_string("Software\\VoltGet", "InstallerLanguage")"#));
    }

    #[test]
    fn every_stage_has_real_work_in_order() {
        let bytes = fixture_payload("plan", "1.0.0");
        let p = Payload::parse(&bytes).unwrap();
        let places = Places::under(Path::new(r"C:\"));
        let steps = plan(&p.manifest, &req(Scope::User, true, true), &places);
        let stages: Vec<Stage> = steps.iter().map(|s| s.stage).collect();
        let mut sorted = stages.clone();
        sorted.sort();
        assert_eq!(stages, sorted, "stages never interleave");
        for st in Stage::ALL {
            assert!(steps.iter().any(|s| s.stage == st), "{st:?} has work");
        }
        // Each file once, in its stage.
        for f in &p.manifest.files {
            let n = steps.iter().filter(|s| s.op == Op::PlaceFile { path: f.path.clone() }).count();
            assert_eq!(n, 1, "{}", f.path);
            assert!(steps.iter().any(|s| s.stage == f.stage && s.op == Op::PlaceFile { path: f.path.clone() }));
        }
        // The uninstall entry is the last registration: until it exists,
        // nothing claims an installation.
        let last_values = steps.iter().rposition(|s| matches!(&s.op, Op::SetValues { key, .. } if key == names::UNINSTALL_KEY)).unwrap();
        let record = steps.iter().position(|s| s.op == Op::WriteRecord).unwrap();
        let verify = steps.iter().position(|s| s.op == Op::VerifyInstalled).unwrap();
        assert!(verify < record && record < last_values);
    }

    #[test]
    fn the_scope_decides_hive_shortcut_folders_and_protection() {
        let bytes = fixture_payload("plan-scope", "1.0.0");
        let p = Payload::parse(&bytes).unwrap();
        let places = Places::under(Path::new(r"C:\"));
        let user = plan(&p.manifest, &req(Scope::User, true, false), &places);
        let machine = plan(&p.manifest, &req(Scope::Machine, true, false), &places);
        let lnks = |s: &[Step]| s.iter().filter_map(|s| if let Op::Shortcut { lnk } = &s.op { Some(lnk.clone()) } else { None }).collect::<Vec<_>>();
        assert_eq!(lnks(&user), vec![places.start_menu_user.join("VoltGet.lnk"), places.desktop_user.join("VoltGet.lnk")]);
        assert_eq!(lnks(&machine), vec![places.start_menu_common.join("VoltGet.lnk"), places.desktop_public.join("VoltGet.lnk")]);
        let hives = |s: &[Step]| s.iter().filter(|s| s.side == Side::Install).filter_map(|s| if let Op::SetValues { hive, .. } = &s.op { Some(*hive) } else { None }).collect::<Vec<_>>();
        assert!(hives(&user).iter().all(|h| *h == Hive::User));
        assert!(hives(&machine).iter().all(|h| *h == Hive::Machine));
        assert!(machine.iter().any(|s| s.op == Op::SecureDir) && !user.iter().any(|s| s.op == Op::SecureDir));
        assert!(!needs_protection(Scope::Machine, &places.default_dir(Scope::Machine), &places));
        assert!(needs_protection(Scope::Machine, Path::new(r"D:\Apps\VoltGet"), &places));
    }

    #[test]
    fn start_with_windows_is_the_installing_users_own_and_matches_the_app() {
        let bytes = fixture_payload("plan-run", "1.0.0");
        let p = Payload::parse(&bytes).unwrap();
        let places = Places::under(Path::new(r"C:\"));
        for scope in [Scope::User, Scope::Machine] {
            let on = plan(&p.manifest, &req(scope, false, true), &places);
            let run: Vec<&Step> = on.iter().filter(|s| matches!(&s.op, Op::SetValues { key, .. } if key == names::RUN_KEY)).collect();
            assert_eq!(run.len(), 1);
            assert_eq!(run[0].side, Side::Me, "never the helper's HKCU");
            if let Op::SetValues { hive, values, replace, .. } = &run[0].op {
                assert_eq!(*hive, Hive::User);
                assert!(!replace, "only VoltGet's value, never the Run key");
                assert_eq!(values[0].1, RegValue::Sz(format!("\"{}\" --startup", places.default_dir(scope).join("VoltGet.exe").display())));
            }
            let off = plan(&p.manifest, &req(scope, false, false), &places);
            assert!(!off.iter().any(|s| matches!(&s.op, Op::SetValues { key, .. } if key == names::RUN_KEY)), "off: nothing written");
            assert!(off.iter().filter(|s| matches!(s.op, Op::Shortcut { .. })).count() == 1, "no desktop shortcut when not chosen");
        }
        // The app's own format, from its source.
        let app = include_str!("../../../desktop/src-tauri/src/autostart.rs");
        assert!(app.contains(r#"format!("\"{}\" {STARTUP}", exe.display())"#) && app.contains(r#"pub const STARTUP: &str = "--startup";"#));
        assert!(app.contains(r#"pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";"#) && app.contains(r#"pub const VALUE: &str = "VoltGet";"#));
    }

    #[test]
    fn progress_units_are_bytes_and_fixed_weights() {
        let bytes = fixture_payload("plan-units", "1.0.0");
        let p = Payload::parse(&bytes).unwrap();
        let places = Places::under(Path::new(r"C:\"));
        let steps = plan(&p.manifest, &req(Scope::Machine, false, true), &places);
        let files: u64 = steps.iter().filter(|s| matches!(s.op, Op::PlaceFile { .. })).map(|s| s.units).sum();
        assert_eq!(files, p.manifest.total_size());
        assert_eq!(units(&steps, None), units(&steps, Some(Side::Install)) + units(&steps, Some(Side::Me)));
        // The toast identity matches what the app looks for.
        let toast = include_str!("../../../desktop/src-tauri/src/toast.rs");
        assert!(toast.contains(&format!("pub const AUMID_KEY: &str = r\"{}\";", names::AUMID_KEY)));
    }
}
