// SPDX-License-Identifier: AGPL-3.0-only
//! VoltGet's native desktop app: Slint windows (software renderer) over the
//! unchanged engine, through `voltget-app-api::VoltGetCore` only.
#![windows_subsystem = "windows"]

slint::include_modules!();

mod add;
mod aside;
mod automation;
mod autostart;
mod batch;
mod brand;
mod bridge;
mod browser;
mod chime;
mod columns;
mod commands;
mod clipboard;
#[cfg(target_os = "linux")]
#[path = "clipwatch_linux.rs"]
mod clipwatch;
mod about;
mod app;
mod error;
mod folders;
mod fonts;
#[cfg(windows)]
mod frame;
#[cfg(not(windows))]
#[path = "frame_linux.rs"]
mod frame;
mod help;
mod hkcu;
mod i18n;
mod invite;
mod known;
mod launch;
mod login;
mod mainwin;
mod menus;
mod mnemonic;
mod model;
mod modelsync;
mod notice;
mod notify;
mod dates;
mod options;
mod pausing;
mod prefs;
mod present;
mod progress;
mod props;
mod protocol;
mod refresh;
mod routes;
mod shellops;
mod speed;
mod speedlimit;
mod support;
mod tags;
#[cfg(windows)]
mod single;
#[cfg(not(windows))]
#[path = "single_linux.rs"]
mod single;
#[cfg(windows)]
mod toast;
#[cfg(not(windows))]
#[path = "toast_linux.rs"]
mod toast;
mod toolbar;
mod tools;
mod torrent;
mod tray;
mod updater;
mod window_state;
mod windows;
#[cfg(test)]
mod gallery98;
#[cfg(test)]
mod probe;

fn main() {
    // DLLs from System32 only, from the first line (audit run 3, F4; as
    // VoltGet Setup, SEC-07): a DLL beside VoltGet.exe is never loaded, even
    // if a folder it was installed in held one it did not place. Nothing
    // VoltGet ships sits beside it (FFmpeg's libraries are in media\ffmpeg,
    // beside ffmpeg.exe). Static imports: /DEPENDENTLOADFLAG:0x800 (build.rs).
    #[cfg(windows)]
    // SAFETY: a process-wide setting with no pointers.
    unsafe {
        windows_sys::Win32::System::LibraryLoader::SetDefaultDllDirectories(windows_sys::Win32::System::LibraryLoader::LOAD_LIBRARY_SEARCH_SYSTEM32);
    }
    app::main();
}
