// SPDX-License-Identifier: AGPL-3.0-only
//! Categories: Documents, Video, Audio, Archives, Applications, Other, and
//! any the user adds.
//!
//! # What a category does
//!
//! It labels a download, for filtering, and — only when the user turned on
//! "sort into category folders" — chooses a subfolder of the default download
//! folder for a download that did not name its own folder. A destination the
//! user or a request chose explicitly is never changed by a category.
//!
//! # Detection
//!
//! By the extension of the file name (the last one, so `report.pdf.exe` is an
//! application), then by the MIME type a browser reported. A category is a
//! label, not a trust decision: nothing is allowed or blocked because of it.
//!
//! # Folders
//!
//! A category's folder is a relative path of at most three components, each
//! cleaned like a file name. It can never be absolute, contain `..`, or name
//! a device, so it cannot place a file outside the download folder.

use std::path::{Path, PathBuf};

use voltget_core::naming::sanitise_file_name;
use serde::{Deserialize, Serialize};

pub const OTHER: &str = "other";
pub const MAX_CATEGORIES: usize = 32;
pub const MAX_EXTENSIONS: usize = 64;
const MAX_NAME_CHARS: usize = 32;
const MAX_EXT_CHARS: usize = 16;
const MAX_FOLDER_COMPONENTS: usize = 3;
const MAX_FOLDER_COMPONENT_CHARS: usize = 64;

/// A category's own rules for its torrents (Torrent program S12 row 6): what
/// a torrent of it gets unless the torrent says otherwise; what this does not
/// say, the global settings decide. It never moves data.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TorrentCategoryPolicy {
    /// Each torrent's own limits, bytes a second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download_limit_bps: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload_limit_bps: Option<u64>,
    /// When a finished torrent of it stops seeding (`None`: the global rule).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_mode: Option<crate::SeedMode>,
    /// The ratio for `Ratio`, in hundredths.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_ratio_x100: Option<u32>,
    /// The time for `Time`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed_minutes: Option<u32>,
}

impl TorrentCategoryPolicy {
    /// The seeding rule for a torrent of this category, over `global` (how
    /// many seed at once stays global).
    pub fn seeding(&self, global: crate::SeedPolicy) -> crate::SeedPolicy {
        crate::SeedPolicy {
            mode: self.seed_mode.unwrap_or(global.mode),
            ratio: self.seed_ratio_x100.map_or(global.ratio, |r| f64::from(r) / 100.0),
            minutes: self.seed_minutes.unwrap_or(global.minutes),
            max_active: global.max_active,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Category {
    /// Stable id: the built-in names, or `custom-N`.
    pub id: String,
    pub name: String,
    /// Lower-case, without the dot.
    pub extensions: Vec<String>,
    /// MIME type prefixes such as `video/`.
    #[serde(default)]
    pub mime_prefixes: Vec<String>,
    /// Relative folder under the download folder. `None`: the folder itself.
    #[serde(default)]
    pub folder: Option<String>,
    pub builtin: bool,
    /// The folder "its own subfolder (automatic)" means for this category.
    /// Filled only in what the shell is sent (never stored), so the rule
    /// lives here and not in a second copy in the frontend. Never depends
    /// on the UI language.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_folder: Option<String>,
    /// Its own rules for its torrents. Additive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub torrent: Option<TorrentCategoryPolicy>,
}

impl Category {
    /// A built-in's own folder name; a custom category's is its name.
    pub fn automatic_folder(&self) -> Option<String> {
        if self.builtin {
            defaults().into_iter().find(|d| d.id == self.id).and_then(|d| d.folder)
        } else {
            clean_folder(&self.name).ok().flatten()
        }
    }

    /// This category as the shell is sent it.
    pub fn for_shell(&self) -> Self {
        Self { default_folder: self.automatic_folder(), ..self.clone() }
    }
}

/// What the user may submit for a category.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryInput {
    pub name: String,
    pub extensions: Vec<String>,
    #[serde(default)]
    pub folder: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CategoryError {
    #[error("there is no such category")]
    Unknown,
    #[error("a category name must be 1 to {MAX_NAME_CHARS} characters, without control characters")]
    InvalidName,
    #[error("another category already has that name")]
    DuplicateName,
    #[error("extensions are letters and digits only, up to {MAX_EXT_CHARS} characters, at most {MAX_EXTENSIONS}")]
    InvalidExtension,
    #[error("a category folder is a relative folder name, at most {MAX_FOLDER_COMPONENTS} levels deep")]
    InvalidFolder,
    #[error("VoltGet keeps at most {MAX_CATEGORIES} categories")]
    TooMany,
    #[error("built-in categories can be edited but not deleted")]
    Builtin,
}

fn builtin(id: &str, name: &str, folder: &str, mime: &[&str], ext: &[&str]) -> Category {
    Category {
        id: id.into(),
        name: name.into(),
        extensions: ext.iter().map(|e| e.to_string()).collect(),
        mime_prefixes: mime.iter().map(|m| m.to_string()).collect(),
        folder: Some(folder.into()),
        builtin: true,
        default_folder: None,
        torrent: None,
    }
}

fn defaults() -> Vec<Category> {
    vec![
        builtin("documents", "Documents", "Documents", &["application/pdf", "text/", "application/msword", "application/vnd.openxmlformats-officedocument", "application/vnd.ms-", "application/rtf", "application/epub"], &[
            "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "odt", "ods", "odp", "rtf", "txt", "md", "csv", "epub", "mobi", "djvu", "xps",
        ]),
        builtin("video", "Video", "Video", &["video/"], &["mp4", "mkv", "webm", "avi", "mov", "wmv", "flv", "m4v", "mpg", "mpeg", "ts", "3gp"]),
        builtin("audio", "Audio", "Audio", &["audio/"], &["mp3", "m4a", "aac", "flac", "wav", "ogg", "opus", "wma", "alac", "aiff"]),
        builtin("archives", "Archives", "Archives", &["application/zip", "application/x-7z", "application/x-rar", "application/gzip", "application/x-tar", "application/x-xz", "application/x-bzip"], &[
            "zip", "rar", "7z", "tar", "gz", "tgz", "bz2", "xz", "zst", "iso", "cab",
        ]),
        builtin("applications", "Applications", "Applications", &["application/x-msdownload", "application/x-msi", "application/vnd.microsoft.portable-executable", "application/vnd.android.package-archive"], &[
            "exe", "msi", "msix", "msixbundle", "appx", "apk", "dmg", "pkg", "deb", "rpm", "appimage", "bat", "cmd", "ps1",
        ]),
        Category {
            id: OTHER.into(),
            name: "Other".into(),
            extensions: Vec::new(),
            mime_prefixes: Vec::new(),
            folder: None,
            builtin: true,
            default_folder: None,
            torrent: None,
        },
    ]
}

fn clean_name(raw: &str) -> Result<String, CategoryError> {
    let s = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let n = s.chars().count();
    if n == 0 || n > MAX_NAME_CHARS || s.chars().any(|c| c.is_control() || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')) {
        return Err(CategoryError::InvalidName);
    }
    Ok(s)
}

fn clean_extensions(raw: &[String]) -> Result<Vec<String>, CategoryError> {
    if raw.len() > MAX_EXTENSIONS {
        return Err(CategoryError::InvalidExtension);
    }
    let mut out: Vec<String> = Vec::new();
    for e in raw {
        let e = e.trim().trim_start_matches('.').to_ascii_lowercase();
        if e.is_empty() || e.len() > MAX_EXT_CHARS || !e.chars().all(|c| c.is_ascii_alphanumeric()) {
            return Err(CategoryError::InvalidExtension);
        }
        if !out.contains(&e) {
            out.push(e);
        }
    }
    Ok(out)
}

/// A category folder, validated and normalised to `a/b/c` form.
pub fn clean_folder(raw: &str) -> Result<Option<String>, CategoryError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    if Path::new(raw).is_absolute() || raw.starts_with(['/', '\\']) || raw.contains(':') {
        return Err(CategoryError::InvalidFolder);
    }
    let parts: Vec<&str> = raw.split(['/', '\\']).filter(|p| !p.trim().is_empty()).collect();
    if parts.is_empty() || parts.len() > MAX_FOLDER_COMPONENTS {
        return Err(CategoryError::InvalidFolder);
    }
    let mut out = Vec::new();
    for p in parts {
        let p = p.trim();
        if p == "." || p == ".." || p.chars().count() > MAX_FOLDER_COMPONENT_CHARS {
            return Err(CategoryError::InvalidFolder);
        }
        let cleaned = sanitise_file_name(p);
        // Anything the sanitiser had to change (separators, device names,
        // trailing dots) is refused rather than silently renamed.
        if cleaned != p {
            return Err(CategoryError::InvalidFolder);
        }
        out.push(cleaned);
    }
    Ok(Some(out.join("/")))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CategoryBook {
    categories: Vec<Category>,
}

/// One category's folder before and after a change of many (GUI-079).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderChange {
    pub id: String,
    pub before: Option<String>,
    pub after: Option<String>,
}

/// What "All in subfolders" changed: each category whose folder changed,
/// and whether category folders were on before.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubfoldersApplied {
    pub changed: Vec<FolderChange>,
    pub category_folders_were_on: bool,
}

impl Default for CategoryBook {
    fn default() -> Self {
        Self { categories: defaults() }
    }
}

impl CategoryBook {
    pub fn list(&self) -> &[Category] {
        &self.categories
    }

    pub fn get(&self, id: &str) -> Option<&Category> {
        self.categories.iter().find(|c| c.id == id)
    }

    /// Every category in its own subfolder, its automatic folder (GUI-079).
    /// Nothing else about a category changes. Returns each change.
    pub fn all_in_subfolders(&mut self) -> Vec<FolderChange> {
        let mut changed = Vec::new();
        for c in &mut self.categories {
            let after = c.automatic_folder();
            if c.folder != after {
                changed.push(FolderChange { id: c.id.clone(), before: c.folder.clone(), after: after.clone() });
                c.folder = after;
            }
        }
        changed
    }

    pub fn add(&mut self, input: CategoryInput) -> Result<String, CategoryError> {
        let name = clean_name(&input.name)?;
        let extensions = clean_extensions(&input.extensions)?;
        let folder = match &input.folder {
            Some(f) => clean_folder(f)?,
            None => None,
        };
        if self.categories.len() >= MAX_CATEGORIES {
            return Err(CategoryError::TooMany);
        }
        if self.categories.iter().any(|c| c.name.to_lowercase() == name.to_lowercase()) {
            return Err(CategoryError::DuplicateName);
        }
        let n = self
            .categories
            .iter()
            .filter_map(|c| c.id.strip_prefix("custom-").and_then(|n| n.parse::<u32>().ok()))
            .max()
            .unwrap_or(0)
            + 1;
        let id = format!("custom-{n}");
        // A user category is more specific than a built-in one: it is
        // matched first, so moving "iso" to a "Disk images" category works.
        let at = self.categories.iter().position(|c| c.builtin).unwrap_or(self.categories.len());
        self.categories.insert(
            at,
            Category {
                id: id.clone(),
                name,
                extensions,
                mime_prefixes: Vec::new(),
                folder,
                builtin: false,
                default_folder: None,
                torrent: None,
            },
        );
        Ok(id)
    }

    pub fn update(&mut self, id: &str, input: CategoryInput) -> Result<(), CategoryError> {
        let name = clean_name(&input.name)?;
        let extensions = clean_extensions(&input.extensions)?;
        let folder = match &input.folder {
            Some(f) => clean_folder(f)?,
            None => None,
        };
        if self.categories.iter().any(|c| c.id != id && c.name.to_lowercase() == name.to_lowercase()) {
            return Err(CategoryError::DuplicateName);
        }
        let c = self.categories.iter_mut().find(|c| c.id == id).ok_or(CategoryError::Unknown)?;
        c.name = name;
        // "Other" matches whatever nothing else does; it has no rules.
        if c.id != OTHER {
            c.extensions = extensions;
        }
        c.folder = folder;
        Ok(())
    }

    /// Set (or clear) a category's own rules for its torrents.
    pub fn set_torrent_policy(&mut self, id: &str, policy: Option<TorrentCategoryPolicy>) -> Result<(), CategoryError> {
        let c = self.categories.iter_mut().find(|c| c.id == id).ok_or(CategoryError::Unknown)?;
        c.torrent = policy;
        Ok(())
    }

    pub fn remove(&mut self, id: &str) -> Result<(), CategoryError> {
        let c = self.get(id).ok_or(CategoryError::Unknown)?;
        if c.builtin {
            return Err(CategoryError::Builtin);
        }
        self.categories.retain(|c| c.id != id);
        Ok(())
    }

    /// Put back anything a tampered store broke: built-ins restored, invalid
    /// custom categories dropped, folders re-validated.
    ///
    /// A built-in keeps what the user made of it (its name, extensions and
    /// folder, as `update` allows), each checked again as an edit is; only
    /// what would not pass goes back to its default. A built-in the store
    /// does not have is its default. Its MIME types are always the defaults.
    pub fn repaired(self) -> Self {
        let kept = self.categories.clone();
        let mut out: Vec<Category> = Vec::new();
        for c in self.categories.into_iter().filter(|c| !c.builtin && c.id.starts_with("custom-")) {
            let input = CategoryInput {
                name: c.name.clone(),
                extensions: c.extensions.clone(),
                folder: c.folder.clone(),
            };
            let mut book = CategoryBook { categories: out.clone() };
            if book.add(input).is_ok() && !out.iter().any(|o| o.id == c.id) {
                let added = book.categories.iter().find(|x| !out.iter().any(|o| o.id == x.id)).cloned();
                if let Some(mut a) = added {
                    a.id = c.id;
                    out.push(a);
                }
            }
        }
        out.truncate(MAX_CATEGORIES - defaults().len());
        for mut d in defaults() {
            if let Some(k) = kept.iter().find(|k| k.id == d.id) {
                if let Ok(name) = clean_name(&k.name) {
                    if !out.iter().any(|o| o.name.to_lowercase() == name.to_lowercase()) {
                        d.name = name;
                    }
                }
                // "Other" matches whatever nothing else does; it has no rules.
                if d.id != OTHER {
                    if let Ok(extensions) = clean_extensions(&k.extensions) {
                        d.extensions = extensions;
                    }
                }
                match k.folder.as_deref().map(clean_folder) {
                    None => d.folder = None,
                    Some(Ok(folder)) => d.folder = folder,
                    Some(Err(_)) => {}
                }
            }
            out.push(d);
        }
        // Each keeps its own rules for its torrents.
        for c in &mut out {
            c.torrent = kept.iter().find(|k| k.id == c.id).and_then(|k| k.torrent);
        }
        CategoryBook { categories: out }
    }

    /// The category for a file name and an optional MIME type.
    pub fn detect(&self, file_name: &str, mime: Option<&str>) -> &str {
        let ext = Path::new(file_name)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase());
        if let Some(ext) = ext {
            if let Some(c) = self.categories.iter().find(|c| c.extensions.contains(&ext)) {
                return &c.id;
            }
        }
        if let Some(mime) = mime.map(|m| m.trim().to_ascii_lowercase()) {
            if let Some(c) = self
                .categories
                .iter()
                .find(|c| c.mime_prefixes.iter().any(|p| mime.starts_with(p.as_str())))
            {
                return &c.id;
            }
        }
        OTHER
    }

    /// Where a download without an explicit folder goes: `base`, or the
    /// category's folder under it. The result is always inside `base`.
    pub fn folder_for(&self, base: &Path, category: &str) -> PathBuf {
        let Some(folder) = self.get(category).and_then(|c| c.folder.as_deref()) else {
            return base.to_path_buf();
        };
        // Re-validated at use: the store could have been edited by hand.
        match clean_folder(folder) {
            Ok(Some(f)) => f.split('/').fold(base.to_path_buf(), |p, part| p.join(part)),
            _ => base.to_path_buf(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_folder_is_sent_to_the_shell_and_never_stored() {
        let mut b = CategoryBook::default();
        b.add(CategoryInput { name: "Books".into(), extensions: vec!["epub2".into()], folder: None }).unwrap();

        // The store's schema is unchanged: the field is never written...
        let stored = serde_json::to_string(&b).unwrap();
        assert!(!stored.contains("default_folder"), "{stored}");
        // ...and a store from before it existed still loads.
        let old = stored.clone();
        assert_eq!(serde_json::from_str::<CategoryBook>(&old).unwrap(), b);

        // Additive for the shell (contract 3, no bump): present when there is
        // an automatic folder, omitted when the category has none.
        let shell: Vec<serde_json::Value> = b.list().iter().map(|c| serde_json::to_value(c.for_shell()).unwrap()).collect();
        let by_id = |id: &str| shell.iter().find(|v| v["id"] == id).unwrap().clone();
        assert_eq!(by_id("video")["default_folder"], "Video");
        assert_eq!(by_id("documents")["default_folder"], "Documents");
        let custom = b.list().iter().find(|c| !c.builtin).unwrap().id.clone();
        assert_eq!(by_id(&custom)["default_folder"], "Books");
        assert!(by_id("other").get("default_folder").is_none(), "Other has no subfolder");
        // A renamed built-in keeps its own folder: the default is the
        // built-in's, not whatever it is called now.
        b.update("video", CategoryInput { name: "Movies".into(), extensions: vec!["mkv".into()], folder: None }).unwrap();
        assert_eq!(b.get("video").unwrap().for_shell().default_folder.as_deref(), Some("Video"));
    }

    #[test]
    fn detection_uses_the_last_extension_then_the_mime_type() {
        let b = CategoryBook::default();
        assert_eq!(b.detect("Report.PDF", None), "documents");
        assert_eq!(b.detect("report.pdf.exe", None), "applications");
        assert_eq!(b.detect("clip.mkv", Some("application/octet-stream")), "video");
        assert_eq!(b.detect("download", Some("audio/mpeg")), "audio");
        assert_eq!(b.detect("download", Some("application/x-7z-compressed")), "archives");
        assert_eq!(b.detect("setup", None), OTHER);
        assert_eq!(b.detect(".bashrc", None), OTHER);
    }

    #[test]
    fn folders_cannot_leave_the_download_folder() {
        for bad in ["..", "../x", "a/../../b", "C:\\Windows", "/etc", "\\\\server\\share", "a/b/c/d", "NUL", "con/x", "trailing.", "a:b", "x/./y"] {
            assert_eq!(clean_folder(bad), Err(CategoryError::InvalidFolder), "{bad}");
        }
        assert_eq!(clean_folder(" Media\\Movies "), Ok(Some("Media/Movies".into())));
        assert_eq!(clean_folder(""), Ok(None));

        let mut b = CategoryBook::default();
        let base = Path::new("C:\\Users\\me\\Downloads");
        assert_eq!(b.folder_for(base, "video"), base.join("Video"));
        assert_eq!(b.folder_for(base, OTHER), base);
        assert_eq!(b.folder_for(base, "no-such"), base);
        // A hand-edited store with a hostile folder falls back to the base.
        b.categories[1].folder = Some("..\\..\\Windows".into());
        assert_eq!(b.folder_for(base, "video"), base);
    }

    #[test]
    fn user_categories_are_validated_and_matched_before_built_ins() {
        let mut b = CategoryBook::default();
        let id = b
            .add(CategoryInput { name: "Disk images".into(), extensions: vec![".ISO".into(), "img".into(), "iso".into()], folder: Some("Images".into()) })
            .unwrap();
        assert_eq!(b.get(&id).unwrap().extensions, vec!["iso", "img"]);
        assert_eq!(b.detect("ubuntu.iso", None), id);
        assert_eq!(b.add(CategoryInput { name: "video".into(), extensions: vec![], folder: None }), Err(CategoryError::DuplicateName));
        assert_eq!(b.add(CategoryInput { name: "x".into(), extensions: vec!["tar.gz".into()], folder: None }), Err(CategoryError::InvalidExtension));
        assert_eq!(b.add(CategoryInput { name: "x".into(), extensions: vec![], folder: Some("../up".into()) }), Err(CategoryError::InvalidFolder));
        assert_eq!(b.remove("video"), Err(CategoryError::Builtin));
        b.update("video", CategoryInput { name: "Movies".into(), extensions: vec!["mp4".into()], folder: None }).unwrap();
        assert_eq!(b.folder_for(Path::new("D:\\dl"), "video"), PathBuf::from("D:\\dl"));
        b.remove(&id).unwrap();
        assert_eq!(b.detect("ubuntu.iso", None), "archives");
    }

    #[test]
    fn a_tampered_store_keeps_the_built_ins_and_valid_custom_categories() {
        let json = r#"{"categories":[
            {"id":"custom-1","name":"Books","extensions":["epub"],"folder":"Books","builtin":false},
            {"id":"custom-2","name":"\u202Eexe","extensions":["exe"],"folder":null,"builtin":false},
            {"id":"custom-3","name":"Evil","extensions":["pdf"],"folder":"../../Windows","builtin":false},
            {"id":"video","name":"Video","extensions":[],"folder":"C:\\","builtin":true}
        ]}"#;
        let b: CategoryBook = serde_json::from_str(json).unwrap();
        let b = b.repaired();
        let ids: Vec<&str> = b.list().iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["custom-1", "documents", "video", "audio", "archives", "applications", OTHER]);
        assert_eq!(b.get("video").unwrap().folder.as_deref(), Some("Video"));
        assert_eq!(b.detect("book.epub", None), "custom-1");
    }

    #[test]
    fn a_built_in_keeps_what_the_user_made_of_it() {
        let mut b = CategoryBook::default();
        b.add(CategoryInput { name: "Books".into(), extensions: vec!["epub".into()], folder: Some("Library".into()) }).unwrap();
        b.update("video", CategoryInput { name: "Films".into(), extensions: vec!["mkv".into(), "mp4".into()], folder: Some("Media/My Films".into()) }).unwrap();
        b.update("documents", CategoryInput { name: "Documents".into(), extensions: vec!["pdf".into()], folder: None }).unwrap();
        b.update(OTHER, CategoryInput { name: "Everything else".into(), extensions: vec![], folder: Some("Misc".into()) }).unwrap();
        b.set_torrent_policy("audio", Some(TorrentCategoryPolicy { download_limit_bps: Some(1 << 20), ..Default::default() })).unwrap();

        let stored = serde_json::to_string(&b).unwrap();
        let read = serde_json::from_str::<CategoryBook>(&stored).unwrap().repaired();
        assert_eq!(read, b, "what was saved is what is read");
        assert_eq!(read.detect("clip.mkv", None), "video");
        assert_eq!(read.detect("clip.avi", None), OTHER, "the extensions the user left out stay out");
        let base = Path::new(if cfg!(windows) { "D:\\dl" } else { "/dl" });
        assert_eq!(read.folder_for(base, "documents"), base.to_path_buf());
        assert_eq!(read.folder_for(base, OTHER), base.join("Misc"));
    }

    #[test]
    fn a_built_in_that_would_not_pass_an_edit_goes_back_field_by_field() {
        let json = r#"{"categories":[
            {"id":"custom-1","name":"Films","extensions":["mkv"],"folder":null,"builtin":false},
            {"id":"video","name":"films","extensions":["mp4"],"folder":"..\\..\\Windows","builtin":true,"mime_prefixes":["application/"]},
            {"id":"audio","name":"\u202Emp3","extensions":["tar.gz"],"folder":"Sound","builtin":true},
            {"id":"documents","name":"Papers","extensions":["pdf"],"builtin":true},
            {"id":"other","name":"Other","extensions":["exe"],"folder":"Misc","builtin":true}
        ]}"#;
        let b = serde_json::from_str::<CategoryBook>(json).unwrap().repaired();
        let get = |id: &str| b.get(id).unwrap().clone();
        let default = |id: &str| defaults().into_iter().find(|d| d.id == id).unwrap();
        // A name another category has, a hostile folder: those go back; the
        // valid extensions stay; the MIME types are never the store's.
        assert_eq!(get("video").name, "Video");
        assert_eq!(get("video").extensions, ["mp4"]);
        assert_eq!(get("video").folder.as_deref(), Some("Video"));
        assert_eq!(get("video").mime_prefixes, default("video").mime_prefixes);
        // A name with a direction override and an invalid extension go back;
        // the valid folder stays.
        assert_eq!(get("audio").name, "Audio");
        assert_eq!(get("audio").extensions, default("audio").extensions);
        assert_eq!(get("audio").folder.as_deref(), Some("Sound"));
        // A folder the store does not name is no folder (a portable import
        // takes away one it cannot use).
        assert_eq!(get("documents").name, "Papers");
        assert_eq!(get("documents").folder, None);
        // "Other" never has rules of its own.
        assert!(get(OTHER).extensions.is_empty());
        assert_eq!(get(OTHER).folder.as_deref(), Some("Misc"));
        // Built-ins the store does not have are their defaults.
        assert_eq!(get("archives"), default("archives"));
        assert_eq!(get("applications"), default("applications"));
        let ids: Vec<&str> = b.list().iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["custom-1", "documents", "video", "audio", "archives", "applications", OTHER]);
    }
}
