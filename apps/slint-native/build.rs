// SPDX-License-Identifier: AGPL-3.0-only
fn main() {
    // Every window is compiled ahead of time into Rust: no interpreter, no
    // runtime parsing of .slint files.
    let config = slint_build::CompilerConfiguration::new().with_style("fluent".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("the Slint UI compiles");
    // Windows' own, for a Windows target only (a Linux build made on Windows
    // would hand the resource to the Linux linker).
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    // Icon, version information and the manifest (common controls v6,
    // per-monitor DPI, long paths) — what tauri-build gave VoltGet.exe.
    // The version resource is Cargo.toml's version, so it cannot drift from
    // the release that voltget-pack checks it against.
    println!("cargo:rerun-if-changed=res/voltget.rc");
    println!("cargo:rerun-if-changed=res/voltget.manifest");
    println!("cargo:rerun-if-changed=res/voltget.ico");
    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let res = std::path::Path::new(&std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("res");
    let rc = std::fs::read_to_string(res.join("voltget.rc")).unwrap();
    let rc = rc
        .replace("@VG_VERSION_COMMAS@", &version_commas(&version))
        .replace("@VG_VERSION@", &version)
        .replace("@VG_PRODUCT_VERSION@", &build_id().map_or(version.clone(), |id| format!("{version} (build {id})")))
        .replace("@VG_RES@", &res.to_string_lossy().replace('\\', "/"));
    let out = std::path::Path::new(&std::env::var("OUT_DIR").unwrap()).join("voltget.rc");
    std::fs::write(&out, rc).unwrap();
    embed_resource::compile(&out, embed_resource::NONE).manifest_required().unwrap();
    // Static imports from System32 only (audit run 3, F4): the loader never
    // takes a DLL from beside VoltGet.exe, such as a dwmapi.dll left in an
    // install folder. Nothing VoltGet ships sits there.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
    }
}

/// "1.2.3" or "1.2.3-rc.1" as the resource's "1,2,3,0".
fn version_commas(version: &str) -> String {
    let core = version.split(['-', '+']).next().unwrap_or(version);
    let mut parts: Vec<u16> = core.split('.').map(|p| p.parse().expect("a numeric version")).collect();
    parts.resize(4, 0);
    parts.iter().map(u16::to_string).collect::<Vec<_>>().join(",")
}

/// `VOLTGET_BUILD_ID` (build-setup.mjs: the source commit), or nothing: which
/// candidate of the version this is. As crates/voltget-versioninfo has it.
fn build_id() -> Option<String> {
    println!("cargo:rerun-if-env-changed=VOLTGET_BUILD_ID");
    let id = std::env::var("VOLTGET_BUILD_ID").ok().filter(|id| !id.is_empty())?;
    assert!(id.len() <= 40 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'), "VOLTGET_BUILD_ID is not a build id: {id:?}");
    Some(id)
}
