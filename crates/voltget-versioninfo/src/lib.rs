// SPDX-License-Identifier: AGPL-3.0-only
//! The Windows VERSIONINFO resource VoltGet's own executables carry.
//!
//! Called from a binary crate's `build.rs`. Every executable gets the same
//! company, product and copyright, and its own description, internal name
//! and file name. The version is the crate's `CARGO_PKG_VERSION`, which for
//! every VoltGet crate is `[workspace.package] version` — the one release
//! number (`scripts/version.js`); nothing here repeats it.
//!
//! The app itself (`VoltGet.exe`) gets its resource from `tauri-build`, from
//! the same product name, publisher and copyright in `tauri.conf.json`; the
//! shell's tests hold the two to the constants below.

use std::path::PathBuf;

/// `CompanyName` on every VoltGet executable.
pub const COMPANY: &str = "KazeKode";
/// `ProductName` on every VoltGet executable.
pub const PRODUCT: &str = "VoltGet";
/// `LegalCopyright` on every VoltGet executable.
pub const COPYRIGHT: &str = "Copyright (c) 2026 KazeKode";
/// `Comments` on every VoltGet executable.
pub const COMMENTS: &str = "KazeKode - Engineered to Flow.";

/// What distinguishes one executable from another.
#[derive(Debug, Clone, Copy)]
pub struct Executable<'a> {
    /// `FileDescription`: what Task Manager and the file's properties call it.
    pub description: &'a str,
    /// `InternalName`: the module name, without extension.
    pub internal_name: &'a str,
    /// `OriginalFilename`: the name it ships under.
    pub original_filename: &'a str,
}

/// `major,minor,patch,0` for the fixed-size part of the resource.
///
/// A pre-release or build suffix (`1.2.3-rc.1`) is dropped there; the string
/// fields keep the full version.
pub fn numeric_version(version: &str) -> Option<String> {
    let core = version.split(['-', '+']).next()?;
    let parts: Vec<u16> = core.split('.').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    match parts.as_slice() {
        [a, b, c] => Some(format!("{a},{b},{c},0")),
        _ => None,
    }
}

/// A resource-script string literal: quotes doubled, nothing else special.
fn rc_str(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

/// `ProductVersion`: the version, and which build of it this is. Several
/// candidates of one version exist before a release; the installer build
/// (`apps/installer/scripts/build-setup.mjs`) sets `VOLTGET_BUILD_ID` to the
/// source commit, so a file's properties say which one it is. Without it, the
/// version alone. `FileVersion` and the numbers stay the version.
pub fn product_version(version: &str, build_id: Option<&str>) -> Result<String, String> {
    match build_id.filter(|id| !id.is_empty()) {
        None => Ok(version.to_string()),
        Some(id) if id.len() <= 40 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') => Ok(format!("{version} (build {id})")),
        Some(id) => Err(format!("not a build id: {id:?}")),
    }
}

/// The resource script for `exe` at `version`.
pub fn resource_script(exe: &Executable<'_>, version: &str, product_version: &str) -> Result<String, String> {
    let numeric = numeric_version(version).ok_or_else(|| format!("not a release version: {version:?}"))?;
    let fields = [
        ("Comments", COMMENTS),
        ("CompanyName", COMPANY),
        ("FileDescription", exe.description),
        ("FileVersion", version),
        ("InternalName", exe.internal_name),
        ("LegalCopyright", COPYRIGHT),
        ("OriginalFilename", exe.original_filename),
        ("ProductName", PRODUCT),
        ("ProductVersion", product_version),
    ];
    let mut values = String::new();
    for (k, v) in fields {
        values.push_str(&format!("            VALUE {}, {}\n", rc_str(k), rc_str(v)));
    }
    // Numbers instead of winver.h's names, so the script needs no SDK
    // include path: VS_FF_* none, VOS_NT_WINDOWS32, VFT_APP.
    Ok(format!(
        "1 VERSIONINFO\n\
         FILEVERSION {numeric}\n\
         PRODUCTVERSION {numeric}\n\
         FILEFLAGSMASK 0x3F\n\
         FILEFLAGS 0x0\n\
         FILEOS 0x40004\n\
         FILETYPE 0x1\n\
         FILESUBTYPE 0x0\n\
         BEGIN\n    \
             BLOCK \"StringFileInfo\"\n    \
             BEGIN\n        \
                 BLOCK \"040904B0\"\n        \
                 BEGIN\n\
         {values}        \
                 END\n    \
             END\n    \
             BLOCK \"VarFileInfo\"\n    \
             BEGIN\n        \
                 VALUE \"Translation\", 0x409, 1200\n    \
             END\n\
         END\n"
    ))
}

/// From `build.rs`: compile and link the resource for `exe`.
///
/// Does nothing when the target is not Windows.
pub fn embed(exe: &Executable<'_>) {
    embed_version(exe, &std::env::var("CARGO_PKG_VERSION").expect("cargo sets CARGO_PKG_VERSION"));
}

/// [`embed`], for a program whose crate has another version than the release
/// it is part of (the uninstaller, in the installer's own workspace).
pub fn embed_version(exe: &Executable<'_>, version: &str) {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=VOLTGET_BUILD_ID");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let product = product_version(version, std::env::var("VOLTGET_BUILD_ID").ok().as_deref()).unwrap_or_else(|e| panic!("VOLTGET_BUILD_ID: {e}"));
    let script = resource_script(exe, version, &product).unwrap_or_else(|e| panic!("VERSIONINFO: {e}"));
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("cargo sets OUT_DIR")).join("versioninfo.rc");
    std::fs::write(&out, script).expect("write the resource script");
    embed_resource::compile(&out, embed_resource::NONE)
        .manifest_optional()
        .unwrap_or_else(|e| panic!("VERSIONINFO: {e}"));
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: Executable<'static> = Executable {
        description: "VoltGet Browser Native Messaging Host",
        internal_name: "voltget-nm-host",
        original_filename: "voltget-nm-host.exe",
    };

    #[test]
    fn the_numeric_version_is_major_minor_patch_zero() {
        assert_eq!(numeric_version("0.1.0").as_deref(), Some("0,1,0,0"));
        assert_eq!(numeric_version("12.34.56").as_deref(), Some("12,34,56,0"));
        assert_eq!(numeric_version("1.2.3-rc.1").as_deref(), Some("1,2,3,0"));
        assert_eq!(numeric_version("1.2"), None);
        assert_eq!(numeric_version("1.2.x"), None);
        assert_eq!(numeric_version("70000.0.0"), None, "each part must fit the resource's 16 bits");
    }

    #[test]
    fn the_script_carries_every_field_windows_shows() {
        let rc = resource_script(&HOST, "0.1.0", "0.1.0").unwrap();
        for line in [
            "FILEVERSION 0,1,0,0",
            "PRODUCTVERSION 0,1,0,0",
            r#"VALUE "Comments", "KazeKode - Engineered to Flow.""#,
            r#"VALUE "CompanyName", "KazeKode""#,
            r#"VALUE "ProductName", "VoltGet""#,
            r#"VALUE "FileVersion", "0.1.0""#,
            r#"VALUE "ProductVersion", "0.1.0""#,
            r#"VALUE "FileDescription", "VoltGet Browser Native Messaging Host""#,
            r#"VALUE "InternalName", "voltget-nm-host""#,
            r#"VALUE "OriginalFilename", "voltget-nm-host.exe""#,
            r#"VALUE "LegalCopyright", "Copyright (c) 2026 KazeKode""#,
            r#"VALUE "Translation", 0x409, 1200"#,
        ] {
            assert!(rc.contains(line), "missing {line:?} in\n{rc}");
        }
    }

    #[test]
    fn quotes_are_escaped_and_bad_versions_refused() {
        let odd = Executable { description: r#"say "hi""#, ..HOST };
        assert!(resource_script(&odd, "1.0.0", "1.0.0").unwrap().contains(r#""say ""hi""""#));
        assert!(resource_script(&HOST, "not.a.version", "1.0.0").is_err());
    }

    #[test]
    fn the_product_version_names_the_build_and_the_file_version_stays_the_version() {
        assert_eq!(product_version("1.0.0", None).unwrap(), "1.0.0");
        assert_eq!(product_version("1.0.0", Some("")).unwrap(), "1.0.0");
        let named = product_version("1.0.0", Some("637eaf5a")).unwrap();
        assert_eq!(named, "1.0.0 (build 637eaf5a)");
        for bad in ["a b", "a\"b", "a\nb", &"a".repeat(41)] {
            assert!(product_version("1.0.0", Some(bad)).is_err(), "{bad:?}");
        }
        let rc = resource_script(&HOST, "1.0.0", &named).unwrap();
        assert!(rc.contains(r#"VALUE "FileVersion", "1.0.0""#) && rc.contains(r#"VALUE "ProductVersion", "1.0.0 (build 637eaf5a)""#), "{rc}");
    }
}
