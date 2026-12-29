// SPDX-License-Identifier: AGPL-3.0-only
//! The Windows VERSIONINFO this executable carries (voltget-versioninfo).

fn main() {
    voltget_versioninfo::embed(&voltget_versioninfo::Executable {
        description: "VoltGet Browser Native Messaging Host",
        internal_name: "voltget-nm-host",
        // The name it ships under, beside VoltGet.exe (stage-sidecars.mjs).
        original_filename: "voltget-nm-host.exe",
    });
    // Static imports from System32 only (audit run 3, F4): never a DLL from
    // beside the host in the install folder.
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
    }
}
