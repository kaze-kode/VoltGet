// SPDX-License-Identifier: AGPL-3.0-only
//! Builds VoltGet Setup's window and embeds what it installs.
//!
//! * `ui/setup.slint`: the window, compiled ahead of time into Rust (no
//!   interpreter, no web view). Its fonts are the native app's Inter TTFs
//!   (`apps/slint-native/ui/fonts`), its icons Lucide's (`ui/icons`), its
//!   logo the official `assets/brand/voltget-logo-horizontal.svg` with the
//!   viewBox cropped to the artwork (`ui/voltget-logo.svg`).
//! * `payload.bin`: `VOLTGET_SETUP_PAYLOAD` (built by `voltget-pack`). Without
//!   it the setup builds, and says at start that it has nothing to install.
//! * The setup's icon, manifest (`windows.manifest`: asInvoker, common
//!   controls v6, per-monitor DPI) and version resource: the payload's
//!   version (one authority, checked by the packer against VoltGet.exe).

use std::path::PathBuf;

fn main() {
    let here = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let repo = here.join("../../..").canonicalize().unwrap();
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());

    // ── payload ──
    println!("cargo:rerun-if-env-changed=VOLTGET_SETUP_PAYLOAD");
    let version = match std::env::var("VOLTGET_SETUP_PAYLOAD") {
        Ok(p) if !p.is_empty() => {
            println!("cargo:rerun-if-changed={p}");
            let bytes = std::fs::read(&p).unwrap_or_else(|e| panic!("VOLTGET_SETUP_PAYLOAD {p}: {e}"));
            let v = payload_version(&bytes).unwrap_or_else(|| panic!("{p} is not a VoltGet payload"));
            std::fs::write(out.join("payload.bin"), &bytes).unwrap();
            v
        }
        _ => {
            std::fs::write(out.join("payload.bin"), b"").unwrap();
            "0.0.0".to_string()
        }
    };
    println!("cargo:rustc-env=VOLTGET_PAYLOAD_VERSION={version}");

    // ── the window ──
    slint_build::compile_with_config("ui/setup.slint", slint_build::CompilerConfiguration::new()).expect("the setup window compiles");

    // ── icon, manifest, version ──
    // asInvoker, explicitly: the in-app updater starts this with
    // CreateProcess, which a requireAdministrator manifest would refuse
    // (error 740); elevation is the program's own request, for all users only.
    let fwd = |p: &std::path::Path| p.to_string_lossy().replace('\\', "/");
    let icon = repo.join("assets/brand/voltget.ico");
    let manifest = here.join("windows.manifest");
    println!("cargo:rerun-if-changed={}", icon.display());
    println!("cargo:rerun-if-changed={}", manifest.display());
    let rc = format!(
        r#"#include <winver.h>
1 ICON "{icon}"
1 24 "{manifest}"
VS_VERSION_INFO VERSIONINFO
FILEVERSION {commas}
PRODUCTVERSION {commas}
FILEOS VOS_NT_WINDOWS32
FILETYPE VFT_APP
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904b0"
    BEGIN
      VALUE "Comments", "KazeKode - Engineered to Flow."
      VALUE "CompanyName", "KazeKode"
      VALUE "FileDescription", "VoltGet Setup"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "VoltGet-Setup"
      VALUE "LegalCopyright", "Copyright (c) 2026 KazeKode"
      VALUE "OriginalFilename", "VoltGet-Setup.exe"
      VALUE "ProductName", "VoltGet"
      VALUE "ProductVersion", "{product}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#,
        icon = fwd(&icon),
        manifest = fwd(&manifest),
        commas = version_commas(&version),
        product = build_id().map_or(version.clone(), |id| format!("{version} (build {id})")),
    );
    std::fs::write(out.join("setup.rc"), rc).unwrap();
    embed_resource::compile(out.join("setup.rc"), embed_resource::NONE).manifest_required().unwrap();
    // Run elevated from the Downloads folder, the setup's static imports
    // resolve from System32 only, never from beside it (SEC-07);
    // scripts/check-setup-binaries.py checks the flag.
    println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
}

/// "1.2.3" or "1.2.3-rc.1" as the resource's "1,2,3,0".
fn version_commas(version: &str) -> String {
    let core = version.split(['-', '+']).next().unwrap_or(version);
    let mut parts: Vec<u16> = core.split('.').map(|p| p.parse().unwrap_or(0)).collect();
    parts.resize(4, 0);
    parts.iter().map(u16::to_string).collect::<Vec<_>>().join(",")
}

/// The manifest's version, read the way the engine does (format in
/// engine/src/payload.rs).
fn payload_version(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 12 || &bytes[..8] != b"VGPAYLD1" {
        return None;
    }
    let len = u32::from_le_bytes(bytes[8..12].try_into().ok()?) as usize;
    let json = std::str::from_utf8(bytes.get(12..12 + len)?).ok()?;
    let at = json.find("\"version\":\"")? + 11;
    let end = json[at..].find('"')? + at;
    let v = &json[at..end];
    v.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-').then(|| v.to_string())
}

/// `VOLTGET_BUILD_ID` (build-setup.mjs: the source commit), or nothing: which
/// candidate of the version this is. As crates/voltget-versioninfo has it.
fn build_id() -> Option<String> {
    println!("cargo:rerun-if-env-changed=VOLTGET_BUILD_ID");
    let id = std::env::var("VOLTGET_BUILD_ID").ok().filter(|id| !id.is_empty())?;
    assert!(id.len() <= 40 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'), "VOLTGET_BUILD_ID is not a build id: {id:?}");
    Some(id)
}
