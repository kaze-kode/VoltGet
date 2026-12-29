// SPDX-License-Identifier: AGPL-3.0-only
//! Where a download goes when the user has not chosen a folder.
//!
//! The answer is this Windows user's Downloads known folder, asked of Windows
//! at run time (`SHGetKnownFolderPath(FOLDERID_Downloads)`, through Tauri's
//! path resolver), so a Downloads folder the user moved or an administrator
//! redirected is honoured. Nothing here builds `C:\Users\<name>\Downloads`
//! from a user name, and nothing is compiled in: a path baked into the
//! executable would be the build machine's.
//!
//! A folder the user picked in Options (`settings.download_dir`) always wins
//! over this default; the Core applies that. Internal metadata lives in the
//! app-data folder, and an unfinished download's payload is staged on the
//! destination's volume (`voltget_core::storage`); neither is decided here.

use std::path::PathBuf;

/// The default download folder, from what Windows reports for this user.
///
/// `known` is the Downloads known folder; `profile` the user's profile
/// folder, used only when Windows reports no Downloads folder. A relative
/// answer is refused rather than resolved against whatever the current
/// directory happens to be. `None` means Windows reported neither, which the
/// caller surfaces instead of inventing a path.
pub fn default_download_dir(known: Option<PathBuf>, profile: Option<PathBuf>) -> Option<PathBuf> {
    known.filter(|p| p.is_absolute()).or_else(|| profile.filter(|p| p.is_absolute()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A full path on the system the test runs on.
    fn full(windows: &str, elsewhere: &str) -> PathBuf {
        PathBuf::from(if cfg!(windows) { windows } else { elsewhere })
    }

    #[test]
    fn the_downloads_known_folder_is_used_as_windows_reports_it() {
        // A redirected folder on another drive is taken exactly as reported.
        let redirected = full(r"E:\Redirected\Stuff To Keep", "/mnt/data/Stuff To Keep");
        assert_eq!(
            default_download_dir(Some(redirected.clone()), Some(full(r"C:\Users\someone", "/home/someone"))),
            Some(redirected)
        );
    }

    #[test]
    fn without_a_downloads_folder_the_profile_folder_is_used() {
        let profile = full(r"C:\Users\someone", "/home/someone");
        assert_eq!(default_download_dir(None, Some(profile.clone())), Some(profile));
    }

    #[test]
    fn a_relative_answer_is_never_used() {
        assert_eq!(default_download_dir(Some(PathBuf::from("Downloads")), None), None);
        let profile = full(r"D:\Profiles\someone", "/srv/profiles/someone");
        assert_eq!(default_download_dir(Some(full(r"..\Downloads", "../Downloads")), Some(profile.clone())), Some(profile));
    }

    #[test]
    fn nothing_is_invented_when_windows_reports_nothing() {
        // No fallback to a compiled-in or name-built path.
        assert_eq!(default_download_dir(None, None), None);
    }
}
