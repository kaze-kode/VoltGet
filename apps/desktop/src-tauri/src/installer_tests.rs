// SPDX-License-Identifier: AGPL-3.0-only
//! What the installer promises, checked in its configuration and hooks: it
//! installs per machine (Program Files, UAC), replaces an earlier per-user
//! install without leaving a second copy, and removes VoltGet's staging
//! folders on other volumes only when the user asks for the data to go. It
//! installs WebView2 from the embedded bootstrapper and says why when it
//! cannot, keeps Repair and Modify off on purpose, and gives the setup and
//! every executable the same version information.

const HOOKS: &str = include_str!("../installer/hooks.nsh");
const CONF: &str = include_str!("../tauri.conf.json");

fn nsis() -> serde_json::Value {
    let conf: serde_json::Value = serde_json::from_str(CONF).expect("tauri.conf.json parses");
    conf["bundle"]["windows"]["nsis"].clone()
}

fn section<'a>(name: &str) -> &'a str {
    let start = HOOKS.find(&format!("!macro {name}")).unwrap_or_else(|| panic!("no {name}"));
    let rest = &HOOKS[start..];
    &rest[..rest.find("!macroend").expect("closed")]
}

#[test]
fn it_installs_per_machine_with_its_own_artwork() {
    let n = nsis();
    assert_eq!(n["installMode"], "perMachine", "Program Files, with UAC");
    for (key, size) in [("headerImage", (150, 57)), ("sidebarImage", (164, 314))] {
        let rel = n[key].as_str().unwrap_or_else(|| panic!("no {key}"));
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(rel);
        let bmp = std::fs::read(&path).unwrap_or_else(|_| panic!("{} is missing", path.display()));
        // A BMP: "BM", then the width and height in the info header.
        assert_eq!(&bmp[..2], b"BM", "{key} is a BMP");
        let w = i32::from_le_bytes(bmp[18..22].try_into().unwrap());
        let h = i32::from_le_bytes(bmp[22..26].try_into().unwrap()).abs();
        assert_eq!((w, h), size, "{key} is the size MUI draws");
        assert_eq!(u16::from_le_bytes(bmp[28..30].try_into().unwrap()), 24, "{key} is 24-bit");
    }
}

#[test]
fn what_belongs_to_the_installation_is_written_per_machine() {
    let post = section("NSIS_HOOK_POSTINSTALL");
    assert!(post.contains(r#"WriteRegStr SHCTX "Software\VoltGet" "InstallerLanguage""#));
    assert!(!post.contains("WriteRegStr HKCU"), "an elevated installer's HKCU may be another user's");
}

#[test]
fn an_earlier_per_user_install_is_replaced_not_duplicated() {
    let pre = section("NSIS_HOOK_PREINSTALL");
    assert!(pre.contains(r#"ReadRegStr $R8 HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\VoltGet" "UninstallString""#));
    // Its uninstaller, in update mode: files and entry go, the app data and
    // the user's registrations stay (the new copy repairs their paths).
    assert!(pre.contains(r#"/S /UPDATE _?=$R9"#), "the old copy is removed in update mode");
    assert!(pre.contains(r#"DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\VoltGet""#));
    // Its shortcuts would point at the removed copy.
    assert!(pre.contains("SetShellVarContext current") && pre.contains(r#"Delete "$SMPROGRAMS\VoltGet.lnk""#));
    assert!(pre.trim_end().ends_with("${EndIf}") && pre.contains("SetShellVarContext all"), "the per-machine context is restored");
    // It never touches the app data.
    assert!(!pre.contains("RmDir /r") && !pre.contains("RMDir /r"));
}

#[test]
fn staging_on_other_volumes_goes_only_when_the_user_deletes_the_data() {
    let pre = section("NSIS_HOOK_PREUNINSTALL");
    assert!(pre.contains("${If} $DeleteAppDataCheckboxState = 1"), "only when the user ticks it");
    assert!(pre.contains("${AndIf} $UpdateMode <> 1"), "never in an update");
    // The folder the Core keeps its list in: Tauri's app data folder
    // (Roaming) + "state", exactly as the app builds it. The hook once named
    // the Local folder, where nothing is written, and removed nothing.
    assert!(pre.contains(r#""$INSTDIR\voltget-cli.exe" remove-staging --data "$APPDATA\com.voltget.desktop\state""#));
    let app = include_str!("lib.rs");
    assert!(app.contains("let app_data = app.path().app_data_dir()?;") && app.contains(r#"let state_dir = app_data.join("state");"#), "the state folder moved; move the hook with it");
    assert!(include_str!("../tauri.conf.json").contains(r#""identifier": "com.voltget.desktop""#), "the app data folder is named after the identifier");
    // Before the uninstall section deletes the command line itself.
    assert!(HOOKS.find("NSIS_HOOK_PREUNINSTALL").unwrap() < HOOKS.find("NSIS_HOOK_POSTUNINSTALL").unwrap());
}

#[test]
fn an_uninstall_removes_the_per_machine_values_and_the_old_per_user_ones() {
    let post = section("NSIS_HOOK_POSTUNINSTALL");
    for line in [
        r#"DeleteRegValue SHCTX "Software\VoltGet" "InstallerLanguage""#,
        r#"DeleteRegValue HKCU "Software\VoltGet" "InstallerLanguage""#,
        r#"DeleteRegKey SHCTX "Software\VoltGet\VoltGet""#,
    ] {
        assert!(post.contains(line), "missing: {line}");
    }
}

fn conf() -> serde_json::Value {
    serde_json::from_str(CONF).expect("tauri.conf.json parses")
}

#[test]
fn webview2_comes_from_the_embedded_evergreen_bootstrapper() {
    // Embedded: nothing is fetched to start the Runtime's installation, and
    // with the Runtime present nothing runs at all (Tauri checks first). The
    // full offline Runtime is not bundled into the normal installer.
    let mode = &conf()["bundle"]["windows"]["webviewInstallMode"];
    assert_eq!(mode["type"], "embedBootstrapper");
    assert_ne!(mode["silent"], false, "the bootstrapper runs silently inside setup");
    assert!(conf()["bundle"]["windows"]["nsis"].get("webviewInstallMode").is_none());
}

/// The installer's languages (tauri.conf.json) as Windows language ids.
fn installer_lcids() -> Vec<u32> {
    let ids = [
        ("English", 1033),
        ("Arabic", 1025),
        ("French", 1036),
        ("German", 1031),
        ("Spanish", 1034),
        ("PortugueseBR", 1046),
        ("Italian", 1040),
        ("Turkish", 1055),
        ("Russian", 1049),
        ("Ukrainian", 1058),
        ("Dutch", 1043),
        ("Vietnamese", 1066),
        ("Japanese", 1041),
        ("Korean", 1042),
        ("SimpChinese", 2052),
        ("TradChinese", 1028),
    ];
    nsis()["languages"]
        .as_array()
        .expect("languages")
        .iter()
        .map(|l| {
            let name = l.as_str().unwrap();
            ids.iter().find(|(n, _)| *n == name).unwrap_or_else(|| panic!("no id for installer language {name}")).1
        })
        .collect()
}

#[test]
fn a_failed_webview2_install_explains_itself_in_every_installer_language() {
    let lang_lines: Vec<&str> = HOOKS.lines().filter(|l| l.starts_with("LangString voltgetWebView2Failed ")).collect();
    for id in installer_lcids() {
        let line = lang_lines
            .iter()
            .find(|l| l.starts_with(&format!("LangString voltgetWebView2Failed {id} ")))
            .unwrap_or_else(|| panic!("no WebView2 message for language {id}"));
        assert!(line.contains("VoltGet") && line.contains("WebView2"), "{id}: {line}");
        assert!(line.contains("$\\r$\\n"), "{id}: paragraphs");
    }
    // English last: the template's VIAddVersionKey lines name no language
    // and go to whichever language was named last.
    assert!(lang_lines.last().unwrap().starts_with("LangString voltgetWebView2Failed 1033 "));
    let failed = &HOOKS[HOOKS.find("Function .onInstFailed").expect("the hook defines .onInstFailed")..];
    let failed = &failed[..failed.find("FunctionEnd").unwrap()];
    assert!(failed.contains(r#"MessageBox MB_ICONSTOP|MB_OK "$(voltgetWebView2Failed)" /SD IDOK"#), "silent installs are not held up");
    assert!(failed.contains(r#""0.0.0.0""#) && failed.contains("HKCU"), "the same Runtime checks as Tauri's, and Microsoft's not-installed marker");
    // No bidi control characters sneak into the translations.
    assert!(!HOOKS.chars().any(|c| matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')));
    // NSIS reads the file as UTF-8 only with a BOM.
    assert!(HOOKS.starts_with('\u{feff}'), "hooks.nsh must start with a UTF-8 BOM");
}

#[test]
fn repair_and_modify_stay_unavailable_on_purpose() {
    // Tauri registers NoModify and NoRepair; the hooks say why they stay and
    // what repairs VoltGet instead, and nothing turns them back on.
    assert!(HOOKS.contains("NoModify=1 and NoRepair=1"));
    assert!(HOOKS.contains("Add/Reinstall components") && HOOKS.contains("Repair All"));
    assert!(!HOOKS.contains(r#""NoRepair" "0""#) && !HOOKS.contains(r#""NoModify" "0""#));
    assert!(!HOOKS.contains("ModifyPath"), "no Modify entry pointing at a setup file that is not kept");
}

#[test]
fn every_voltget_executable_carries_the_same_version_info() {
    let c = conf();
    // The CLI and the host (voltget-versioninfo) match what tauri-build puts
    // in VoltGet.exe and the template puts in the setup.
    assert_eq!(c["productName"], voltget_versioninfo::PRODUCT);
    assert_eq!(c["bundle"]["publisher"], voltget_versioninfo::COMPANY);
    assert_eq!(c["bundle"]["copyright"], voltget_versioninfo::COPYRIGHT);
    // The setup's CompanyName, from the hooks.
    assert!(HOOKS.contains(&format!(r#"VIAddVersionKey /LANG=1033 "CompanyName" "{}""#, voltget_versioninfo::COMPANY)));
    assert!(HOOKS.contains(r#"VIAddVersionKey /LANG=1033 "OriginalFilename" "VoltGet_${VOLTGET_SETUP_VERSION}_x64-setup.exe""#));
    // VoltGet.exe's two fields tauri-build leaves out.
    let manifest = include_str!("../Cargo.toml");
    let main = c["mainBinaryName"].as_str().unwrap();
    assert!(manifest.contains(&format!("InternalName = \"{main}\"")));
    assert!(manifest.contains(&format!("OriginalFilename = \"{main}.exe\"")));
}

#[test]
fn the_setup_reads_this_crates_version() {
    // hooks.nsh takes the first `version = "` line of Cargo.toml, before the
    // template defines VERSION: that line must be the package's version.
    let manifest = include_str!("../Cargo.toml");
    let first = manifest.lines().find(|l| l.contains("version = \"")).expect("a version line");
    assert_eq!(first.trim(), format!("version = \"{}\"", env!("CARGO_PKG_VERSION")));
}
