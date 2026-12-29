// SPDX-License-Identifier: AGPL-3.0-only
//! This user's folders, as Windows reports them (`SHGetKnownFolderPath`),
//! never assembled from a user name: what Tauri's path resolver gave the
//! WebView2 shell. The data folder is the same (`%APPDATA%\com.voltget.desktop`),
//! so either build opens the other's downloads list.

use std::path::PathBuf;

/// The app's identifier: its data folder's name, its toast identity and its
/// single-instance names, as in `tauri.conf.json`.
pub const IDENTIFIER: &str = "com.voltget.desktop";

#[cfg(windows)]
fn known(id: &windows_sys::core::GUID) -> Option<PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::SHGetKnownFolderPath;
    let mut p: windows_sys::core::PWSTR = std::ptr::null_mut();
    // SAFETY: a documented known-folder id; the returned buffer is freed with
    // CoTaskMemFree whether or not the call succeeded.
    unsafe {
        let hr = SHGetKnownFolderPath(id, 0, std::ptr::null_mut(), &mut p);
        let out = if hr == 0 && !p.is_null() {
            let mut len = 0;
            while *p.add(len) != 0 {
                len += 1;
            }
            Some(PathBuf::from(std::ffi::OsString::from_wide(std::slice::from_raw_parts(p, len))))
        } else {
            None
        };
        CoTaskMemFree(p as _);
        out
    }
}

#[cfg(windows)]
pub fn roaming_app_data() -> Option<PathBuf> {
    known(&windows_sys::Win32::UI::Shell::FOLDERID_RoamingAppData)
}

#[cfg(windows)]
pub fn downloads() -> Option<PathBuf> {
    known(&windows_sys::Win32::UI::Shell::FOLDERID_Downloads)
}

#[cfg(windows)]
pub fn profile() -> Option<PathBuf> {
    known(&windows_sys::Win32::UI::Shell::FOLDERID_Profile)
}

/// Linux: the user's data folder, `$XDG_DATA_HOME` when it is absolute (the
/// XDG base directory specification), else `~/.local/share`: the same folder
/// `voltget_local_api::default_data_dir` and the command line use.
#[cfg(not(windows))]
pub fn roaming_app_data() -> Option<PathBuf> {
    match std::env::var_os("XDG_DATA_HOME").map(PathBuf::from) {
        Some(p) if p.is_absolute() => Some(p),
        _ => profile().map(|h| h.join(".local").join("share")),
    }
}

/// Linux: the Downloads folder the desktop names in `user-dirs.dirs`
/// (`XDG_DOWNLOAD_DIR="$HOME/Téléchargements"`), else `~/Downloads`.
#[cfg(not(windows))]
pub fn downloads() -> Option<PathBuf> {
    let home = profile()?;
    let config = match std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from) {
        Some(p) if p.is_absolute() => p,
        _ => home.join(".config"),
    };
    let named = std::fs::read_to_string(config.join("user-dirs.dirs")).ok().and_then(|text| user_dir(&text, "XDG_DOWNLOAD_DIR", &home));
    Some(named.unwrap_or_else(|| home.join("Downloads")))
}

/// One folder of a `user-dirs.dirs` file: `NAME="$HOME/x"` or `NAME="/x"`,
/// as xdg-user-dirs writes it. Anything else (relative, another variable)
/// is not a folder.
#[cfg(not(windows))]
fn user_dir(text: &str, name: &str, home: &std::path::Path) -> Option<PathBuf> {
    let value = text.lines().rev().find_map(|l| l.trim().strip_prefix(name)?.trim_start().strip_prefix('=')).map(str::trim)?;
    let value = value.strip_prefix('"')?.strip_suffix('"')?.replace("\\\"", "\"").replace("\\\\", "\\");
    let path = match value.strip_prefix("$HOME") {
        Some(rest) if rest.is_empty() => return None, // the home folder itself means "none"
        Some(rest) => home.join(rest.strip_prefix('/')?),
        None => PathBuf::from(&value),
    };
    path.is_absolute().then_some(path)
}

/// Linux: the home folder, when it is a real (absolute) one.
#[cfg(not(windows))]
pub fn profile() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from).filter(|p| p.is_absolute())
}

/// `%APPDATA%\com.voltget.desktop`: Tauri's `app_data_dir()`. On Linux
/// `~/.local/share/com.voltget.desktop`.
pub fn app_data_dir() -> Option<PathBuf> {
    roaming_app_data().map(|d| d.join(IDENTIFIER))
}

#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    #[test]
    fn the_downloads_folder_is_read_as_xdg_user_dirs_writes_it() {
        let home = std::path::Path::new("/home/u");
        let text = "# comment\nXDG_DESKTOP_DIR=\"$HOME/Desktop\"\nXDG_DOWNLOAD_DIR=\"$HOME/T\u{e9}l\u{e9}chargements\"\n";
        assert_eq!(user_dir(text, "XDG_DOWNLOAD_DIR", home), Some(PathBuf::from("/home/u/T\u{e9}l\u{e9}chargements")));
        assert_eq!(user_dir("XDG_DOWNLOAD_DIR=\"/data/dl\"", "XDG_DOWNLOAD_DIR", home), Some(PathBuf::from("/data/dl")));
        // "$HOME/" alone is how the tool writes "no such folder"; relative is not a folder
        assert_eq!(user_dir("XDG_DOWNLOAD_DIR=\"$HOME/\"", "XDG_DOWNLOAD_DIR", home), Some(PathBuf::from("/home/u/")));
        assert_eq!(user_dir("XDG_DOWNLOAD_DIR=\"$HOME\"", "XDG_DOWNLOAD_DIR", home), None);
        assert_eq!(user_dir("XDG_DOWNLOAD_DIR=\"dl\"", "XDG_DOWNLOAD_DIR", home), None);
        assert_eq!(user_dir("XDG_DOWNLOAD_DIR=$HOME/dl", "XDG_DOWNLOAD_DIR", home), None);
        assert_eq!(user_dir("", "XDG_DOWNLOAD_DIR", home), None);
    }
}
