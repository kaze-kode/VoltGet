// SPDX-License-Identifier: AGPL-3.0-only
//! Microsoft Defender, through its own command-line scanner.
//!
//! Everything Defender-specific is in this file: where it is, whether it is
//! running, the switches, what its exit codes and output mean, and how to
//! tell that it removed a file itself.
//!
//! **Finding it.** Defender records its current platform folder in
//! `HKLM\SOFTWARE\Microsoft\Windows Defender\InstallLocation`, and moves it
//! with each platform update, so that value is read every time rather than a
//! path being remembered. The older `%ProgramFiles%\Windows Defender` copy is
//! the fallback. `PATH` is never searched, and nothing is downloaded.
//!
//! **Whether it can scan.** The `WinDefend` service must be running. When
//! another antivirus has turned Defender off, it is not, and the answer is
//! [`Fault::Unavailable`] — never a pass.
//!
//! **Running it.** `MpCmdRun.exe -Scan -ScanType 3 -File <path>
//! -DisableRemediation`, as an argument array through the confined runner
//! (no shell, a cleared environment with only `ALLUSERSPROFILE` added back,
//! which MpCmdRun needs to start, a private temp folder — where
//! MpCmdRun also writes its own log — and a job object that ends it on
//! timeout or cancel). `-DisableRemediation` means this scan only reports;
//! whatever Defender's real-time protection does to the file is Defender's
//! own decision, and is detected below. A folder is scanned recursively,
//! which is how a multi-file torrent is scanned in one run.
//!
//! **Reading it.** Exit code 0 is "no threats". Exit code 2 means *either* a
//! threat or a failure — the missing-file case exits 2 too — so the output is
//! read: a `0x8…` HRESULT is a failure, mapped to a [`Fault`]; otherwise exit
//! 2 is a threat. Only the threat's family name is kept. Any other exit is a
//! failure. Nothing unrecognised is ever read as clean.
//!
//! **Removed by Defender.** Real-time protection often quarantines a
//! detected file the moment it is written. Defender logs that in its own
//! event channel (events 1116/1117, readable without administrator rights),
//! naming the file; a file that is gone is matched against the last day of
//! those events, so the user is told Defender removed it rather than that it
//! vanished.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::{threat_name, Availability, Fault, Fut, MalwareScanner, ScanRequest, Verdict};

/// What the user knows it as.
pub const NAME: &str = "Microsoft Defender";

/// The scanner's arguments for one path. Only this array reaches the
/// process; the path is one element of it, never part of a command string.
pub fn args(path: &Path) -> Vec<OsString> {
    vec![
        "-Scan".into(),
        "-ScanType".into(),
        "3".into(),
        "-File".into(),
        path.as_os_str().to_os_string(),
        "-DisableRemediation".into(),
    ]
}

/// The first `0x8XXXXXXX` HRESULT in one line, if any.
fn hresult_in(line: &str) -> Option<u32> {
    (0..line.len().saturating_sub(9)).find_map(|i| {
        let s = line.get(i..i + 10)?;
        let hex = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))?;
        (hex.starts_with('8') && hex.chars().all(|c| c.is_ascii_hexdigit())).then(|| u32::from_str_radix(hex, 16).ok())?
    })
}

/// The failure code MpCmdRun reported, read **only from its own failure
/// lines** (`[Failed][0x…]`, `… Failed with hr = 0x…`, `… failed with 0x…`).
/// Lines that echo the scanned path — `Scanning <path> found …`, `file :
/// <path>` — are never read for one: a file (or an entry in a torrent or an
/// archive) named `setup_0x80070422.exe` must not turn a threat into a
/// failure.
fn hresult(text: &str) -> Option<u32> {
    text.lines()
        .filter(|l| {
            let t = l.trim_start();
            t.starts_with("[Failed]") || t.starts_with("CmdTool:") || t.contains("Initialize failed with")
        })
        .find_map(hresult_in)
}

/// Whether the output reports at least one threat: a `Threat :` entry, or
/// `found N threats` with N > 0 at the end of a `Scanning` line.
fn reports_threat(text: &str) -> bool {
    threat_in(text).is_some()
        || text.lines().any(|l| {
            let l = l.trim_end().trim_end_matches('.');
            l.rsplit_once(" found ")
                .and_then(|(_, tail)| tail.strip_suffix(" threats").or_else(|| tail.strip_suffix(" threat")))
                .and_then(|n| n.trim().parse::<u64>().ok())
                .is_some_and(|n| n > 0)
        })
}

fn fault_of(hr: u32) -> Fault {
    match hr {
        // ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND
        0x8007_0002 | 0x8007_0003 => Fault::Missing,
        // E_ACCESSDENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION
        0x8007_0005 | 0x8007_0020 | 0x8007_0021 => Fault::AccessDenied,
        // The service is not running, disabled, or does not exist; Defender
        // turned off by another antivirus or by policy.
        0x8001_06BA | 0x8007_0422 | 0x8007_0424 | 0x8007_0426 | 0x8007_0015 | 0x800B_0100 => Fault::Unavailable,
        // ERROR_TIMEOUT, WAIT_TIMEOUT
        0x8007_05B4 | 0x8007_0102 => Fault::Timeout,
        _ => Fault::Unknown,
    }
}

/// The threat's name from `Threat : <name>` in the detected-threats list.
fn threat_in(text: &str) -> Option<String> {
    text.lines().find_map(|l| {
        let (key, value) = l.split_once(':')?;
        (key.trim().eq_ignore_ascii_case("Threat")).then(|| threat_name(value)).flatten()
    })
}

/// What one run of the scanner said. A reported threat wins over anything
/// else in the output.
pub fn parse(exit_code: Option<i32>, output: &str) -> Verdict {
    if exit_code != Some(0) && reports_threat(output) {
        return Verdict::Threat { name: threat_in(output), removed: false };
    }
    match exit_code {
        Some(0) if hresult(output).is_none() => Verdict::Clean,
        Some(2) => match hresult(output) {
            Some(hr) => Verdict::Failed(fault_of(hr)),
            None => Verdict::Threat { name: threat_in(output), removed: false },
        },
        _ => match hresult(output) {
            Some(hr) => Verdict::Failed(fault_of(hr)),
            None => Verdict::Failed(Fault::ProcessFailed),
        },
    }
}

/// Microsoft Defender.
pub struct Defender {
    exe: Result<PathBuf, String>,
    /// The runner's private temp folder (MpCmdRun writes its log there).
    scratch: PathBuf,
}

impl Defender {
    /// Find Defender on this machine.
    pub fn discover(scratch: PathBuf) -> Self {
        Self { exe: locate(), scratch }
    }

    /// A specific `MpCmdRun.exe`, for tests.
    pub fn at(exe: PathBuf, scratch: PathBuf) -> Self {
        Self { exe: Ok(exe), scratch }
    }

    fn usable(&self) -> Result<&Path, String> {
        let exe = self.exe.as_deref().map_err(Clone::clone)?;
        if !service_running() {
            return Err("Microsoft Defender is turned off on this PC.".into());
        }
        Ok(exe)
    }
}

impl MalwareScanner for Defender {
    fn id(&self) -> &'static str {
        "defender"
    }

    fn availability(&self) -> Availability {
        // Off Windows there is no Defender to name: no scanner is shown,
        // only why (`NO_BUILT_IN`).
        let name = if cfg!(windows) { NAME.to_string() } else { String::new() };
        match self.usable() {
            Ok(_) => Availability { name, available: true, problem: None },
            Err(problem) => Availability { name, available: false, problem: Some(problem) },
        }
    }

    fn scan<'a>(&'a self, req: ScanRequest<'a>) -> Fut<'a, Verdict> {
        Box::pin(async move {
            let Ok(exe) = self.usable() else { return Verdict::Failed(Fault::Unavailable) };
            if !req.path.exists() {
                return gone(req.path).await;
            }
            let mut opts = voltget_helpers::process::RunOptions::new(self.scratch.clone(), req.timeout, req.cancel.clone());
            opts.max_stdout = 1024 * 1024;
            // The one variable MpCmdRun cannot start without in the runner's
            // cleared environment (it fails with 0x800700A1): where the
            // machine-wide data folder is. A system path, not a secret.
            let all_users = std::env::var("ALLUSERSPROFILE").unwrap_or_else(|_| r"C:\ProgramData".into());
            opts.env.push(("ALLUSERSPROFILE".into(), all_users));
            let run = voltget_helpers::process::run(exe, &args(req.path), &opts).await;
            let verdict = match run {
                Ok(out) => {
                    let text = String::from_utf8_lossy(&out.stdout);
                    parse(out.exit_code, &text)
                }
                Err(voltget_helpers::process::RunError::Cancelled) => Verdict::Cancelled,
                Err(voltget_helpers::process::RunError::TimedOut(_)) => Verdict::Failed(Fault::Timeout),
                Err(e) => {
                    tracing::warn!(error = %e, "Microsoft Defender could not be run");
                    Verdict::Failed(Fault::ProcessFailed)
                }
            };
            match verdict {
                // Detected: is the file still there, or has real-time
                // protection already taken it?
                Verdict::Threat { name, .. } => {
                    let removed = !req.path.exists();
                    let name = match name {
                        Some(n) => Some(n),
                        None => {
                            tokio::time::sleep(LOG_SETTLE).await;
                            detection(req.path).flatten()
                        }
                    };
                    Verdict::Threat { name, removed }
                }
                // It went while the scan ran: Defender, or something else?
                Verdict::Failed(Fault::Missing) => gone(req.path).await,
                other => other,
            }
        })
    }

    /// Gone, and Defender's own log names it: Defender took it.
    fn was_removed<'a>(&'a self, path: &'a Path) -> Fut<'a, bool> {
        Box::pin(async move { !path.exists() && detection(path).is_some() })
    }
}

/// A file that is not there: removed by Defender if its log says so,
/// otherwise simply missing.
async fn gone(path: &Path) -> Verdict {
    tokio::time::sleep(LOG_SETTLE).await;
    match detection(path) {
        Some(name) => Verdict::Threat { name, removed: true },
        None => Verdict::Failed(Fault::Missing),
    }
}

/// Whether one of Defender's paths names `ours`: the same file, or a file
/// inside the folder `ours` (a torrent's folder), or a file inside an
/// archive that is `ours` (`C:\a.zip->inner.exe`). Case-insensitive, either
/// slash.
pub fn names(defender_path: &str, ours: &Path) -> bool {
    let norm = |s: &str| s.replace('/', "\\").trim_end_matches('\\').to_lowercase();
    let ours = norm(&ours.to_string_lossy());
    if ours.is_empty() {
        return false;
    }
    defender_path.split(';').any(|resource| {
        // "file:_C:\…", "containerfile:_C:\…"
        let resource = resource.trim();
        let path = resource.split_once(":_").map(|(_, p)| p).unwrap_or(resource);
        let path = norm(path.split("->").next().unwrap_or(path));
        path == ours || path.starts_with(&format!("{ours}\\"))
    })
}

/// The minimal XML unescaping the event renderer uses.
fn unescape(s: &str) -> String {
    s.replace("&apos;", "'").replace("&quot;", "\"").replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

/// `<Data Name='name'>value</Data>` from one rendered event.
pub fn event_data(xml: &str, name: &str) -> Option<String> {
    let open = format!("<Data Name='{name}'>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find("</Data>")? + start;
    Some(unescape(&xml[start..end]))
}

/// A detection of `path` in Defender's log from the last day: `Some(name)`
/// (the threat's name, if it gave one), or `None`.
fn detection(path: &Path) -> Option<Option<String>> {
    for xml in recent_detections() {
        if event_data(&xml, "Path").is_some_and(|p| names(&p, path)) {
            return Some(event_data(&xml, "Threat Name").and_then(|n| threat_name(&n)));
        }
    }
    None
}

#[cfg(windows)]
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
fn locate() -> Result<PathBuf, String> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RRF_SUBKEY_WOW6464KEY};

    let key = wide(r"SOFTWARE\Microsoft\Windows Defender");
    let name = wide("InstallLocation");
    let mut buf = vec![0u16; 1024];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: the buffer and its byte length describe the same allocation.
    let rc = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            name.as_ptr(),
            RRF_RT_REG_SZ | RRF_SUBKEY_WOW6464KEY,
            std::ptr::null_mut(),
            buf.as_mut_ptr() as *mut _,
            &mut len,
        )
    };
    let mut candidates = Vec::new();
    if rc == ERROR_SUCCESS {
        let end = buf.iter().position(|u| *u == 0).unwrap_or(buf.len());
        candidates.push(PathBuf::from(String::from_utf16_lossy(&buf[..end])).join("MpCmdRun.exe"));
    }
    if let Some(pf) = std::env::var_os("ProgramFiles") {
        candidates.push(PathBuf::from(pf).join("Windows Defender").join("MpCmdRun.exe"));
    }
    candidates
        .into_iter()
        .find(|p| p.is_absolute() && std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file()))
        .ok_or_else(|| "Microsoft Defender is not installed on this PC.".into())
}

/// Off Windows there is no Defender, and no scanner built in at all: the
/// user chooses one (ClamAV is offered by
/// [`crate::custom::clamav_preset`]).
#[cfg(not(windows))]
fn locate() -> Result<PathBuf, String> {
    Err(NO_BUILT_IN.into())
}

/// What discovery says off Windows.
pub const NO_BUILT_IN: &str = "There is no built-in malware scanner on this system. Choose a scanner, such as ClamAV, in Options.";

#[cfg(windows)]
fn service_running() -> bool {
    use windows_sys::Win32::System::Services::{
        CloseServiceHandle, OpenSCManagerW, OpenServiceW, QueryServiceStatus, SC_MANAGER_CONNECT, SERVICE_QUERY_STATUS,
        SERVICE_RUNNING, SERVICE_STATUS,
    };
    let name = wide("WinDefend");
    // SAFETY: handles are checked and closed; the status is a plain struct.
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return false;
        }
        let svc = OpenServiceW(scm, name.as_ptr(), SERVICE_QUERY_STATUS);
        let mut running = false;
        if !svc.is_null() {
            let mut status: SERVICE_STATUS = std::mem::zeroed();
            running = QueryServiceStatus(svc, &mut status) != 0 && status.dwCurrentState == SERVICE_RUNNING;
            CloseServiceHandle(svc);
        }
        CloseServiceHandle(scm);
        running
    }
}

#[cfg(not(windows))]
fn service_running() -> bool {
    false
}

/// Defender's detections from the last day, newest first, as rendered XML.
/// At most 64; empty if the log cannot be read.
#[cfg(windows)]
fn recent_detections() -> Vec<String> {
    use windows_sys::Win32::System::EventLog::{
        EvtClose, EvtNext, EvtQuery, EvtQueryChannelPath, EvtQueryReverseDirection, EvtRender, EvtRenderEventXml,
    };
    let channel = wide("Microsoft-Windows-Windows Defender/Operational");
    let query = wide("*[System[(EventID=1116 or EventID=1117) and TimeCreated[timediff(@SystemTime) <= 86400000]]]");
    let mut out = Vec::new();
    // SAFETY: every handle returned is closed once; buffers and their byte
    // sizes describe the same allocations.
    unsafe {
        let results = EvtQuery(0, channel.as_ptr(), query.as_ptr(), EvtQueryChannelPath | EvtQueryReverseDirection);
        if results == 0 {
            return out;
        }
        let mut events = [0isize; 16];
        while out.len() < 64 {
            let mut returned = 0u32;
            if EvtNext(results, events.len() as u32, events.as_mut_ptr(), 1000, 0, &mut returned) == 0 || returned == 0 {
                break;
            }
            for &event in &events[..returned as usize] {
                let mut used = 0u32;
                let mut props = 0u32;
                EvtRender(0, event, EvtRenderEventXml, 0, std::ptr::null_mut(), &mut used, &mut props);
                let mut buf = vec![0u16; (used as usize).div_ceil(2) + 1];
                if EvtRender(0, event, EvtRenderEventXml, (buf.len() * 2) as u32, buf.as_mut_ptr() as *mut _, &mut used, &mut props) != 0 {
                    let end = buf.iter().position(|u| *u == 0).unwrap_or(buf.len());
                    out.push(String::from_utf16_lossy(&buf[..end]));
                }
                EvtClose(event);
            }
        }
        EvtClose(results);
    }
    out
}

#[cfg(not(windows))]
fn recent_detections() -> Vec<String> {
    Vec::new()
}

/// How long to wait before looking in Defender's log after a file went:
/// real-time protection logs its action a moment after it acts.
pub const LOG_SETTLE: Duration = Duration::from_millis(1500);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_path_is_one_argument_whatever_it_contains() {
        for p in [r"C:\Downloads\a b (1) & c's.exe", r"C:\تنزيلات\ملف.zip", r#"C:\x\" & calc.exe & ".bin"#, r"C:\x\-Scan.bin"] {
            let a = args(Path::new(p));
            assert_eq!(a.len(), 6);
            assert_eq!(a[4], OsString::from(p));
            assert_eq!(&a[..4], &["-Scan", "-ScanType", "3", "-File"].map(OsString::from));
            assert_eq!(a[5], OsString::from("-DisableRemediation"));
        }
    }

    #[test]
    fn exit_codes_and_output_are_read_together() {
        let clean = "Scan starting...\r\nScan finished.\r\nScanning C:\\x\\a.txt found no threats.\r\n";
        assert_eq!(parse(Some(0), clean), Verdict::Clean);

        let threat = "Scan starting...\r\nScan finished.\r\nScanning C:\\x\\eicar.com found 1 threats.\r\n\
            <===========================LIST OF DETECTED THREATS==========================>\r\n\
            ----------------------------- Threat information ------------------------------\r\n\
            Threat                  : Virus:DOS/EICAR_Test_File\r\n\
            Resources               : 1 total\r\n\
                file                : C:\\x\\eicar.com\r\n";
        assert_eq!(parse(Some(2), threat), Verdict::Threat { name: Some("Virus:DOS/EICAR_Test_File".into()), removed: false });

        // Exit 2 is also a failure: the HRESULT decides.
        let missing = "[Failed][0x80070002] The system cannot find the file specified.\r\nCmdTool: Failed with hr = 0x80070002. Check C:\\Users\\me\\AppData\\Local\\Temp\\MpCmdRun.log for more information\r\n";
        assert_eq!(parse(Some(2), missing), Verdict::Failed(Fault::Missing));
        assert_eq!(parse(Some(2), "[Failed][0x80070005] Access is denied."), Verdict::Failed(Fault::AccessDenied));
        assert_eq!(parse(Some(2), "CmdTool: Failed with hr = 0x800106BA."), Verdict::Failed(Fault::Unavailable));
        assert_eq!(parse(Some(2), "CmdTool: Failed with hr = 0x80508023."), Verdict::Failed(Fault::Unknown));
        // A threat with no name is still a threat.
        assert_eq!(parse(Some(2), "found 1 threats."), Verdict::Threat { name: None, removed: false });
    }

    /// Found by the security audit: the failure code was read from anywhere
    /// in the output, including the lines that echo the scanned path, so a
    /// file named after a "service not running" code turned a threat into
    /// "scanner unavailable" — which opened without asking.
    #[test]
    fn a_file_name_cannot_turn_a_threat_into_a_failure() {
        for code in ["0x80070422", "0x800106BA", "0x80070005", "0x80070002", "0x800705B4"] {
            let name = format!(r"C:\Downloads\setup_{code}.exe");
            let threat = format!(
                "Scan starting...\r\nScan finished.\r\nScanning {name} found 1 threats.\r\n\
                 ----------------------------- Threat information ------------------------------\r\n\
                 Threat                  : Trojan:Win32/Test\r\n\
                 Resources               : 1 total\r\n    file                : {name}\r\n"
            );
            assert_eq!(parse(Some(2), &threat), Verdict::Threat { name: Some("Trojan:Win32/Test".into()), removed: false }, "{code}");
            // A clean file with such a name is clean, not a failure.
            let clean = format!("Scan starting...\r\nScan finished.\r\nScanning {name} found no threats.\r\n");
            assert_eq!(parse(Some(0), &clean), Verdict::Clean, "{code}");
            // A threat line with no name still wins over a code in the path.
            let bare = format!("Scanning {name} found 2 threats.\r\n");
            assert_eq!(parse(Some(2), &bare), Verdict::Threat { name: None, removed: false }, "{code}");
        }
        // Real failures are still read from MpCmdRun's own lines.
        assert_eq!(parse(Some(2), "autoInitMpCmdRun.Initialize failed with 0x800700a1"), Verdict::Failed(Fault::Unknown));
    }

    #[test]
    fn nothing_unrecognised_is_clean() {
        assert_eq!(parse(None, ""), Verdict::Failed(Fault::ProcessFailed));
        assert_eq!(parse(Some(1), "whatever"), Verdict::Failed(Fault::ProcessFailed));
        assert_eq!(parse(Some(-1), ""), Verdict::Failed(Fault::ProcessFailed));
        assert_eq!(parse(Some(0), "CmdTool: Failed with hr = 0x80070005"), Verdict::Failed(Fault::AccessDenied));
        assert_eq!(parse(Some(3), "[Failed][0x80070002]"), Verdict::Failed(Fault::Missing));
    }

    #[test]
    fn defenders_paths_are_matched_to_ours() {
        let ours = Path::new(r"C:\Downloads\Movie Pack");
        assert!(names(r"file:_C:\Downloads\Movie Pack\bad.exe", ours));
        assert!(names(r"file:_c:\downloads\movie pack", ours));
        assert!(names(r"containerfile:_C:\Downloads\Movie Pack\a.zip; file:_C:\Downloads\Movie Pack\a.zip->x.exe", ours));
        assert!(!names(r"file:_C:\Downloads\Movie Pack 2\bad.exe", ours));
        assert!(!names(r"file:_C:\Other\bad.exe", ours));
        assert!(!names("", Path::new("")));
        let zip = Path::new(r"C:\Downloads\a.zip");
        assert!(names(r"file:_C:\Downloads\a.zip->inner.exe", zip));
        assert!(names(r"file:_C:/Downloads/a.zip", zip));
    }

    #[test]
    fn rendered_events_are_read_by_name() {
        let xml = "<Event><EventData><Data Name='Threat Name'>Virus:DOS/EICAR_Test_File</Data>\
            <Data Name='Path'>file:_C:\\Q&amp;A\\O&apos;Brien\\eicar.com</Data><Data Name='Action Name'>Quarantine</Data></EventData></Event>";
        assert_eq!(event_data(xml, "Threat Name").as_deref(), Some("Virus:DOS/EICAR_Test_File"));
        let path = event_data(xml, "Path").unwrap();
        assert!(names(&path, Path::new(r"C:\Q&A\O'Brien\eicar.com")));
        assert_eq!(event_data(xml, "Nope"), None);
    }

    /// Off Windows discovery names no scanner and says why, and every scan
    /// is "no scanner", never a pass.
    #[cfg(not(windows))]
    #[tokio::test]
    async fn off_windows_discovery_says_there_is_no_built_in_scanner() {
        let d = Defender::discover(std::env::temp_dir());
        let a = d.availability();
        assert_eq!((a.name.as_str(), a.available, a.problem.as_deref()), ("", false, Some(NO_BUILT_IN)));
        assert!(!a.problem.unwrap_or_default().contains("Defender"));
        let req = ScanRequest { path: Path::new("/tmp/x.bin"), timeout: Duration::from_secs(1), cancel: Default::default() };
        assert_eq!(d.scan(req).await, Verdict::Failed(Fault::Unavailable));
    }
}
