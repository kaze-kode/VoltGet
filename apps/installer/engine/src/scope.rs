// SPDX-License-Identifier: AGPL-3.0-only
//! Install scopes, their default folders, and the rules a chosen folder must
//! meet.
//!
//! A scope decides *deployment* only: where the program lives, which hive
//! and which Start Menu it is registered in, and whether Windows must approve
//! it. It never decides where VoltGet keeps a user's data: that is always the
//! user's own profile (`%APPDATA%\com.voltget.desktop`), whatever the scope.
//!
//! Folder rules come in two layers. [`check_syntax`] is pure: it says whether
//! a string is a folder Windows can hold VoltGet in at all. [`check`] adds
//! what depends on the scope and on the disk (a network drive, a folder that
//! needs administrator approval, a folder full of someone else's files), via
//! [`FolderProbe`], so the rules are tested without touching real folders.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Who VoltGet is installed for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    /// Just me: the user's own Programs folder and HKCU. No elevation.
    User,
    /// All users on this PC: Program Files and HKLM. Windows' UAC approves it.
    Machine,
}

impl Scope {
    pub fn id(self) -> &'static str {
        match self {
            Scope::User => "user",
            Scope::Machine => "machine",
        }
    }

    pub fn from_id(id: &str) -> Option<Scope> {
        match id {
            "user" => Some(Scope::User),
            "machine" => Some(Scope::Machine),
            _ => None,
        }
    }
}

/// The product folder name under the scope's programs folder.
pub const PRODUCT_DIR: &str = "VoltGet";

/// The folders Windows gives this user and this machine. On Windows they come
/// from the shell's known folders ([`crate::sys::places`]); tests build them
/// under a scratch folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Places {
    /// `%LOCALAPPDATA%\Programs` (FOLDERID_UserProgramFiles).
    pub user_programs: PathBuf,
    /// `%ProgramFiles%`, the 64-bit one.
    pub program_files: PathBuf,
    /// `%ProgramFiles(x86)%`.
    pub program_files_x86: PathBuf,
    /// `%WINDIR%`.
    pub windows: PathBuf,
    /// `%ProgramData%`.
    pub program_data: PathBuf,
    /// The folder holding every profile (`C:\Users`).
    pub user_profiles: PathBuf,
    /// This user's profile.
    pub profile: PathBuf,
    /// `%LOCALAPPDATA%`.
    pub local_app_data: PathBuf,
    /// `%APPDATA%`.
    pub roaming_app_data: PathBuf,
    /// This user's Start Menu Programs.
    pub start_menu_user: PathBuf,
    /// The all-users Start Menu Programs.
    pub start_menu_common: PathBuf,
    /// This user's Desktop.
    pub desktop_user: PathBuf,
    /// The Public Desktop.
    pub desktop_public: PathBuf,
    /// This user's temp folder.
    pub temp: PathBuf,
}

impl Places {
    /// A complete, self-contained set of folders under `root`, laid out like
    /// a Windows installation (`root` must be an absolute drive path).
    pub fn under(root: &Path) -> Places {
        let users = root.join("Users");
        let me = users.join("me");
        let local = me.join(r"AppData\Local");
        let roaming = me.join(r"AppData\Roaming");
        Places {
            user_programs: local.join("Programs"),
            program_files: root.join("Program Files"),
            program_files_x86: root.join("Program Files (x86)"),
            windows: root.join("Windows"),
            program_data: root.join("ProgramData"),
            user_profiles: users.clone(),
            profile: me.clone(),
            local_app_data: local.clone(),
            roaming_app_data: roaming.clone(),
            start_menu_user: roaming.join(r"Microsoft\Windows\Start Menu\Programs"),
            start_menu_common: root.join(r"ProgramData\Microsoft\Windows\Start Menu\Programs"),
            desktop_user: me.join("Desktop"),
            desktop_public: users.join(r"Public\Desktop"),
            temp: local.join("Temp"),
        }
    }

    /// The scope's default install folder.
    pub fn default_dir(&self, scope: Scope) -> PathBuf {
        match scope {
            Scope::User => self.user_programs.join(PRODUCT_DIR),
            Scope::Machine => self.program_files.join(PRODUCT_DIR),
        }
    }

    pub fn start_menu(&self, scope: Scope) -> &Path {
        match scope {
            Scope::User => &self.start_menu_user,
            Scope::Machine => &self.start_menu_common,
        }
    }

    pub fn desktop(&self, scope: Scope) -> &Path {
        match scope {
            Scope::User => &self.desktop_user,
            Scope::Machine => &self.desktop_public,
        }
    }

    /// Folders that are themselves system or profile folders: VoltGet goes
    /// *inside* one of them, never directly into it.
    fn reserved_roots(&self) -> [&Path; 13] {
        [
            &self.user_programs,
            &self.program_files,
            &self.program_files_x86,
            &self.program_data,
            &self.user_profiles,
            &self.profile,
            &self.local_app_data,
            &self.roaming_app_data,
            &self.start_menu_user,
            &self.start_menu_common,
            &self.desktop_user,
            &self.desktop_public,
            &self.temp,
        ]
    }
}

/// Why a folder cannot hold VoltGet. Each has a sentence the setup shows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FolderProblem {
    Empty,
    /// Not `X:\…`: relative, a UNC share or a device path.
    NotLocalPath,
    InvalidCharacter { component: String },
    ReservedName { component: String },
    /// `.`/`..`, an empty component, or one ending in a dot or space.
    BadComponent { component: String },
    TooLong { max: usize },
    DriveRoot,
    /// Windows' own folder, or a system or profile folder itself.
    SystemFolder,
    /// Just me, but the folder is one only an administrator may write.
    NeedsAdministrator,
    /// Just me, but the folder is a machine-wide location (ProgramData).
    MachineLocation,
    /// All users, but the folder is inside a user profile.
    InsideUserProfile,
    NetworkDrive,
    RemovableDrive,
    DriveMissing,
    ReadOnly,
    IsAFile,
    /// The folder exists and holds files that are not VoltGet's.
    NotEmpty,
}

impl FolderProblem {
    /// What the setup says. Plain words; the folder field is beside it.
    pub fn message(&self) -> String {
        match self {
            FolderProblem::Empty => "Choose a folder for VoltGet.".into(),
            FolderProblem::NotLocalPath => "Choose a folder on a drive of this PC, such as C:\\Apps\\VoltGet.".into(),
            FolderProblem::InvalidCharacter { component } => format!("\u{201c}{component}\u{201d} contains a character Windows does not allow in a folder name."),
            FolderProblem::ReservedName { component } => format!("\u{201c}{component}\u{201d} is a name Windows reserves for a device."),
            FolderProblem::BadComponent { component } => {
                if component.is_empty() {
                    "The folder path has an empty part.".into()
                } else {
                    format!("\u{201c}{component}\u{201d} is not a folder name Windows can use.")
                }
            }
            FolderProblem::TooLong { max } => format!("The folder path is too long. Keep it under {max} characters."),
            FolderProblem::DriveRoot => "VoltGet can\u{2019}t be installed directly at the top of a drive. Choose a folder on it.".into(),
            FolderProblem::SystemFolder => "This is a Windows or profile folder. Choose a folder inside it, or another folder.".into(),
            FolderProblem::NeedsAdministrator => "This location needs administrator approval. Choose a folder you can write to, or install for all users.".into(),
            FolderProblem::MachineLocation => "This location is shared by every user of this PC. Choose a folder of your own, or install for all users.".into(),
            FolderProblem::InsideUserProfile => "A folder inside a user\u{2019}s profile can\u{2019}t be used for all users. Choose a folder such as C:\\Program Files\\VoltGet.".into(),
            FolderProblem::NetworkDrive => "VoltGet must be installed on a drive of this PC, not a network location.".into(),
            FolderProblem::RemovableDrive => "VoltGet must be installed on a fixed drive of this PC, not a removable one.".into(),
            FolderProblem::DriveMissing => "That drive isn\u{2019}t available.".into(),
            FolderProblem::ReadOnly => "That location is read-only.".into(),
            FolderProblem::IsAFile => "A file with that name already exists. Choose a folder.".into(),
            FolderProblem::NotEmpty => "This folder already contains other files. Choose an empty folder or a new one.".into(),
        }
    }
}

/// A path's longest acceptable length: room for the payload's deepest file
/// under it within Windows' classic 260-character limit.
pub fn max_dir_len(longest_relative: usize) -> usize {
    259usize.saturating_sub(longest_relative + 1).min(200)
}

const RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6",
    "LPT7", "LPT8", "LPT9",
];

/// Whether a name is a device name, with or without an extension
/// (`NUL.txt` is NUL), including the superscript-digit forms.
pub fn is_reserved_name(name: &str) -> bool {
    let base = name.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
    if RESERVED.contains(&base.as_str()) || base == "CONIN$" || base == "CONOUT$" {
        return true;
    }
    let mut chars = base.chars();
    let head: String = chars.by_ref().take(3).collect();
    let rest: String = chars.collect();
    (head == "COM" || head == "LPT") && matches!(rest.as_str(), "\u{b9}" | "\u{b2}" | "\u{b3}")
}

/// One component of a folder path, as Windows will accept it.
pub fn check_component(c: &str) -> Result<(), FolderProblem> {
    if c.is_empty() || c == "." || c == ".." || c.ends_with('.') || c.ends_with(' ') || c.starts_with(' ') {
        return Err(FolderProblem::BadComponent { component: c.into() });
    }
    if c.chars().any(|ch| (ch as u32) < 32 || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*' | '/' | '\\')) {
        return Err(FolderProblem::InvalidCharacter { component: c.into() });
    }
    if is_reserved_name(c) {
        return Err(FolderProblem::ReservedName { component: c.into() });
    }
    if c.chars().count() > 255 {
        return Err(FolderProblem::BadComponent { component: c.into() });
    }
    Ok(())
}

/// Whether `text` is a folder Windows can hold VoltGet in, and its normal
/// form: `X:\a\b` with an upper-case drive letter, backslashes, no trailing
/// separator. Pure: nothing on disk is looked at.
pub fn check_syntax(text: &str, max_len: usize) -> Result<PathBuf, FolderProblem> {
    let t = text.trim();
    if t.is_empty() {
        return Err(FolderProblem::Empty);
    }
    let t = t.replace('/', "\\");
    let bytes = t.as_bytes();
    // `X:\` and nothing else: no `\\server`, `\\?\`, `\\.\`, no `C:folder`.
    if bytes.len() < 3 || !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' || bytes[2] != b'\\' {
        return Err(FolderProblem::NotLocalPath);
    }
    let drive = (bytes[0] as char).to_ascii_uppercase();
    let rest = t[3..].trim_end_matches('\\');
    if rest.is_empty() {
        return Err(FolderProblem::DriveRoot);
    }
    let mut out = format!("{drive}:");
    for c in rest.split('\\') {
        check_component(c)?;
        out.push('\\');
        out.push_str(c);
    }
    if out.chars().count() > max_len {
        return Err(FolderProblem::TooLong { max: max_len });
    }
    Ok(PathBuf::from(out))
}

/// `path` equals `root` or lies inside it. Case-insensitive, component-wise:
/// `C:\Program Files Extra` is not inside `C:\Program Files`.
/// A path with a `.` or `..` component is never inside anything: compared
/// lexically, `dir\..\..\x` would look as if it were in `dir`.
pub fn is_within(path: &Path, root: &Path) -> bool {
    let p: Vec<String> = parts(path);
    let r: Vec<String> = parts(root);
    plain(&p) && plain(&r) && !r.is_empty() && p.len() >= r.len() && p[..r.len()] == r[..]
}

pub fn same_path(a: &Path, b: &Path) -> bool {
    let (pa, pb) = (parts(a), parts(b));
    plain(&pa) && plain(&pb) && pa == pb
}

fn plain(parts: &[String]) -> bool {
    parts.iter().all(|c| c != "." && c != "..")
}

fn parts(p: &Path) -> Vec<String> {
    p.to_string_lossy()
        .replace('/', "\\")
        .split('\\')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase())
        .collect()
}

/// What a drive is, as Windows reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriveKind {
    Fixed,
    Removable,
    Remote,
    Other,
    Missing,
}

/// Whether the current user may write somewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Writable {
    Yes,
    Denied,
    ReadOnly,
}

/// What [`check`] needs to know about the disk.
pub trait FolderProbe {
    fn drive_kind(&self, path: &Path) -> DriveKind;
    fn is_file(&self, path: &Path) -> bool;
    fn is_dir(&self, path: &Path) -> bool;
    /// The folder's entries' names, or `None` when it cannot be listed.
    fn entries(&self, path: &Path) -> Option<Vec<String>>;
    /// Whether this user can create files in the existing folder `dir`.
    fn writable(&self, dir: &Path) -> Writable;
}

/// A folder that passed every rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckedFolder {
    pub path: PathBuf,
    /// It exists already (empty, or a VoltGet installation).
    pub exists: bool,
    /// It holds a VoltGet installation (`VoltGet.exe`).
    pub has_voltget: bool,
    /// An installation into it was cut off (a crash, a power failure) and its
    /// journal is still there. What it left says nothing about the folder:
    /// `Txn::begin` undoes it, then looks again (RC4). Read as "other files",
    /// or as a VoltGet nobody registered, it could never be retried.
    pub interrupted: bool,
}

/// Whether `text` can hold VoltGet for `scope`. The probe answers for the
/// disk; for an all-users install writability is not asked here (the UI is
/// not elevated): the elevated helper finds out by creating the folder.
pub fn check(scope: Scope, text: &str, places: &Places, probe: &dyn FolderProbe, max_len: usize) -> Result<CheckedFolder, FolderProblem> {
    let path = check_syntax(text, max_len)?;

    if is_within(&path, &places.windows) || places.reserved_roots().iter().any(|r| same_path(&path, r)) {
        return Err(FolderProblem::SystemFolder);
    }
    match scope {
        Scope::User => {
            if is_within(&path, &places.program_files) || is_within(&path, &places.program_files_x86) {
                return Err(FolderProblem::NeedsAdministrator);
            }
            if is_within(&path, &places.program_data) {
                return Err(FolderProblem::MachineLocation);
            }
        }
        Scope::Machine => {
            if is_within(&path, &places.user_profiles) || is_within(&path, &places.profile) || is_within(&path, &places.temp) {
                return Err(FolderProblem::InsideUserProfile);
            }
            if is_within(&path, &places.program_data) {
                // Users may create folders there; binaries everyone runs must
                // not live where anyone can write.
                return Err(FolderProblem::InsideUserProfile);
            }
        }
    }

    match probe.drive_kind(&path) {
        DriveKind::Fixed => {}
        DriveKind::Remote => return Err(FolderProblem::NetworkDrive),
        DriveKind::Removable | DriveKind::Other => return Err(FolderProblem::RemovableDrive),
        DriveKind::Missing => return Err(FolderProblem::DriveMissing),
    }

    // Every existing ancestor must be a folder.
    let mut ancestor = path.parent();
    while let Some(a) = ancestor {
        if probe.is_file(a) {
            return Err(FolderProblem::IsAFile);
        }
        ancestor = a.parent();
    }

    let interrupted = probe.is_file(&path.join(crate::names::WORK_DIR).join(crate::names::JOURNAL));
    let (exists, has_voltget) = if probe.is_file(&path) {
        return Err(FolderProblem::IsAFile);
    } else if interrupted {
        (true, false)
    } else if probe.is_dir(&path) {
        // A folder Windows will not list is not known to be empty (audit
        // run 3, F4): refused as one holding other files.
        let names = probe.entries(&path).ok_or(FolderProblem::NotEmpty)?;
        (true, existing_folder(&names)?)
    } else {
        (false, false)
    };

    if scope == Scope::User {
        let mut dir: &Path = &path;
        while !probe.is_dir(dir) {
            match dir.parent() {
                Some(p) => dir = p,
                None => return Err(FolderProblem::DriveMissing),
            }
        }
        match probe.writable(dir) {
            Writable::Yes => {}
            Writable::Denied => return Err(FolderProblem::NeedsAdministrator),
            Writable::ReadOnly => return Err(FolderProblem::ReadOnly),
        }
    }

    Ok(CheckedFolder { path, exists, has_voltget, interrupted })
}

/// What an existing folder's entries say about it: whether it holds VoltGet
/// (`VoltGet.exe`), or `NotEmpty` when it holds anything that is not
/// VoltGet's. Empty is fine.
pub fn existing_folder(names: &[String]) -> Result<bool, FolderProblem> {
    let voltget = names.iter().any(|n| n.eq_ignore_ascii_case("VoltGet.exe"));
    // Round 97 (I1): an uninstall cannot delete the browser host while a
    // browser runs it, and leaves it behind; a folder holding nothing but
    // VoltGet's own helper programs is VoltGet's, not "other files". Nor can
    // an uninstaller on another drive than the temp folder move itself away,
    // or a backup go while a browser runs it (RC4).
    const LEFTOVERS: [&str; 4] = [crate::names::HOST_EXE, "voltget-cli.exe", "uninstall.exe", crate::names::WORK_DIR];
    let leftovers = !names.is_empty() && names.iter().all(|n| LEFTOVERS.iter().any(|l| n.eq_ignore_ascii_case(l)));
    if !names.is_empty() && !voltget && !leftovers {
        return Err(FolderProblem::NotEmpty);
    }
    Ok(voltget)
}

/// What Browse… turns a picked folder into: the folder itself when it is
/// named VoltGet, empty, or new; otherwise a VoltGet folder inside it, so a
/// pick of `D:\Apps` never pours VoltGet's files among other programs'.
/// A folder that cannot be listed is not known to be empty.
pub fn browse_target(picked: &Path, probe: &dyn FolderProbe) -> PathBuf {
    let named = picked.file_name().map(|n| n.to_string_lossy().eq_ignore_ascii_case(PRODUCT_DIR)).unwrap_or(false);
    if named || !probe.is_dir(picked) || probe.entries(picked).is_some_and(|e| e.is_empty()) {
        picked.to_path_buf()
    } else {
        picked.join(PRODUCT_DIR)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{HashMap, HashSet};

    /// A disk in memory: folders, files, and folders this user may not write.
    #[derive(Default)]
    struct Disk {
        dirs: HashSet<String>,
        files: HashSet<String>,
        denied: HashSet<String>,
        read_only: HashSet<String>,
        /// Folders Windows will not list for this user.
        unlistable: HashSet<String>,
        drives: HashMap<char, DriveKind>,
    }

    fn key(p: &Path) -> String {
        p.to_string_lossy().to_lowercase()
    }

    impl Disk {
        fn new() -> Disk {
            let mut d = Disk::default();
            d.drives.insert('C', DriveKind::Fixed);
            d.drives.insert('D', DriveKind::Fixed);
            d.drives.insert('E', DriveKind::Removable);
            d.drives.insert('Z', DriveKind::Remote);
            for p in [r"C:\", r"C:\Program Files", r"C:\Users\me\AppData\Local", r"C:\Users\me\AppData\Local\Programs", r"D:\", r"D:\Apps"] {
                d.dir(p);
            }
            d.denied.insert(key(Path::new(r"C:\")));
            d.denied.insert(key(Path::new(r"C:\Program Files")));
            d
        }
        fn dir(&mut self, p: &str) {
            let mut cur = PathBuf::new();
            for c in Path::new(p).components() {
                cur.push(c);
                self.dirs.insert(key(&cur));
            }
        }
        fn file(&mut self, p: &str) {
            self.dir(Path::new(p).parent().unwrap().to_str().unwrap());
            self.files.insert(key(Path::new(p)));
        }
    }

    impl FolderProbe for Disk {
        fn drive_kind(&self, path: &Path) -> DriveKind {
            let d = path.to_string_lossy().chars().next().unwrap().to_ascii_uppercase();
            *self.drives.get(&d).unwrap_or(&DriveKind::Missing)
        }
        fn is_file(&self, path: &Path) -> bool {
            self.files.contains(&key(path))
        }
        fn is_dir(&self, path: &Path) -> bool {
            let k = key(path);
            self.dirs.contains(&k) || self.dirs.contains(&format!("{k}\\"))
        }
        fn entries(&self, path: &Path) -> Option<Vec<String>> {
            if self.unlistable.contains(&key(path)) {
                return None;
            }
            let prefix = format!("{}\\", key(path).trim_end_matches('\\'));
            Some(
                self.files
                    .iter()
                    .chain(self.dirs.iter())
                    .filter_map(|f| f.strip_prefix(&prefix))
                    .filter(|rest| !rest.is_empty() && !rest.contains('\\'))
                    .map(String::from)
                    .collect(),
            )
        }
        fn writable(&self, dir: &Path) -> Writable {
            let k = key(dir);
            let k2 = format!("{}\\", k.trim_end_matches('\\'));
            if self.read_only.contains(&k) || self.read_only.contains(&k2) {
                Writable::ReadOnly
            } else if self.denied.contains(&k) || self.denied.contains(&k2) {
                Writable::Denied
            } else {
                Writable::Yes
            }
        }
    }

    fn places() -> Places {
        Places::under(Path::new(r"C:\"))
    }

    const MAX: usize = 200;

    #[test]
    fn the_defaults_are_the_scopes_programs_folders() {
        let p = places();
        assert_eq!(p.default_dir(Scope::User), PathBuf::from(r"C:\Users\me\AppData\Local\Programs\VoltGet"));
        assert_eq!(p.default_dir(Scope::Machine), PathBuf::from(r"C:\Program Files\VoltGet"));
        let d = Disk::new();
        for s in [Scope::User, Scope::Machine] {
            let c = check(s, p.default_dir(s).to_str().unwrap(), &p, &d, MAX).unwrap();
            assert!(!c.exists);
        }
    }

    #[test]
    fn syntax_is_a_local_drive_path_in_normal_form() {
        assert_eq!(check_syntax(r" d:/Apps/VoltGet\ ", MAX).unwrap(), PathBuf::from(r"D:\Apps\VoltGet"));
        for (text, want) in [
            ("", FolderProblem::Empty),
            (r"Apps\VoltGet", FolderProblem::NotLocalPath),
            (r"\\server\share\VoltGet", FolderProblem::NotLocalPath),
            (r"\\?\C:\VoltGet", FolderProblem::NotLocalPath),
            (r"\\.\C:\VoltGet", FolderProblem::NotLocalPath),
            (r"C:VoltGet", FolderProblem::NotLocalPath),
            (r"C:\", FolderProblem::DriveRoot),
            (r"C:\\", FolderProblem::DriveRoot),
        ] {
            assert_eq!(check_syntax(text, MAX), Err(want), "{text:?}");
        }
    }

    #[test]
    fn malformed_and_reserved_components_are_refused() {
        for bad in [r"C:\Apps\..\Windows", r"C:\Apps\.\VoltGet", r"C:\Apps\\VoltGet", r"C:\Apps.\VoltGet", r"C:\Apps \VoltGet"] {
            assert!(matches!(check_syntax(bad, MAX), Err(FolderProblem::BadComponent { .. })), "{bad}");
        }
        for bad in [r"C:\Apps\Volt?Get", r"C:\Apps\Volt*", "C:\\Apps\\a\"b", r"C:\Apps\a|b", r"C:\Apps\a<b", "C:\\Apps\\a\u{7}b", r"C:\Apps\a:b"] {
            assert!(matches!(check_syntax(bad, MAX), Err(FolderProblem::InvalidCharacter { .. })), "{bad}");
        }
        for bad in [r"C:\CON", r"C:\Apps\nul.txt", r"C:\Apps\Com1", r"C:\LPT9\x", "C:\\Apps\\COM\u{b9}", r"C:\Apps\CONIN$"] {
            assert!(matches!(check_syntax(bad, MAX), Err(FolderProblem::ReservedName { .. })), "{bad}");
        }
        // Names that only look like device names are fine.
        assert!(check_syntax(r"C:\Apps\CONSOLE\COM10\NULLS", MAX).is_ok());
        assert_eq!(check_syntax(&format!(r"C:\{}", "a".repeat(250)), 200), Err(FolderProblem::TooLong { max: 200 }));
    }

    #[test]
    fn a_folder_is_inside_another_only_component_wise() {
        assert!(is_within(Path::new(r"C:\Program Files\VoltGet"), Path::new(r"c:\program files")));
        assert!(!is_within(Path::new(r"C:\Program Files Extra\VoltGet"), Path::new(r"C:\Program Files")));
        assert!(same_path(Path::new(r"C:\A\B\"), Path::new(r"c:/a/b")));
        // Traversal is never "inside".
        assert!(!is_within(Path::new(r"C:\Program Files\VoltGet\..\..\Windows\x"), Path::new(r"C:\Program Files\VoltGet")));
        assert!(!is_within(Path::new(r"C:\Program Files\VoltGet\.\x"), Path::new(r"C:\Program Files\VoltGet")));
        assert!(!same_path(Path::new(r"C:\A\..\A"), Path::new(r"C:\A\..\A")));
    }

    #[test]
    fn just_me_never_takes_a_folder_that_needs_an_administrator() {
        let (p, d) = (places(), Disk::new());
        for f in [r"C:\Program Files\VoltGet", r"C:\Program Files (x86)\VoltGet"] {
            assert_eq!(check(Scope::User, f, &p, &d, MAX), Err(FolderProblem::NeedsAdministrator), "{f}");
        }
        // A new folder at the top of C: is created in C:\, which a standard
        // user may not write.
        assert_eq!(check(Scope::User, r"C:\VoltGet", &p, &d, MAX), Err(FolderProblem::NeedsAdministrator));
        assert_eq!(check(Scope::User, r"C:\ProgramData\VoltGet", &p, &d, MAX), Err(FolderProblem::MachineLocation));
        // A folder the user owns is fine, and so is a new one under it.
        assert!(check(Scope::User, r"D:\Apps\VoltGet", &p, &d, MAX).is_ok());
        assert!(check(Scope::User, r"D:\Apps\Tools\VoltGet", &p, &d, MAX).is_ok());
    }

    #[test]
    fn all_users_never_takes_a_folder_inside_a_profile() {
        let (p, d) = (places(), Disk::new());
        for f in [r"C:\Users\me\AppData\Local\Programs\VoltGet", r"C:\Users\someone\VoltGet", r"C:\ProgramData\VoltGet", r"C:\Users\me\AppData\Local\Temp\x"] {
            assert_eq!(check(Scope::Machine, f, &p, &d, MAX), Err(FolderProblem::InsideUserProfile), "{f}");
        }
        // Not asked whether the user may write: the helper will be elevated.
        assert!(check(Scope::Machine, r"C:\VoltGet", &p, &d, MAX).is_ok());
        assert!(check(Scope::Machine, r"D:\Apps\VoltGet", &p, &d, MAX).is_ok());
    }

    #[test]
    fn system_and_profile_folders_themselves_are_refused() {
        let (p, d) = (places(), Disk::new());
        for f in [r"C:\Windows\VoltGet", r"C:\Windows", r"C:\Program Files", r"C:\Users\me", r"C:\Users\me\Desktop", r"C:\Users\me\AppData\Local\Programs"] {
            for s in [Scope::User, Scope::Machine] {
                assert_eq!(check(s, f, &p, &d, MAX), Err(FolderProblem::SystemFolder), "{s:?} {f}");
            }
        }
    }

    #[test]
    fn drives_must_be_fixed_and_present() {
        let (p, d) = (places(), Disk::new());
        assert_eq!(check(Scope::User, r"Z:\VoltGet", &p, &d, MAX), Err(FolderProblem::NetworkDrive));
        assert_eq!(check(Scope::User, r"E:\VoltGet", &p, &d, MAX), Err(FolderProblem::RemovableDrive));
        assert_eq!(check(Scope::Machine, r"Q:\VoltGet", &p, &d, MAX), Err(FolderProblem::DriveMissing));
    }

    #[test]
    fn unrelated_files_are_never_overwritten() {
        let (p, mut d) = (places(), Disk::new());
        d.file(r"D:\Apps\Tools\other.exe");
        d.file(r"D:\Apps\Old\VoltGet.exe");
        d.file(r"D:\Apps\File");
        d.dir(r"D:\Apps\Empty");
        assert_eq!(check(Scope::User, r"D:\Apps\Tools", &p, &d, MAX), Err(FolderProblem::NotEmpty));
        assert_eq!(check(Scope::User, r"D:\Apps\File", &p, &d, MAX), Err(FolderProblem::IsAFile));
        assert_eq!(check(Scope::User, r"D:\Apps\File\VoltGet", &p, &d, MAX), Err(FolderProblem::IsAFile));
        let old = check(Scope::User, r"D:\Apps\Old", &p, &d, MAX).unwrap();
        assert!(old.exists && old.has_voltget, "an existing VoltGet folder is an upgrade target");
        let empty = check(Scope::User, r"D:\Apps\Empty", &p, &d, MAX).unwrap();
        assert!(empty.exists && !empty.has_voltget);
        // Round 97 (I1): what an uninstall left while a browser held the host.
        d.file(r"D:\Apps\Left\voltget-nm-host.exe");
        let left = check(Scope::User, r"D:\Apps\Left", &p, &d, MAX).expect("VoltGet's own leftover blocked a reinstall");
        assert!(left.exists && !left.has_voltget);
        // RC4: the uninstaller itself, and the folder of a locked backup.
        d.file(r"D:\Apps\Left2\uninstall.exe");
        d.file(r"D:\Apps\Left2\.voltget-setup\backup\voltget-nm-host.exe");
        let left = check(Scope::User, r"D:\Apps\Left2", &p, &d, MAX).expect("VoltGet's own leftover blocked a reinstall");
        assert!(left.exists && !left.has_voltget && !left.interrupted);
        // RC4: an installation that was cut off, however far it had come.
        d.file(r"D:\Apps\Cut\.voltget-setup\journal.json");
        d.file(r"D:\Apps\Cut\VoltGet.exe");
        d.file(r"D:\Apps\Cut\avcodec-62.dll");
        let cut = check(Scope::User, r"D:\Apps\Cut", &p, &d, MAX).expect("an interrupted installation could not be retried");
        assert!(cut.exists && !cut.has_voltget && cut.interrupted);
        d.file(r"D:\Apps\Mixed\voltget-nm-host.exe");
        d.file(r"D:\Apps\Mixed\notes.txt");
        assert_eq!(check(Scope::User, r"D:\Apps\Mixed", &p, &d, MAX), Err(FolderProblem::NotEmpty));
        // Browse… on a busy folder means "in there".
        assert_eq!(browse_target(Path::new(r"D:\Apps\Tools"), &d), PathBuf::from(r"D:\Apps\Tools\VoltGet"));
        assert_eq!(browse_target(Path::new(r"D:\Apps\Empty"), &d), PathBuf::from(r"D:\Apps\Empty"));
        assert_eq!(browse_target(Path::new(r"D:\Apps\New"), &d), PathBuf::from(r"D:\Apps\New"));
    }

    // Audit run 3 (RC2 c374b0d0), F4 installer/machine-scope-dir-owner-retains-control,
    // variant (c): a folder whose listing Windows refuses read as an empty one,
    // so setup installed beside whatever its maker had put in it.
    #[test]
    fn a_folder_that_cannot_be_listed_is_not_an_empty_folder() {
        let (p, mut d) = (places(), Disk::new());
        d.file(r"D:\VGTest1\dwmapi.dll");
        d.unlistable.insert(key(Path::new(r"D:\VGTest1")));
        for s in [Scope::Machine, Scope::User] {
            assert_eq!(check(s, r"D:\VGTest1", &p, &d, MAX), Err(FolderProblem::NotEmpty), "{s:?}: a folder nobody could look into was taken as empty");
        }
        // Browse… on it means "in there", as for any folder that is not known to be empty.
        assert_eq!(browse_target(Path::new(r"D:\VGTest1"), &d), PathBuf::from(r"D:\VGTest1\VoltGet"));
        // One that can be listed and is empty is still fine.
        d.dir(r"D:\VGTest2");
        assert!(check(Scope::Machine, r"D:\VGTest2", &p, &d, MAX).is_ok());
    }

    #[test]
    fn read_only_locations_are_named_as_such() {
        let (p, mut d) = (places(), Disk::new());
        d.dir(r"D:\Locked");
        d.read_only.insert(key(Path::new(r"D:\Locked")));
        assert_eq!(check(Scope::User, r"D:\Locked\VoltGet", &p, &d, MAX), Err(FolderProblem::ReadOnly));
    }

    #[test]
    fn every_problem_explains_itself() {
        for p in [
            FolderProblem::Empty,
            FolderProblem::NotLocalPath,
            FolderProblem::NeedsAdministrator,
            FolderProblem::InsideUserProfile,
            FolderProblem::NotEmpty,
            FolderProblem::ReservedName { component: "CON".into() },
        ] {
            let m = p.message();
            assert!(m.ends_with('.') && m.len() > 20, "{m}");
        }
        assert!(FolderProblem::NeedsAdministrator.message().contains("all users"), "the way out is named");
    }

    #[test]
    fn the_length_limit_leaves_room_for_the_deepest_file() {
        assert_eq!(max_dir_len(40), 200);
        assert_eq!(max_dir_len(100), 158);
    }
}
