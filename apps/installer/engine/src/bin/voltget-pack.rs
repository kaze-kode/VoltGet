// SPDX-License-Identifier: AGPL-3.0-only
//! Build the setup's payload from a folder laid out as the install folder.
//!
//! ```text
//! voltget-pack --input <dir> --version <x.y.z> --out <payload.bin> [--level 19]
//! ```
//!
//! The version is the release's one authority (the app's Cargo.toml, passed
//! by scripts/build-setup.mjs); the packer refuses unless `VoltGet.exe`'s own
//! version resource says the same, so the setup, the app, the uninstall
//! entry and the install record can never disagree. It also refuses any file
//! it cannot place in an install stage.

use std::path::PathBuf;

use voltget_installer::payload::{pack, Payload};
use voltget_installer::Stage;

fn arg(args: &[String], name: &str) -> Option<String> {
    args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned()
}

fn exe_version(path: &std::path::Path) -> Option<String> {
    use windows_sys::Win32::Storage::FileSystem::{GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW, VS_FIXEDFILEINFO};
    let w: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().chain(Some(0)).collect();
    let size = unsafe { GetFileVersionInfoSizeW(w.as_ptr(), std::ptr::null_mut()) };
    if size == 0 {
        return None;
    }
    let mut buf = vec![0u8; size as usize];
    if unsafe { GetFileVersionInfoW(w.as_ptr(), 0, size, buf.as_mut_ptr() as _) } == 0 {
        return None;
    }
    let root: Vec<u16> = "\\".encode_utf16().chain(Some(0)).collect();
    let mut p: *mut core::ffi::c_void = std::ptr::null_mut();
    let mut len = 0u32;
    if unsafe { VerQueryValueW(buf.as_ptr() as _, root.as_ptr(), &mut p, &mut len) } == 0 || p.is_null() {
        return None;
    }
    let info = unsafe { &*(p as *const VS_FIXEDFILEINFO) };
    Some(format!("{}.{}.{}", info.dwFileVersionMS >> 16, info.dwFileVersionMS & 0xffff, info.dwFileVersionLS >> 16))
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let (Some(input), Some(version), Some(out)) = (arg(&args, "--input"), arg(&args, "--version"), arg(&args, "--out")) else {
        eprintln!("usage: voltget-pack --input <dir> --version <x.y.z> --out <payload.bin> [--level 19]");
        std::process::exit(2);
    };
    let level: i32 = arg(&args, "--level").and_then(|l| l.parse().ok()).unwrap_or(19);
    let input = PathBuf::from(input);
    let core = version.split('-').next().unwrap_or(&version).to_string();
    match exe_version(&input.join("VoltGet.exe")) {
        Some(v) if v == core => {}
        Some(v) => {
            eprintln!("voltget-pack: VoltGet.exe says version {v}, the release is {version}: refusing to package a mismatch");
            std::process::exit(1);
        }
        None if args.iter().any(|a| a == "--allow-unversioned") => {}
        None => {
            eprintln!("voltget-pack: VoltGet.exe has no version resource");
            std::process::exit(1);
        }
    }
    let bytes = match pack(&input, &version, level) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("voltget-pack: {e}");
            std::process::exit(1);
        }
    };
    let p = Payload::parse(&bytes).expect("a payload just built parses");
    p.verify_all().expect("a payload just built verifies");
    std::fs::write(&out, &bytes).unwrap_or_else(|e| {
        eprintln!("voltget-pack: writing {out}: {e}");
        std::process::exit(1);
    });
    println!("voltget-pack: {} files, {} bytes installed, {} bytes packed, version {}", p.manifest.files.len(), p.manifest.total_size(), bytes.len(), p.manifest.version);
    for s in Stage::ALL {
        let files: Vec<&str> = p.manifest.files.iter().filter(|f| f.stage == s).map(|f| f.path.as_str()).collect();
        let n = files.len();
        let shown = if n > 4 { format!("{} … ({n} files)", files[..3].join(", ")) } else { files.join(", ") };
        println!("  {:<20} {}", s.label(), shown);
    }
}
