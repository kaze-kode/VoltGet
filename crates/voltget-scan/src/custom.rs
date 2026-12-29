// SPDX-License-Identifier: AGPL-3.0-only
//! A scanner the user names: another antivirus's command-line scanner
//! (ENG-077), run on each finished download as Defender is.
//!
//! **What the user sets.** The scanner's `.exe` (an absolute path to a real
//! file), its arguments with `{path}` where the file to scan goes, and which
//! exit codes mean "clean" and which mean "threat". Nothing else is assumed
//! about it: vendors' conventions differ, and some use one code for both a
//! threat and an error, so only codes the user listed have a meaning.
//!
//! **Running it.** Through the same confined runner as Defender: an argument
//! array (the path is substituted into its elements, never into a command
//! string), no shell, a cleared environment with only the system folders a
//! Windows program needs to start put back, a private temp folder, and a job
//! object that ends it and everything it started on timeout or cancel.
//! Batch files and script hosts are refused: Windows runs a `.bat` or `.cmd`
//! through `cmd.exe`, which re-reads its arguments, so a file name could
//! become a command.
//!
//! **Reading it.** An exit code in `clean_codes` is [`Verdict::Clean`]; one
//! in `threat_codes` is [`Verdict::Threat`]; anything else, a scanner that
//! cannot start, a crash, a timeout, is a failure. Nothing unrecognised is
//! ever read as clean. The scanner's output is not kept: the threat's name
//! is not known in a vendor-neutral way, so a threat is reported without one.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::{Availability, Fault, Fut, MalwareScanner, ScanRequest, Verdict};

/// Where the scanned file's path goes in the arguments.
pub const PATH_TOKEN: &str = "{path}";

const MAX_ARGS: usize = 32;
const MAX_ARG_LEN: usize = 1024;
const MAX_CODES: usize = 16;
/// The longest a user may let one scan run: as long as the built-in limit
/// allows for the largest file (`timeout_for`).
const MAX_TIMEOUT_SECS: u32 = 3 * 60 * 60;

/// The user's scanner, as set in Options and stored in the settings. Holds
/// no secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomScannerConfig {
    /// What the user calls it ("ESET Command-line Scanner").
    pub name: String,
    /// The scanner program: an absolute path to an `.exe` or `.com`.
    pub exe: String,
    /// Its arguments; at least one contains `{path}`.
    pub args: Vec<String>,
    /// Exit codes that mean no threat was found.
    pub clean_codes: Vec<i32>,
    /// Exit codes that mean a threat was found.
    pub threat_codes: Vec<i32>,
    /// The longest one scan may run, in seconds. `None`: the built-in limit,
    /// which grows with the file (two minutes plus a second per 8 MiB).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u32>,
}

impl CustomScannerConfig {
    /// Refuse a scanner that could not be run safely or whose answers could
    /// not be read. The message says what to change.
    pub fn check(&self) -> Result<(), String> {
        let name = self.name.trim();
        if name.is_empty() || name.chars().count() > 60 || name.chars().any(char::is_control) {
            return Err("the scanner's name is 1 to 60 characters".into());
        }
        let exe = Path::new(self.exe.trim());
        if !exe.is_absolute() {
            return Err("choose the scanner program by its full path".into());
        }
        let ext = exe.extension().map(|e| e.to_string_lossy().to_ascii_lowercase());
        if cfg!(windows) && !matches!(ext.as_deref(), Some("exe" | "com")) {
            // `.bat`/`.cmd` run through cmd.exe, which re-parses arguments;
            // script hosts interpret what they are given.
            return Err("the scanner must be a program (.exe), not a batch file or a script".into());
        }
        if !exe.is_file() {
            return Err("there is no program at that path".into());
        }
        // Off Windows a program is known by its permission, not its name.
        // The system starts it with the arguments as they are given: no
        // shell reads them again, whatever the file is.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if std::fs::metadata(exe).map_or(true, |m| m.permissions().mode() & 0o111 == 0) {
                return Err("that file is not a program: it has no permission to run".into());
            }
        }
        if self.args.len() > MAX_ARGS || self.args.iter().any(|a| a.len() > MAX_ARG_LEN || a.contains(['\0', '\r', '\n'])) {
            return Err("at most 32 arguments, each one line of at most 1024 characters".into());
        }
        if !self.args.iter().any(|a| a.contains(PATH_TOKEN)) {
            return Err("one of the arguments must say where the file goes: {path}".into());
        }
        if self.clean_codes.is_empty() || self.threat_codes.is_empty() {
            return Err("say which exit codes mean clean and which mean a threat".into());
        }
        if self.clean_codes.len() > MAX_CODES || self.threat_codes.len() > MAX_CODES {
            return Err("at most 16 exit codes of each kind".into());
        }
        if self.clean_codes.iter().any(|c| self.threat_codes.contains(c)) {
            return Err("an exit code cannot mean both clean and a threat".into());
        }
        if self.timeout_secs.is_some_and(|t| t == 0 || t > MAX_TIMEOUT_SECS) {
            return Err("the time limit is 1 second to 3 hours".into());
        }
        Ok(())
    }

    /// The arguments for one scan: `{path}` replaced in each element that
    /// has it. Each stays one element of the array the process gets.
    pub fn args_for(&self, path: &Path) -> Vec<OsString> {
        self.args
            .iter()
            .map(|a| match a.split_once(PATH_TOKEN) {
                None => OsString::from(a),
                Some(_) => {
                    let mut out = OsString::new();
                    let mut parts = a.split(PATH_TOKEN).peekable();
                    while let Some(part) = parts.next() {
                        out.push(part);
                        if parts.peek().is_some() {
                            out.push(path.as_os_str());
                        }
                    }
                    out
                }
            })
            .collect()
    }

    /// What one run's exit code means.
    pub fn verdict(&self, exit_code: Option<i32>) -> Verdict {
        match exit_code {
            Some(c) if self.clean_codes.contains(&c) => Verdict::Clean,
            Some(c) if self.threat_codes.contains(&c) => Verdict::Threat { name: None, removed: false },
            _ => Verdict::Failed(Fault::ProcessFailed),
        }
    }
}

/// ClamAV, ready to use as the user's scanner, when it is installed (Linux).
///
/// The daemon's client, `/usr/bin/clamdscan --fdpass --no-summary {path}`,
/// when it is there: `--fdpass` hands clamd the open file, so the daemon's
/// own account need not be able to read the user's downloads. Else the
/// stand-alone `/usr/bin/clamscan --no-summary --recursive {path}`
/// (`--recursive` so a torrent's folder is scanned whole, as clamdscan does
/// by itself). Exit 0 is clean and 1 a threat; anything else, 2 included
/// (an error, or no clamd running), is not verified.
///
/// Offered only when the program is a regular file owned by root, that
/// nobody else may change, and that may be run: a preset is a suggestion
/// VoltGet makes, so it never suggests a file a user could have put there.
/// A prefill for Options; nothing is saved until the user saves it.
pub fn clamav_preset() -> Option<CustomScannerConfig> {
    clamav_preset_with(&owner_of)
}

/// The machine's answer for `p`, not following a link.
#[cfg(unix)]
fn owner_of(p: &Path) -> Option<Owner> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(p).ok().map(|m| Owner { regular_file: m.file_type().is_file(), uid: m.uid(), mode: m.mode() })
}

/// No owners to check off Unix: ClamAV is never offered there.
#[cfg(not(unix))]
fn owner_of(_p: &Path) -> Option<Owner> {
    None
}

/// What [`clamav_preset`] needs to know about a program, not following a
/// link.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Owner {
    pub regular_file: bool,
    pub uid: u32,
    pub mode: u32,
}

/// [`clamav_preset`], with the metadata given, so the rule is tested
/// without ClamAV or root.
pub fn clamav_preset_with(meta: &dyn Fn(&Path) -> Option<Owner>) -> Option<CustomScannerConfig> {
    let usable = |exe: &str| {
        meta(Path::new(exe)).is_some_and(|m| m.regular_file && m.uid == 0 && m.mode & 0o022 == 0 && m.mode & 0o111 != 0)
    };
    let (name, exe, args): (&str, &str, &[&str]) = if usable(CLAMDSCAN) {
        ("ClamAV (clamdscan)", CLAMDSCAN, &["--fdpass", "--no-summary", PATH_TOKEN])
    } else if usable(CLAMSCAN) {
        ("ClamAV (clamscan)", CLAMSCAN, &["--no-summary", "--recursive", PATH_TOKEN])
    } else {
        return None;
    };
    Some(CustomScannerConfig {
        name: name.into(),
        exe: exe.into(),
        args: args.iter().map(|a| a.to_string()).collect(),
        clean_codes: vec![0],
        threat_codes: vec![1],
        timeout_secs: None,
    })
}

const CLAMDSCAN: &str = "/usr/bin/clamdscan";
const CLAMSCAN: &str = "/usr/bin/clamscan";

/// The system folders a Windows program needs to start, put back into the
/// runner's cleared environment. Paths, not secrets.
const SYSTEM_VARS: [&str; 7] = ["SystemRoot", "windir", "SystemDrive", "ALLUSERSPROFILE", "ProgramData", "ProgramFiles", "CommonProgramFiles"];

/// The user's scanner.
pub struct CustomScanner {
    config: CustomScannerConfig,
    scratch: PathBuf,
}

impl CustomScanner {
    /// A scanner from a configuration that passed [`CustomScannerConfig::check`].
    pub fn new(config: CustomScannerConfig, scratch: PathBuf) -> Result<Self, String> {
        config.check()?;
        Ok(Self { config, scratch })
    }

    pub fn config(&self) -> &CustomScannerConfig {
        &self.config
    }
}

impl MalwareScanner for CustomScanner {
    fn id(&self) -> &'static str {
        "custom"
    }

    fn availability(&self) -> Availability {
        let name = self.config.name.trim().to_string();
        // Checked again each time: the program may have been uninstalled.
        match self.config.check() {
            Ok(()) => Availability { name, available: true, problem: None },
            Err(problem) => Availability { name, available: false, problem: Some(problem) },
        }
    }

    fn scan<'a>(&'a self, req: ScanRequest<'a>) -> Fut<'a, Verdict> {
        Box::pin(async move {
            if self.config.check().is_err() {
                return Verdict::Failed(Fault::Unavailable);
            }
            if !req.path.exists() {
                return Verdict::Failed(Fault::Missing);
            }
            let timeout = self.config.timeout_secs.map_or(req.timeout, |s| Duration::from_secs(u64::from(s)));
            let mut opts = voltget_helpers::process::RunOptions::new(self.scratch.clone(), timeout, req.cancel.clone());
            // Only the exit code is read, but a scanner that lists every file
            // it looked at (an archive's entries) must not fail for that.
            opts.max_stdout = 4 * 1024 * 1024;
            for var in SYSTEM_VARS {
                if let Ok(v) = std::env::var(var) {
                    opts.env.push((var.into(), v));
                }
            }
            let exe = Path::new(self.config.exe.trim());
            match voltget_helpers::process::run(exe, &self.config.args_for(req.path), &opts).await {
                Ok(out) => match self.config.verdict(out.exit_code) {
                    // A scanner may delete what it detects, whatever the user
                    // asked of it.
                    Verdict::Threat { name, .. } => Verdict::Threat { name, removed: !req.path.exists() },
                    other => other,
                },
                Err(voltget_helpers::process::RunError::Cancelled) => Verdict::Cancelled,
                Err(voltget_helpers::process::RunError::TimedOut(_)) => Verdict::Failed(Fault::Timeout),
                Err(e) => {
                    tracing::warn!(error = %e, "the custom scanner could not be run");
                    Verdict::Failed(Fault::ProcessFailed)
                }
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(exe: &str) -> CustomScannerConfig {
        CustomScannerConfig {
            name: "Other AV".into(),
            exe: exe.into(),
            args: vec!["/scan".into(), "/file={path}".into(), "{path}".into()],
            clean_codes: vec![0],
            threat_codes: vec![1, 50],
            timeout_secs: None,
        }
    }

    /// An `.exe` that exists: this test's own binary.
    fn real_exe() -> String {
        std::env::current_exe().unwrap().to_string_lossy().into_owned()
    }

    #[test]
    fn only_listed_exit_codes_have_a_meaning() {
        let c = config("C:/x/av.exe");
        assert_eq!(c.verdict(Some(0)), Verdict::Clean);
        assert_eq!(c.verdict(Some(1)), Verdict::Threat { name: None, removed: false });
        assert_eq!(c.verdict(Some(50)), Verdict::Threat { name: None, removed: false });
        for other in [Some(2), Some(-1), Some(255), None] {
            assert_eq!(c.verdict(other), Verdict::Failed(Fault::ProcessFailed), "{other:?} is never clean");
        }
    }

    #[test]
    fn the_path_is_substituted_inside_one_argument_each() {
        let path = Path::new(r#"C:\Downloads\a b & c; "quoted" .exe"#);
        let args = config("C:/x/av.exe").args_for(path);
        assert_eq!(args.len(), 3, "the path never splits into more arguments");
        assert_eq!(args[0], OsString::from("/scan"));
        assert_eq!(args[1], OsString::from(format!("/file={}", path.display())));
        assert_eq!(args[2], path.as_os_str());
        let twice = CustomScannerConfig { args: vec!["{path}|{path}".into()], ..config("C:/x/av.exe") };
        assert_eq!(twice.args_for(Path::new("C:/f")), vec![OsString::from("C:/f|C:/f")]);
    }

    #[test]
    fn a_scanner_that_could_not_be_run_safely_or_read_is_refused() {
        let ok = config(&real_exe());
        assert_eq!(ok.check(), Ok(()));
        let refused = |c: CustomScannerConfig| c.check().is_err();
        assert!(refused(config("av.exe")), "relative");
        assert!(refused(config("C:/no/such/scanner.exe")), "missing");
        for script in ["C:/x/scan.bat", "C:/x/scan.cmd", "C:/x/scan.ps1", "C:/x/scan.vbs", "C:/x/scan"] {
            assert!(refused(config(script)), "{script}");
        }
        assert!(refused(CustomScannerConfig { args: vec!["/scan".into()], ..ok.clone() }), "no {{path}}");
        assert!(refused(CustomScannerConfig { threat_codes: vec![0], ..ok.clone() }), "0 both clean and threat");
        assert!(refused(CustomScannerConfig { clean_codes: vec![], ..ok.clone() }));
        assert!(refused(CustomScannerConfig { threat_codes: vec![], ..ok.clone() }));
        assert!(refused(CustomScannerConfig { args: vec!["{path}\n& del".into()], ..ok.clone() }), "a line break");
        assert!(refused(CustomScannerConfig { name: " ".into(), ..ok.clone() }));
        assert!(refused(CustomScannerConfig { timeout_secs: Some(0), ..ok.clone() }));
        assert!(refused(CustomScannerConfig { args: vec!["{path}".into(); 33], ..ok.clone() }));
        assert!(!refused(CustomScannerConfig { timeout_secs: Some(30), ..ok }));
    }

    /// Off Windows a name says nothing: the permission to run does.
    #[cfg(unix)]
    #[test]
    fn off_windows_a_program_is_known_by_its_permission_to_run() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("voltget-scan-program-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let tool = dir.join("scan-tool");
        std::fs::write(&tool, b"#!/bin/sh
exit 0
").unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(config(&tool.to_string_lossy()).check().is_err(), "a file nobody may run");
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(config(&tool.to_string_lossy()).check(), Ok(()));
        assert!(config(&dir.to_string_lossy()).check().is_err(), "a folder");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_clamav_preset_is_offered_only_for_a_program_root_alone_can_change() {
        use std::collections::HashMap;
        fn preset(files: &[(&str, Owner)]) -> Option<CustomScannerConfig> {
            let files: HashMap<PathBuf, Owner> = files.iter().map(|(p, o)| (PathBuf::from(p), *o)).collect();
            clamav_preset_with(&|p: &Path| files.get(p).copied())
        }
        let program = Owner { regular_file: true, uid: 0, mode: 0o100755 };

        // The daemon's client first.
        let both = preset(&[(CLAMDSCAN, program), (CLAMSCAN, program)]).expect("offered");
        assert_eq!(both.exe, "/usr/bin/clamdscan");
        assert_eq!(both.args, vec!["--fdpass", "--no-summary", "{path}"]);
        assert_eq!((both.clean_codes.as_slice(), both.threat_codes.as_slice()), (&[0][..], &[1][..]));
        // Exit 2 (an error, or clamd not running) and anything else: never clean.
        for other in [Some(2), Some(40), None] {
            assert_eq!(both.verdict(other), Verdict::Failed(Fault::ProcessFailed), "{other:?}");
        }
        assert_eq!(both.verdict(Some(1)), Verdict::Threat { name: None, removed: false });

        // Only the stand-alone scanner: it, recursive.
        let alone = preset(&[(CLAMSCAN, program)]).expect("offered");
        assert_eq!(alone.exe, "/usr/bin/clamscan");
        assert_eq!(alone.args, vec!["--no-summary", "--recursive", "{path}"]);
        assert!(alone.args_for(Path::new("/dl/a b.iso")).contains(&OsString::from("/dl/a b.iso")));

        // A user's file, one others may change, one nobody may run, a link
        // or a folder: never offered. A refused clamdscan falls back to a good clamscan.
        for bad in [
            Owner { uid: 1000, ..program },
            Owner { mode: 0o100775, ..program },
            Owner { mode: 0o100757, ..program },
            Owner { mode: 0o100644, ..program },
            Owner { regular_file: false, ..program },
        ] {
            assert_eq!(preset(&[(CLAMDSCAN, bad)]), None, "{bad:?}");
            assert_eq!(preset(&[(CLAMDSCAN, bad), (CLAMSCAN, program)]).map(|c| c.exe), Some(CLAMSCAN.to_string()), "{bad:?}");
        }
        assert_eq!(preset(&[]), None, "no ClamAV, no preset");
    }

    /// The real machine: whatever it has, a preset is either absent or one
    /// the scanner's own check accepts.
    #[test]
    fn the_clamav_preset_on_this_machine_passes_its_own_check() {
        if let Some(c) = clamav_preset() {
            assert_eq!(c.check(), Ok(()), "{c:?}");
        }
        if cfg!(windows) {
            assert_eq!(clamav_preset(), None);
        }
    }

    #[tokio::test]
    async fn an_unusable_scanner_never_passes_a_file() {
        let s = CustomScanner { config: config("C:/no/such/scanner.exe"), scratch: std::env::temp_dir() };
        assert!(!s.availability().available);
        let req = ScanRequest { path: Path::new("C:/x.bin"), timeout: Duration::from_secs(1), cancel: Default::default() };
        assert_eq!(s.scan(req).await, Verdict::Failed(Fault::Unavailable));
        assert!(CustomScanner::new(config("C:/no/such/scanner.exe"), std::env::temp_dir()).is_err());
    }
}
