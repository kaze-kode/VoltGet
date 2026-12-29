// SPDX-License-Identifier: AGPL-3.0-only
//! Folders on another computer (`\\server\share`, a mapped drive; on Linux a
//! mounted NFS, SMB or SSH folder, or one opened in the file manager).
//!
//! Asking Windows about a file on a server that is switched off takes as long
//! as Windows keeps trying to reach it: 42 s measured for one `exists()`
//! (RC4). Asked while the Core's lock was held, that stood still for every
//! download, list and button; asked at start, the window opened that much
//! later. So the disk is asked with no lock held, off the async threads, and
//! a start waits for such a server only for a moment.

use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

/// How long a start waits, for all of them together, for the servers its
/// downloads are saved on.
pub(crate) const ANSWERS_WITHIN: Duration = Duration::from_secs(2);

/// The share, mapped drive or network mount `path` is on; `None` for a disk
/// of this computer. Reads the path and the drive or mount table only, never
/// the server. Always `None` where the system gives no such sign (Android).
pub(crate) fn far_root(path: &Path) -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(root) = tests::pretended_root(path) {
        return Some(root);
    }
    root_of(path)
}

#[cfg(windows)]
fn root_of(path: &Path) -> Option<PathBuf> {
    use std::path::Prefix;
    let mut parts = path.components();
    let Some(Component::Prefix(prefix)) = parts.next() else { return None };
    match prefix.kind() {
        Prefix::UNC(..) | Prefix::VerbatimUNC(..) => Some(PathBuf::from(prefix.as_os_str()).join("\\")),
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => is_mapped(letter).then(|| PathBuf::from(format!("{}:\\", letter as char))),
        _ => None,
    }
}

#[cfg(windows)]
fn is_mapped(letter: u8) -> bool {
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    const DRIVE_REMOTE: u32 = 4;
    let root: Vec<u16> = format!("{}:\\", letter as char).encode_utf16().chain(Some(0)).collect();
    // SAFETY: a NUL-terminated string that outlives the call.
    unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_REMOTE }
}

#[cfg(target_os = "linux")]
fn root_of(path: &Path) -> Option<PathBuf> {
    use std::sync::{Arc, Mutex};
    use std::time::Instant;
    // Asked for every unfinished download at start: the table is read once
    // for all of them.
    static TABLE: Mutex<Option<(Instant, Arc<Vec<Mount>>)>> = Mutex::new(None);
    let mounts = {
        let mut table = TABLE.lock().unwrap_or_else(|e| e.into_inner());
        match &*table {
            Some((read, mounts)) if read.elapsed() < Duration::from_secs(2) => mounts.clone(),
            _ => {
                let mounts = Arc::new(mounts(&std::fs::read("/proc/self/mountinfo").unwrap_or_default()));
                *table = Some((Instant::now(), mounts.clone()));
                mounts
            }
        }
    };
    far_mount(&mounts, path, |p| std::fs::read_link(p).ok())
}

#[cfg(not(any(windows, target_os = "linux")))]
fn root_of(_: &Path) -> Option<PathBuf> {
    None
}

/// Where something is mounted, and whether what it shows is elsewhere.
#[cfg(target_os = "linux")]
struct Mount {
    at: PathBuf,
    far: bool,
    /// The desktop's own network folders: one mount, a folder a server.
    many: bool,
}

/// `/proc/self/mountinfo`: the fifth field is the folder, the first after a
/// lone `-` the kind. Blanks in a name are written `\040`.
#[cfg(target_os = "linux")]
fn mounts(table: &[u8]) -> Vec<Mount> {
    use std::os::unix::ffi::OsStringExt;
    const FAR: [&[u8]; 16] = [
        b"nfs", b"nfs4", b"cifs", b"smb3", b"smbfs", b"afs", b"ceph", b"9p", b"autofs", b"fuse.sshfs", b"fuse.rclone", b"fuse.glusterfs",
        b"fuse.davfs", b"fuse.davfs2", b"fuse.smbnetfs", b"fuse.curlftpfs",
    ];
    let line = |line: &[u8]| {
        let fields: Vec<&[u8]> = line.split(|b| *b == b' ').collect();
        let kind = *fields.get(fields.iter().skip(6).position(|f| *f == b"-")? + 7)?;
        let (raw, mut at, mut i) = (*fields.get(4)?, Vec::new(), 0);
        while i < raw.len() {
            let octal = raw.get(i + 1..i + 4).filter(|o| raw[i] == b'\\' && o.iter().all(|d| (b'0'..=b'7').contains(d)));
            match octal {
                Some(o) => {
                    at.push(o.iter().fold(0u8, |n, d| n.wrapping_mul(8).wrapping_add(d - b'0')));
                    i += 4;
                }
                None => {
                    at.push(raw[i]);
                    i += 1;
                }
            }
        }
        let many = kind == b"fuse.gvfsd-fuse";
        Some(Mount { at: std::ffi::OsString::from_vec(at).into(), far: many || FAR.contains(&kind), many })
    };
    table.split(|b| *b == b'\n').filter_map(line).collect()
}

/// The far mount `path` leads to. Links are followed one at a time, and
/// never one that lies on a far mount: reading that would ask its server.
#[cfg(target_os = "linux")]
fn far_mount(mounts: &[Mount], path: &Path, link: impl Fn(&Path) -> Option<PathBuf>) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut left: Vec<std::ffi::OsString> = path.components().rev().map(|c| c.as_os_str().to_os_string()).collect();
    let (mut at, mut links) = (PathBuf::from("/"), 0);
    while let Some(part) = left.pop() {
        match Path::new(&part).components().next() {
            Some(Component::RootDir) => at = PathBuf::from("/"),
            Some(Component::ParentDir) => {
                at.pop();
            }
            Some(Component::Normal(_)) => at.push(&part),
            _ => continue,
        }
        // The last one mounted at a folder is the one seen there.
        if let Some(m) = mounts.iter().rev().find(|m| m.at == at).filter(|m| m.far) {
            let server = left.last().filter(|_| m.many);
            return Some(server.map_or_else(|| at.clone(), |s| at.join(s)));
        }
        if let Some(to) = link(&at).filter(|_| links < 40) {
            links += 1;
            at.pop();
            left.extend(to.components().rev().map(|c| c.as_os_str().to_os_string()));
        }
    }
    None
}

/// `voltget_core::naming::path_in_use`, off the async threads.
pub(crate) async fn in_use(path: PathBuf) -> bool {
    tokio::task::spawn_blocking(move || {
        #[cfg(test)]
        tests::pretend_to_wait(&path);
        voltget_core::naming::path_in_use(&path)
    })
    .await
    .unwrap_or(false)
}

/// Ask for `folder` once, with nothing held, when it is on another computer.
/// Windows remembers for a while that a server did not answer, so what is
/// asked under a lock right after this does not wait for it again.
pub(crate) async fn warm(folder: PathBuf) {
    if far_root(&folder).is_some() {
        in_use(folder).await;
    }
}

/// Which of the shares and mapped drives `paths` are on did not answer
/// within [`ANSWERS_WITHIN`]. All are asked at the same time.
pub(crate) async fn silent_roots(paths: impl Iterator<Item = PathBuf>) -> HashSet<PathBuf> {
    let roots: HashSet<PathBuf> = paths.filter_map(|p| far_root(&p)).collect();
    let asked: Vec<_> = roots.into_iter().map(|r| (r.clone(), tokio::spawn(in_use(r)))).collect();
    let deadline = tokio::time::Instant::now() + ANSWERS_WITHIN;
    let mut silent = HashSet::new();
    for (root, answer) in asked {
        if tokio::time::timeout_at(deadline, answer).await.is_err() {
            tracing::warn!(root = %root.display(), "this network folder does not answer; VoltGet starts without it");
            silent.insert(root);
        }
    }
    silent
}

/// Whether `path` is on one of `roots` ([`silent_roots`]).
pub(crate) fn on_any(roots: &HashSet<PathBuf>, path: &Path) -> bool {
    !roots.is_empty() && far_root(path).is_some_and(|r| roots.contains(&r))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A folder of this name stands for a share whose server is off: it is
    /// far, and every question about it takes [`PRETENDED_WAIT`].
    pub(crate) const PRETENDED: &str = "server-that-is-off";
    pub(crate) const PRETENDED_WAIT: Duration = Duration::from_secs(6);

    pub(super) fn pretended_root(path: &Path) -> Option<PathBuf> {
        path.ancestors().find(|a| a.file_name().is_some_and(|n| n == PRETENDED)).map(Path::to_path_buf)
    }

    pub(super) fn pretend_to_wait(path: &Path) {
        if pretended_root(path).is_some() {
            std::thread::sleep(PRETENDED_WAIT);
        }
    }

    #[cfg(windows)]
    #[test]
    fn a_share_is_far_and_this_computers_disks_are_not() {
        for far in [r"\\nas\films\a.mkv", r"\\?\UNC\nas\films\a.mkv"] {
            assert!(far_root(Path::new(far)).is_some(), "{far}");
        }
        assert_eq!(far_root(Path::new(r"\\nas\films\a\b.mkv")), far_root(Path::new(r"\\nas\films\c.mkv")), "one server is asked once");
        assert_eq!(far_root(&std::env::temp_dir()), None);
        assert_eq!(far_root(Path::new("relative.bin")), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_network_mount_is_far_also_through_a_link_and_this_computers_disks_are_not() {
        let table = b"22 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw\n\
            90 22 0:50 / /mnt/nas rw shared:2 master:3 - nfs4 nas:/films rw\n\
            91 22 0:51 / /mnt/my\\040films rw - cifs //nas/films rw\n\
            92 22 8:17 / /media/stick rw - vfat /dev/sdb1 rw\n\
            93 22 0:52 / /run/user/1000/gvfs rw - fuse.gvfsd-fuse gvfsd-fuse rw\n\
            94 22 0:53 / /net/disk rw - autofs systemd-1 rw\n\
            95 94 8:18 / /net/disk rw - ext4 /dev/sdc1 rw\n\
            a line that is none\n";
        let mounts = mounts(table);
        assert_eq!(mounts.len(), 7);
        let far = |p: &str| {
            far_mount(&mounts, Path::new(p), |p| match p.to_str()? {
                "/home/me/NAS" => Some("/mnt/nas".into()),
                "/home/me/near" => Some("../../media/stick".into()),
                "/home/me/round" => Some("round".into()),
                // By whole names: /mnt/nasty is not on /mnt/nas.
                on_it if Path::new(on_it).starts_with("/mnt/nas") => panic!("{on_it}: the server was asked"),
                _ => None,
            })
        };
        assert_eq!(far("/mnt/nas/a/b.mkv"), Some("/mnt/nas".into()));
        assert_eq!(far("/mnt/nas"), Some("/mnt/nas".into()));
        assert_eq!(far("/mnt/my films/a.mkv"), Some("/mnt/my films".into()));
        assert_eq!(far("/home/me/NAS/a.mkv"), Some("/mnt/nas".into()));
        assert_eq!(far("/home/me/../me/NAS/a.mkv"), Some("/mnt/nas".into()));
        assert_eq!(far("/run/user/1000/gvfs/smb-share:server=nas/a.mkv"), Some("/run/user/1000/gvfs/smb-share:server=nas".into()));
        for near in ["/mnt/nasty/a", "/home/me/a", "/home/me/near/a", "/home/me/round/a", "/media/stick/a", "/net/disk/a", "relative"] {
            assert_eq!(far(near), None, "{near}");
        }
        assert_eq!(far_root(&std::env::temp_dir()), None);
    }

    use crate::{CoreConfig, CreateDownloadRequest, VoltGetCore};
    use std::time::Instant;

    const QUICK: Duration = Duration::from_secs(2);

    struct Dirs(PathBuf);

    impl Drop for Dirs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn dirs(tag: &str) -> Dirs {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let d = std::env::temp_dir().join(format!("voltget-far-{tag}-{}-{}", std::process::id(), NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        std::fs::create_dir_all(d.join("near")).unwrap();
        Dirs(d)
    }

    async fn core(d: &Dirs) -> std::sync::Arc<VoltGetCore> {
        let mut cfg = CoreConfig::new(d.0.join("state"), d.0.join("near"));
        cfg.schedule_ticks = false;
        std::sync::Arc::new(VoltGetCore::start(cfg).await.unwrap())
    }

    fn to_the_silent_server(d: &Dirs) -> CreateDownloadRequest {
        let mut req = CreateDownloadRequest::new("http://127.0.0.1:9/film.bin".to_string(), d.0.join(PRETENDED).display().to_string());
        req.start_immediately = false;
        req
    }

    /// While one download waits for the folder it is to be saved in, the
    /// Core answers everything else, and adds a download saved elsewhere.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_folder_whose_server_is_off_holds_up_only_its_own_download() {
        let d = dirs("lock");
        let core = core(&d).await;
        let (c, req) = (core.clone(), to_the_silent_server(&d));
        let began = Instant::now();
        let adding = tokio::spawn(async move { c.create_download(req).await });
        let (c, req) = (core.clone(), to_the_silent_server(&d));
        let previewing = tokio::spawn(async move { c.preview_destination(&req).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        let asked = Instant::now();
        core.list_downloads().await;
        assert!(asked.elapsed() < QUICK, "the list took {:?}", asked.elapsed());
        let mut near = CreateDownloadRequest::new("http://127.0.0.1:9/near.bin", "");
        near.start_immediately = false;
        let asked = Instant::now();
        core.create_download(near).await.unwrap();
        assert!(asked.elapsed() < QUICK, "another download took {:?} to add", asked.elapsed());
        assert!(!adding.is_finished(), "the test's own wait did not happen");
        let id = adding.await.unwrap().unwrap();
        assert!(began.elapsed() >= PRETENDED_WAIT);
        assert_eq!(core.get_download(id).await.unwrap().summary.file_name, "film.bin");
        previewing.await.unwrap();
        core.shutdown().await.unwrap();
    }

    /// VoltGet starts within a moment also when unfinished downloads are
    /// saved on a server that is off.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_start_does_not_wait_for_a_server_that_is_off() {
        let d = dirs("start");
        let first = core(&d).await;
        let id = first.create_download(to_the_silent_server(&d)).await.unwrap();
        first.pause(id).await.unwrap();
        first.shutdown().await.unwrap();
        drop(first);
        let began = Instant::now();
        let second = core(&d).await;
        assert!(began.elapsed() < ANSWERS_WITHIN + QUICK, "VoltGet took {:?} to start", began.elapsed());
        assert_eq!(second.list_downloads().await.len(), 1);
        second.shutdown().await.unwrap();
    }

    /// Names stay free of each other: what is on disk and what another
    /// download is to have are both passed over, in any mix.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_free_name_passes_over_files_and_other_downloads() {
        let d = dirs("names");
        let core = core(&d).await;
        std::fs::write(d.0.join("near").join("a.bin"), b"x").unwrap();
        std::fs::write(d.0.join("near").join("a (2).bin"), b"x").unwrap();
        let mut names = Vec::new();
        for _ in 0..3 {
            let mut req = CreateDownloadRequest::new("http://127.0.0.1:9/a.bin", "");
            req.start_immediately = false;
            let id = core.create_download(req).await.unwrap();
            names.push(core.get_download(id).await.unwrap().summary.file_name);
        }
        assert_eq!(names, ["a (1).bin", "a (3).bin", "a (4).bin"]);
        core.shutdown().await.unwrap();
    }
}
