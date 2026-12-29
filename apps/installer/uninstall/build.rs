// SPDX-License-Identifier: AGPL-3.0-only
//! uninstall.exe's manifest: asInvoker (an all-users removal elevates itself,
//! through UAC, only for the machine part) and Common Controls v6 for its
//! dialogs. The same manifest as the setup's.

fn main() {
    let manifest = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("../setup/windows.manifest");
    println!("cargo:rerun-if-changed={}", manifest.display());
    println!("cargo:rustc-link-arg-bins=/MANIFEST:EMBED");
    // Its static imports resolve from System32 only, never from its own
    // folder (SEC-07); scripts/check-setup-binaries.py checks the flag.
    println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
    let path = manifest.canonicalize().unwrap().display().to_string();
    println!("cargo:rustc-link-arg-bins=/MANIFESTINPUT:{}", path.strip_prefix(r"\\?\").unwrap_or(&path));
    // Who made it and which release it is part of (round 105: it alone of
    // VoltGet's programs said neither, in its properties and in Task
    // Manager). The release's version, not this workspace's own.
    let core = manifest.parent().unwrap().join("../../../Cargo.toml");
    println!("cargo:rerun-if-changed={}", core.display());
    let toml = std::fs::read_to_string(&core).unwrap();
    let table = &toml[toml.find("[workspace.package]").expect("the release's version table")..];
    let version = table.lines().find_map(|l| l.strip_prefix("version = \"")?.split('"').next()).expect("the release's version");
    voltget_versioninfo::embed_version(
        &voltget_versioninfo::Executable { description: "VoltGet Uninstaller", internal_name: "uninstall", original_filename: "uninstall.exe" },
        version,
    );
}
