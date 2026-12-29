// SPDX-License-Identifier: AGPL-3.0-only
//! Archives to test against, and an engine that does not need 7-Zip.
//!
//! Two different jobs:
//!
//! * [`zip`] and [`tar`] write real archives, byte for byte, with no tool
//!   involved — including the ones no ordinary tool will make for you, like
//!   a ZIP whose entry is called `..\..\escaped.txt` or a TAR holding a
//!   symlink out of the tree. Tests that drive real 7-Zip use these, so what
//!   is tested is a genuine archive rather than a description of one.
//! * [`FakeEngine`] answers as an engine would, on command. It is what the
//!   Core's own tests use: they are about the lifecycle — what a restart
//!   finds, what a cancel leaves, what happens when a password is wrong —
//!   and those must be exact and fast, with no process anywhere.
//!
//! Behind `test-support`, so none of it is in the product.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use crate::{
    ArchiveEngine, ArchiveEntry, ArchiveError, ArchiveInfo, ArchiveTask, Availability, ExtractionProgress, ExtractionRequest,
    ExtractionResult, Fut,
};

/// One entry for [`zip`] or [`tar`].
#[derive(Debug, Clone)]
pub struct Item {
    pub path: String,
    pub body: Vec<u8>,
    /// A link, and what it points at. `tar` writes these; `zip` ignores
    /// the target and writes an ordinary entry.
    pub link_to: Option<String>,
    /// A hard link rather than a symlink. Only read when `link_to` is set.
    pub hard: bool,
}

impl Item {
    pub fn file(path: &str, body: &[u8]) -> Self {
        Self { path: path.into(), body: body.to_vec(), link_to: None, hard: false }
    }

    pub fn link(path: &str, target: &str) -> Self {
        Self { path: path.into(), body: Vec::new(), link_to: Some(target.into()), hard: false }
    }

    /// A hard link. `tar` writes type `1`; 7-Zip lists it as `Hard Link`
    /// and, left alone, would give the output folder a second name for
    /// bytes it does not own.
    pub fn hard_link(path: &str, target: &str) -> Self {
        Self { path: path.into(), body: Vec::new(), link_to: Some(target.into()), hard: true }
    }
}

/// Bytes that compress badly and differ from each other, so a test that
/// compares what came out with what went in is comparing something.
pub fn payload(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    (0..len)
        .map(|_| {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (state >> 33) as u8
        })
        .collect()
}

/// A ZIP holding `items`, stored rather than compressed.
///
/// Store-only keeps this to arithmetic: no compressor, and 7-Zip reads it as
/// readily as any other ZIP. The entry names are written exactly as given,
/// which is the point — a real tool would refuse to put `..\..\x` in one.
pub fn zip(items: &[Item]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut directory = Vec::new();
    for item in items {
        let name = item.path.as_bytes();
        let crc = crc32(&item.body);
        let offset = out.len() as u32;
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&20u16.to_le_bytes()); // version needed
        // Bit 11 says the name is UTF-8. Without it a reader falls back to
        // the OEM code page and an Arabic entry comes out as mojibake.
        out.extend_from_slice(&0x0800u16.to_le_bytes()); // flags
        out.extend_from_slice(&0u16.to_le_bytes()); // stored
        out.extend_from_slice(&0u16.to_le_bytes()); // time
        out.extend_from_slice(&0u16.to_le_bytes()); // date
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(item.body.len() as u32).to_le_bytes());
        out.extend_from_slice(&(item.body.len() as u32).to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // extra
        out.extend_from_slice(name);
        out.extend_from_slice(&item.body);

        directory.extend_from_slice(b"PK\x01\x02");
        directory.extend_from_slice(&20u16.to_le_bytes()); // version made by
        directory.extend_from_slice(&20u16.to_le_bytes()); // version needed
        directory.extend_from_slice(&0x0800u16.to_le_bytes()); // flags: UTF-8
        directory.extend_from_slice(&0u16.to_le_bytes()); // stored
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes());
        directory.extend_from_slice(&crc.to_le_bytes());
        directory.extend_from_slice(&(item.body.len() as u32).to_le_bytes());
        directory.extend_from_slice(&(item.body.len() as u32).to_le_bytes());
        directory.extend_from_slice(&(name.len() as u16).to_le_bytes());
        directory.extend_from_slice(&0u16.to_le_bytes()); // extra
        directory.extend_from_slice(&0u16.to_le_bytes()); // comment
        directory.extend_from_slice(&0u16.to_le_bytes()); // disk
        directory.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        directory.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        directory.extend_from_slice(&offset.to_le_bytes());
        directory.extend_from_slice(name);
    }
    let directory_at = out.len() as u32;
    let directory_len = directory.len() as u32;
    out.extend_from_slice(&directory);
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&0u16.to_le_bytes()); // this disk
    out.extend_from_slice(&0u16.to_le_bytes()); // start disk
    out.extend_from_slice(&(items.len() as u16).to_le_bytes());
    out.extend_from_slice(&(items.len() as u16).to_le_bytes());
    out.extend_from_slice(&directory_len.to_le_bytes());
    out.extend_from_slice(&directory_at.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes()); // comment
    out
}

/// A POSIX (ustar) TAR holding `items`, links included.
pub fn tar(items: &[Item]) -> Vec<u8> {
    let mut out = Vec::new();
    for item in items {
        let mut header = [0u8; 512];
        let put = |h: &mut [u8; 512], at: usize, text: &str| {
            let bytes = text.as_bytes();
            h[at..at + bytes.len()].copy_from_slice(bytes);
        };
        put(&mut header, 0, &item.path);
        put(&mut header, 100, "0000644\0"); // mode
        put(&mut header, 108, "0000000\0"); // uid
        put(&mut header, 116, "0000000\0"); // gid
        put(&mut header, 124, &format!("{:011o}\0", if item.link_to.is_some() { 0 } else { item.body.len() }));
        put(&mut header, 136, "00000000000\0"); // mtime
        header[148..156].copy_from_slice(b"        "); // checksum, blank for now
        header[156] = match (item.link_to.is_some(), item.hard) {
            (true, true) => b'1',
            (true, false) => b'2',
            _ => b'0',
        };
        if let Some(target) = &item.link_to {
            put(&mut header, 157, target);
        }
        put(&mut header, 257, "ustar\0");
        put(&mut header, 263, "00");
        let sum: u32 = header.iter().map(|b| *b as u32).sum();
        put(&mut header, 148, &format!("{sum:06o}\0 "));
        out.extend_from_slice(&header);
        if item.link_to.is_none() {
            out.extend_from_slice(&item.body);
            let padding = (512 - item.body.len() % 512) % 512;
            out.extend(std::iter::repeat_n(0u8, padding));
        }
    }
    // Two empty blocks end the archive.
    out.extend(std::iter::repeat_n(0u8, 1024));
    out
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in data {
        crc ^= *byte as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// What [`FakeEngine`] should do when asked.
#[derive(Debug, Clone)]
pub struct Script {
    /// What `inspect` returns, or the error it fails with.
    pub info: Result<ArchiveInfo, ArchiveError>,
    /// The password `extract` accepts. `None`: any, including none.
    pub password: Option<String>,
    /// Files written on success, as relative path and body.
    pub writes: Vec<(String, Vec<u8>)>,
    /// `extract` fails with this instead of writing.
    pub fail_with: Option<ArchiveError>,
    /// Steps to report before finishing, so a test can watch progress and
    /// cancel partway.
    pub steps: u32,
    /// Milliseconds each step takes.
    pub step_ms: u64,
}

impl Default for Script {
    fn default() -> Self {
        Self {
            info: Ok(ArchiveInfo::default()),
            password: None,
            writes: Vec::new(),
            fail_with: None,
            steps: 0,
            step_ms: 0,
        }
    }
}

impl Script {
    /// A plain, successful extraction of two files.
    pub fn ok() -> Self {
        Self {
            info: Ok(ArchiveInfo {
                entries: vec![
                    ArchiveEntry { path: "Release/a.txt".into(), is_dir: false, is_link: false, size: 5, encrypted: false },
                    ArchiveEntry { path: "Release/b.bin".into(), is_dir: false, is_link: false, size: 7, encrypted: false },
                ],
                ..ArchiveInfo::default()
            }),
            writes: vec![("Release/a.txt".into(), b"hello".to_vec()), ("Release/b.bin".into(), b"payload".to_vec())],
            ..Self::default()
        }
    }
}

/// An engine that answers from a [`Script`]. No process, no archive, no disk
/// beyond the files it is told to write.
pub struct FakeEngine {
    script: Mutex<Script>,
    inspects: AtomicU32,
    extracts: AtomicU32,
    /// The passwords it was handed, so a test can prove one reached it —
    /// and, more usefully, that nothing else ever kept a copy.
    seen_passwords: Mutex<Vec<String>>,
    availability: Mutex<Availability>,
}

impl Default for FakeEngine {
    fn default() -> Self {
        Self::new(Script::ok())
    }
}

impl FakeEngine {
    pub fn new(script: Script) -> Self {
        Self {
            script: Mutex::new(script),
            inspects: AtomicU32::new(0),
            extracts: AtomicU32::new(0),
            seen_passwords: Mutex::new(Vec::new()),
            availability: Mutex::new(Availability {
                path: Some(r"C:\fake\7z.exe".into()),
                version: Some("22.01".into()),
                problem: None,
            }),
        }
    }

    pub fn set_script(&self, script: Script) {
        *self.script.lock().unwrap() = script;
    }

    pub fn set_availability(&self, availability: Availability) {
        *self.availability.lock().unwrap() = availability;
    }

    pub fn inspects(&self) -> u32 {
        self.inspects.load(Ordering::Relaxed)
    }

    pub fn extracts(&self) -> u32 {
        self.extracts.load(Ordering::Relaxed)
    }

    pub fn passwords(&self) -> Vec<String> {
        self.seen_passwords.lock().unwrap().clone()
    }
}

impl ArchiveEngine for FakeEngine {
    fn id(&self) -> &'static str {
        "fake"
    }

    fn availability(&self) -> Fut<'_, Availability> {
        Box::pin(async move { Ok(self.availability.lock().unwrap().clone()) })
    }

    fn inspect<'a>(&'a self, _task: &'a ArchiveTask, password: Option<&'a str>) -> Fut<'a, ArchiveInfo> {
        Box::pin(async move {
            self.inspects.fetch_add(1, Ordering::Relaxed);
            if let Some(p) = password {
                self.seen_passwords.lock().unwrap().push(p.to_string());
            }
            self.script.lock().unwrap().info.clone()
        })
    }

    fn extract<'a>(
        &'a self,
        req: ExtractionRequest<'a>,
        on_progress: &'a (dyn Fn(ExtractionProgress) + Send + Sync),
    ) -> Fut<'a, ExtractionResult> {
        Box::pin(async move {
            self.extracts.fetch_add(1, Ordering::Relaxed);
            let script = self.script.lock().unwrap().clone();
            if let Some(p) = req.password {
                self.seen_passwords.lock().unwrap().push(p.to_string());
            }
            if let Some(want) = &script.password {
                match req.password {
                    None => return Err(ArchiveError::PasswordRequired),
                    Some(got) if got != want => return Err(ArchiveError::WrongPassword),
                    Some(_) => {}
                }
            }
            for step in 0..script.steps {
                if req.cancel.load(Ordering::Relaxed) {
                    return Err(ArchiveError::Cancelled);
                }
                on_progress(ExtractionProgress { permille: ((step + 1) * 1000 / script.steps.max(1)) as u16 });
                if script.step_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis(script.step_ms)).await;
                }
            }
            if req.cancel.load(Ordering::Relaxed) {
                return Err(ArchiveError::Cancelled);
            }
            if let Some(e) = script.fail_with {
                return Err(e);
            }
            let mut bytes = 0;
            for (relative, body) in &script.writes {
                let path = req.destination.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| ArchiveError::Engine(e.to_string()))?;
                }
                std::fs::write(&path, body).map_err(|e| ArchiveError::Engine(e.to_string()))?;
                bytes += body.len() as u64;
            }
            on_progress(ExtractionProgress { permille: 1000 });
            Ok(ExtractionResult { files: script.writes.len() as u64, bytes })
        })
    }
}

/// A folder that removes itself, so a failing test leaves nothing behind.
pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(label: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("voltget-archive-{label}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("temp dir");
        Self(path)
    }

    pub fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    /// Every file under it, as a relative path to its bytes.
    pub fn tree(&self) -> BTreeMap<String, Vec<u8>> {
        tree_of(&self.0)
    }
}

/// Every file under `root`, as a relative path to its bytes. Sorted, so a
/// test can compare the whole shape of an extraction in one assertion.
pub fn tree_of(root: &std::path::Path) -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(body) = std::fs::read(&path) {
                let relative = path.strip_prefix(root).unwrap_or(&path).to_string_lossy().replace('\\', "/");
                out.insert(relative, body);
            }
        }
    }
    out
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // A 7-Zip that has just been ended can still hold a handle for a
        // moment, and Windows will not remove a directory while it does.
        // Try again rather than leave the folder behind.
        for _ in 0..20 {
            let _ = std::fs::remove_dir_all(&self.0);
            if !self.0.exists() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }
}

/// A shareable engine, which is how the Core holds one.
pub fn shared(engine: FakeEngine) -> Arc<dyn ArchiveEngine> {
    Arc::new(engine)
}
