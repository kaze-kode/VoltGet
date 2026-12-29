// SPDX-License-Identifier: AGPL-3.0-only
//! Where libtorrent's resume data is kept, and when it may be believed.
//!
//! Each torrent has two files under the engine's folder, named by its key
//! (never by its name):
//!
//! * `<key>.resume` — libtorrent's own resume data, as it gave it but without
//!   its tracker and web seed addresses (never on disk: they can carry a
//!   passkey; the engine is given them again on every add);
//! * `<key>.meta.json` — what the files looked like when it was saved.
//!
//! The blob is written first and the description second, each through a
//! temporary file that is flushed and then renamed into place, so a
//! description always describes a complete blob.
//!
//! **Ambiguity means a full check.** The resume data is used only when the
//! description agrees with the files on disk now. Otherwise the torrent is
//! added without it and libtorrent hashes what is there: every valid piece is
//! kept (nothing verified is fetched again), at the cost of reading the files.
//! In particular a torrent that was running when VoltGet stopped without
//! shutting down cleanly is always checked: its last resume data may describe
//! fewer pieces than were written, or (after a power loss) more pieces than
//! reached the disk.
//!
//! **Forgotten means forgotten.** Resume data arrives from libtorrent on its
//! own schedule, so a save can be under way when the torrent is forgotten
//! ("check again", removal). Each key has a generation that `forget` moves
//! on; a save made for an earlier generation is refused, and saves and
//! forgets never interleave. Without it a late save brought back data from
//! before the forget — and, written after the user's change to the files,
//! described them as they now are, so it was believed (found by test:
//! "check again" passed a damaged file 4 times in 20).

use std::io::Write;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// What a torrent's files looked like when its resume data was saved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sidecar {
    pub format: u32,
    pub engine: String,
    /// Seconds since the epoch.
    pub saved_at: u64,
    pub save_path: PathBuf,
    /// Whether the torrent was running (could still be writing) at the time.
    pub active: bool,
    /// Every real file, as it was: present or not, size and modification time.
    pub files: Vec<FileState>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileState {
    pub path: PathBuf,
    /// `None`: the file did not exist.
    pub size: Option<u64>,
    /// Seconds since the epoch.
    pub mtime: Option<u64>,
}

pub const FORMAT: u32 = 1;

/// Mtime resolution and clock skew between the save and the file write.
const SLACK: Duration = Duration::from_secs(2);

/// Why stored resume data was not used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Distrust {
    Missing,
    Unreadable,
    OtherFormat,
    MovedElsewhere,
    FileChanged(PathBuf),
    RunningAtUncleanStop,
}

pub struct Store {
    dir: PathBuf,
    /// Each key's generation (absent: 0). Held while saving or forgetting.
    generations: Mutex<HashMap<String, u64>>,
    /// How saving goes ([`Self::saves`]). Taken last, for a moment.
    saves: Mutex<Saves>,
}

#[derive(Default)]
struct Saves {
    /// Something was saved, or could not be, since this store was opened.
    tried: bool,
    /// The keys whose last save failed, and why, in the system's words.
    failing: BTreeMap<String, String>,
}

fn secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn file_state(path: &Path) -> FileState {
    match std::fs::metadata(path) {
        Ok(m) => FileState { path: path.to_path_buf(), size: Some(m.len()), mtime: m.modified().ok().map(secs) },
        Err(_) => FileState { path: path.to_path_buf(), size: None, mtime: None },
    }
}

/// Write `bytes` to `path` so that a crash leaves either the old file or the
/// new one, never half of one.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = path.with_extension(format!("{}.tmp", path.extension().and_then(|e| e.to_str()).unwrap_or("")));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path)
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        let _ = std::fs::create_dir_all(&dir);
        Self { dir, generations: Mutex::new(HashMap::new()), saves: Mutex::default() }
    }

    /// `key`'s generation now: pass it to [`Self::save_as_of`] by a save
    /// whose data may be older than a forget that happens meanwhile.
    pub fn generation(&self, key: &str) -> u64 {
        self.generations.lock().unwrap().get(key).copied().unwrap_or(0)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn blob(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.resume"))
    }

    fn side(&self, key: &str) -> PathBuf {
        self.dir.join(format!("{key}.meta.json"))
    }

    /// Keep `resume` for the torrent `key`, with what its `files` look like now.
    pub fn save(&self, key: &str, resume: &[u8], save_path: &Path, files: &[PathBuf], active: bool) -> std::io::Result<()> {
        let generations = self.generations.lock().unwrap();
        let written = self.write(key, resume, save_path, files, active, &generations);
        self.note(key, &written);
        written
    }

    /// [`Self::save`], unless `key` was forgotten since `generation` was
    /// read: then nothing is written and `Ok(false)` says so.
    pub fn save_as_of(&self, key: &str, generation: u64, resume: &[u8], save_path: &Path, files: &[PathBuf], active: bool) -> std::io::Result<bool> {
        let generations = self.generations.lock().unwrap();
        if generations.get(key).copied().unwrap_or(0) != generation {
            return Ok(false);
        }
        let written = self.write(key, resume, save_path, files, active, &generations);
        self.note(key, &written);
        written.map(|()| true)
    }

    /// Note how a save of `key` ended. The log has it when saves of it begin
    /// to fail and when one works again, not at every try; the kind and the
    /// system's text only, never a path.
    fn note(&self, key: &str, written: &std::io::Result<()>) {
        let mut saves = self.saves.lock().unwrap();
        saves.tried = true;
        match written {
            Err(e) => {
                if saves.failing.insert(key.to_string(), e.to_string()).is_none() {
                    tracing::warn!(kind = ?e.kind(), error = %e, "a torrent's resume data could not be saved; until it is, its files may be checked again at the next start");
                }
            }
            Ok(()) => {
                if saves.failing.remove(key).is_some() {
                    tracing::info!("a torrent's resume data is being saved again");
                }
            }
        }
    }

    /// How saving goes: `None` before the first try, `Err` with why while the
    /// last save of any torrent failed.
    pub fn saves(&self) -> Option<Result<(), String>> {
        let saves = self.saves.lock().unwrap();
        saves.tried.then(|| saves.failing.values().next().map_or(Ok(()), |why| Err(why.clone())))
    }

    /// The keys whose last save failed.
    pub fn failing(&self) -> Vec<String> {
        self.saves.lock().unwrap().failing.keys().cloned().collect()
    }

    /// Nothing more is saved for `key` (its torrent left the engine), so a
    /// save of it that failed is no longer one to make good.
    pub fn let_go(&self, key: &str) {
        self.saves.lock().unwrap().failing.remove(key);
    }

    /// Write both files; the caller holds the generations (`_held`).
    fn write(&self, key: &str, resume: &[u8], save_path: &Path, files: &[PathBuf], active: bool, _held: &HashMap<String, u64>) -> std::io::Result<()> {
        // No address on disk: a tracker passkey or a signed web seed would be
        // written in plain text. The engine is given them again on every add.
        // Unreadable resume data is not written at all (the next start checks).
        let resume = crate::share::without_addresses(resume).ok_or_else(|| std::io::Error::other("resume data could not be read"))?;
        write_atomic(&self.blob(key), &resume)?;
        let side = Sidecar {
            format: FORMAT,
            engine: format!("libtorrent {}", voltget_torrent_lt::version()),
            saved_at: secs(SystemTime::now()),
            save_path: save_path.to_path_buf(),
            active,
            files: files.iter().map(|p| file_state(p)).collect(),
        };
        let json = serde_json::to_vec(&side).map_err(std::io::Error::other)?;
        write_atomic(&self.side(key), &json)
    }

    /// The resume data for `key`, if it may be believed for a torrent saved
    /// in `save_path` with these `files`, after a stop that was clean or not.
    pub fn load(&self, key: &str, save_path: &Path, files: &[PathBuf], unclean: bool) -> Result<Vec<u8>, Distrust> {
        let blob = std::fs::read(self.blob(key)).map_err(|_| Distrust::Missing)?;
        let side: Sidecar = std::fs::read(self.side(key))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .ok_or(Distrust::Unreadable)?;
        if side.format != FORMAT {
            return Err(Distrust::OtherFormat);
        }
        if side.save_path != save_path {
            return Err(Distrust::MovedElsewhere);
        }
        if unclean && side.active {
            return Err(Distrust::RunningAtUncleanStop);
        }
        for path in files {
            let now = file_state(path);
            let then = side.files.iter().find(|f| f.path == *path);
            let changed = match then {
                None => now.size.is_some(),
                Some(then) => {
                    then.size != now.size
                        || match (then.mtime, now.mtime) {
                            (Some(_), Some(m)) => m > side.saved_at + SLACK.as_secs(),
                            (None, Some(_)) => true,
                            _ => false,
                        }
                }
            };
            if changed {
                return Err(Distrust::FileChanged(path.clone()));
            }
        }
        Ok(blob)
    }

    /// Drop what is kept for `key`: the next start checks its files from
    /// nothing, and no save begun before this one lands after it. A save of
    /// it that failed stays noted: its torrent may be added again at once, and
    /// one that is not is let go of by the engine ([`Self::let_go`]).
    pub fn forget(&self, key: &str) {
        let mut generations = self.generations.lock().unwrap();
        *generations.entry(key.to_string()).or_insert(0) += 1;
        let _ = std::fs::remove_file(self.blob(key));
        let _ = std::fs::remove_file(self.side(key));
    }

    pub fn has(&self, key: &str) -> bool {
        self.blob(key).exists()
    }

    /// For each of `files`, whether it is as the last save of `key` (in
    /// `save_path`) described it: there then and now, of the same length and
    /// with the same time of last writing. Stricter than [`Self::load`]: a
    /// file put in its place has its own time, an older one too.
    pub fn as_left(&self, key: &str, save_path: &Path, files: &[PathBuf]) -> Vec<bool> {
        let side: Option<Sidecar> = std::fs::read(self.side(key)).ok().and_then(|b| serde_json::from_slice(&b).ok());
        let side = side.filter(|s| s.format == FORMAT && s.save_path == save_path);
        files
            .iter()
            .map(|path| {
                let now = file_state(path);
                now.size.is_some() && now.mtime.is_some() && side.as_ref().is_some_and(|s| s.files.contains(&now))
            })
            .collect()
    }

    /// The files were moved (`moved`: each old path and its new one) from
    /// `from` to `to`: describe them where they are now — only if every one
    /// arrived as it was described (same size, not written since) and none is
    /// left at its old place. Otherwise what was kept is forgotten and the
    /// next start checks the files. Returns whether it was kept.
    pub fn relocate(&self, key: &str, from: &Path, to: &Path, moved: &[(PathBuf, PathBuf)]) -> bool {
        let generations = self.generations.lock().unwrap();
        let kept = (|| {
            let blob = std::fs::read(self.blob(key)).ok()?;
            let mut side: Sidecar = serde_json::from_slice(&std::fs::read(self.side(key)).ok()?).ok()?;
            if side.format != FORMAT || side.save_path != from {
                return None;
            }
            for f in &mut side.files {
                let (_, new) = moved.iter().find(|(old, _)| *old == f.path)?;
                let now = file_state(new);
                let then = f.clone();
                let changed = then.size != now.size
                    || match (then.mtime, now.mtime) {
                        (Some(_), Some(m)) => m > side.saved_at + SLACK.as_secs(),
                        (None, Some(_)) => true,
                        _ => false,
                    };
                if changed || (then.size.is_some() && f.path.exists()) {
                    return None;
                }
                f.path = new.clone();
            }
            side.save_path = to.to_path_buf();
            let json = serde_json::to_vec(&side).ok()?;
            write_atomic(&self.blob(key), &blob).ok()?;
            write_atomic(&self.side(key), &json).ok()
        })()
        .is_some();
        if !kept {
            drop(generations);
            self.forget(key);
        }
        kept
    }
}

/// The marker that says an engine is running. Present at start: the last
/// session did not end cleanly.
pub struct SessionMarker {
    path: PathBuf,
}

impl SessionMarker {
    /// Take the marker; returns whether the previous session ended uncleanly.
    pub fn take(dir: &Path) -> (Self, bool) {
        let path = dir.join("SESSION.lock");
        let unclean = path.exists();
        let _ = std::fs::create_dir_all(dir);
        let _ = write_atomic(&path, format!("{}", std::process::id()).as_bytes());
        (Self { path }, unclean)
    }

    /// A clean end: every torrent's resume data was saved.
    pub fn release(&self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
#[allow(clippy::cloned_ref_to_slice_refs)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("voltget-resume-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_file_is_as_it_was_left_only_with_its_own_time_too() {
        let d = scratch("as-left");
        let (a, b, gone) = (d.join("a.bin"), d.join("b.bin"), d.join("gone.bin"));
        std::fs::write(&a, b"0123").unwrap();
        std::fs::write(&b, b"4567").unwrap();
        let store = Store::new(d.join("lt"));
        let all = [a.clone(), b.clone(), gone];
        assert_eq!(store.as_left("k", &d, &all), [false; 3], "nothing was ever saved");
        store.save("k", b"d6:resumei1ee", &d, &all, false).unwrap();
        assert_eq!(store.as_left("k", &d, &all), [true, true, false]);
        assert_eq!(store.as_left("k", &d.join("elsewhere"), &all), [false; 3]);
        // Another file in its place: older than the one that was there.
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(86_400);
        std::fs::write(&b, b"mine").unwrap();
        std::fs::OpenOptions::new().write(true).open(&b).unwrap().set_modified(old).unwrap();
        assert_eq!(store.as_left("k", &d, &all), [true, false, false]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn resume_data_is_believed_only_while_the_files_are_as_they_were() {
        let d = scratch("trust");
        let data = d.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let f = data.join("a.bin");
        std::fs::write(&f, b"0123").unwrap();
        let store = Store::new(d.join("lt"));
        store.save("k", b"d6:resumei1ee", &data, &[f.clone()], false).unwrap();
        assert_eq!(store.load("k", &data, &[f.clone()], false).unwrap(), b"d6:resumei1ee");

        // Elsewhere: not believed.
        assert_eq!(store.load("k", &d, &[f.clone()], false), Err(Distrust::MovedElsewhere));
        // Running when VoltGet stopped uncleanly: not believed.
        store.save("k", b"d6:resumei1ee", &data, &[f.clone()], true).unwrap();
        assert_eq!(store.load("k", &data, &[f.clone()], true), Err(Distrust::RunningAtUncleanStop));
        assert!(store.load("k", &data, &[f.clone()], false).is_ok(), "a clean stop trusts it");
        // A file that grew: not believed.
        std::fs::write(&f, b"0123456").unwrap();
        assert!(matches!(store.load("k", &data, &[f.clone()], false), Err(Distrust::FileChanged(_))));
        // A file that appeared where there was none: not believed.
        let g = data.join("b.bin");
        store.save("k", b"d6:resumei1ee", &data, &[f.clone(), g.clone()], false).unwrap();
        std::fs::write(&g, b"x").unwrap();
        assert!(matches!(store.load("k", &data, &[f.clone(), g.clone()], false), Err(Distrust::FileChanged(_))));
        // A description that is not readable: not believed.
        std::fs::write(d.join("lt").join("k.meta.json"), b"{").unwrap();
        assert_eq!(store.load("k", &data, &[f.clone()], false), Err(Distrust::Unreadable));
        store.forget("k");
        assert_eq!(store.load("k", &data, &[f.clone()], false), Err(Distrust::Missing));
    }

    #[test]
    fn resume_data_is_kept_without_its_addresses() {
        let d = scratch("addresses");
        let data = d.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let store = Store::new(d.join("lt"));
        let blob = b"d4:infod4:name1:xe5:peers0:8:trackersll40:https://t.example/PASSKEY123456/announceee8:url-listl22:https://w.example/?s=1ee";
        store.save("k", blob, &data, &[], false).unwrap();
        let kept = std::fs::read(d.join("lt").join("k.resume")).unwrap();
        assert_eq!(kept, b"d4:infod4:name1:xe5:peers0:e", "every other key as it was");
        // Not readable: nothing written.
        assert!(store.save("j", b"not bencode", &data, &[], false).is_err());
        assert!(!d.join("lt").join("j.resume").exists());
    }

    #[test]
    fn a_save_begun_before_a_forget_does_not_bring_the_data_back() {
        let d = scratch("forget-race");
        let data = d.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let f = data.join("a.bin");
        std::fs::write(&f, b"0123").unwrap();
        let store = Store::new(d.join("lt"));
        // A save that read the generation, then a forget, then the save lands.
        let before = store.generation("k");
        store.forget("k");
        assert!(!store.save_as_of("k", before, b"d3:oldi1ee", &data, &[f.clone()], false).unwrap(), "refused");
        assert_eq!(store.load("k", &data, &[f.clone()], false), Err(Distrust::Missing));
        // A save for the generation after the forget is kept.
        let now = store.generation("k");
        assert!(store.save_as_of("k", now, b"d3:newi1ee", &data, &[f.clone()], false).unwrap());
        assert_eq!(store.load("k", &data, &[f], false).unwrap(), b"d3:newi1ee");
    }

    /// A-12: a save that fails is known, with why, until that torrent's data
    /// is saved or there is nothing more to save of it.
    #[test]
    fn a_save_that_failed_is_known_until_one_works() {
        let d = scratch("failing");
        let data = d.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let store = Store::new(d.join("lt"));
        assert_eq!(store.saves(), None, "nothing was tried yet, so nothing is said to work");
        store.save("a", b"d1:ai1ee", &data, &[], true).unwrap();
        assert_eq!(store.saves(), Some(Ok(())));

        // A folder at the name: the rename to it is what fails.
        for key in ["b", "c"] {
            std::fs::create_dir(d.join("lt").join(format!("{key}.resume"))).unwrap();
            assert!(store.save_as_of(key, store.generation(key), b"d1:ai1ee", &data, &[], true).is_err());
        }
        assert!(matches!(store.saves(), Some(Err(why)) if !why.is_empty()));
        assert_eq!(store.failing(), ["b", "c"]);
        // Another torrent's data being saved does not end it.
        store.save("a", b"d1:ai2ee", &data, &[], true).unwrap();
        assert!(matches!(store.saves(), Some(Err(_))));

        std::fs::remove_dir(d.join("lt").join("b.resume")).unwrap();
        assert!(store.save_as_of("b", store.generation("b"), b"d1:ai1ee", &data, &[], true).unwrap());
        assert_eq!(store.failing(), ["c"]);
        // Neither a forget nor the save it refuses says anything of the disk:
        // a torrent started again after an error is forgotten and added at
        // once, and nothing was saved. It ends when the torrent is let go of.
        let before = store.generation("c");
        store.forget("c");
        assert!(!store.save_as_of("c", before, b"d1:ai1ee", &data, &[], true).unwrap());
        assert!(matches!(store.saves(), Some(Err(_))), "nothing was saved, so nothing is said to work again");
        store.let_go("c");
        assert_eq!(store.saves(), Some(Ok(())));
    }

    #[test]
    fn a_marker_left_behind_says_the_last_stop_was_not_clean() {
        let d = scratch("marker");
        let (m, unclean) = SessionMarker::take(&d);
        assert!(!unclean);
        let (_m2, unclean) = SessionMarker::take(&d);
        assert!(unclean, "nobody released it");
        m.release();
        let (_m3, unclean) = SessionMarker::take(&d);
        assert!(!unclean);
    }
}
