// SPDX-License-Identifier: AGPL-3.0-only
//! What a launch's command line asks for: links and magnets go to Add
//! Download, `.torrent` files to the Torrent window (the routing of
//! `apps/desktop/src-tauri/src/launch.rs`; protocol and file registration in
//! `protocol`).

/// One thing a launch asks VoltGet to open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Intent {
    /// Add Torrent with a magnet link.
    Magnet(String),
    /// Add Download with a link.
    Link(String),
    /// The Torrent window with a `.torrent` file, if it is one.
    TorrentFile(String),
}

/// Longer than any link a browser passes on.
const MAX_LINK_LEN: usize = 8192;
/// Longer than any Windows path.
const MAX_PATH_LEN: usize = 32_767;

/// What `argv` (the executable's own path first) asks for, in order. Reads
/// nothing: whether a `.torrent` path is a file is decided by `route`.
///
/// **Windows' own launches are exact** (audit run 3, F8; the rule of
/// `apps/desktop/src-tauri/src/launch.rs` the port had dropped):
/// `VoltGet.exe --magnet <link>` and `VoltGet.exe --torrent-file <path>`,
/// one value after one flag and nothing else (`protocol`). A link that
/// carried a quote and a space split into more arguments, a flag anywhere
/// but first, or a value that is not what its flag says is refused whole:
/// none of its parts is acted on, so a page's magnet link can neither make
/// VoltGet open a UNC `.torrent` (an SMB logon) nor probe a link it chose.
/// A command line without those flags is someone's own (a shortcut, a
/// script): its links, magnets and `.torrent` paths open as before.
pub fn intents<S: AsRef<str>>(argv: &[S]) -> Vec<Intent> {
    use crate::protocol::{MAGNET_FLAG, TORRENT_FLAG};
    let args: Vec<&str> = argv.iter().map(AsRef::as_ref).collect();
    if let Some(at) = args.iter().position(|a| *a == MAGNET_FLAG || *a == TORRENT_FLAG) {
        if at != 1 || args.len() != 3 {
            return Vec::new();
        }
        let value = args[2];
        return match args[1] {
            MAGNET_FLAG => magnet(value).map(Intent::Magnet).into_iter().collect(),
            _ => torrent_arg(value).map(Intent::TorrentFile).into_iter().collect(),
        };
    }
    let mut out = Vec::new();
    for a in args.iter().skip(1) {
        let a = a.trim();
        if a.starts_with("--") {
            continue;
        }
        let lower = a.to_ascii_lowercase();
        if lower.starts_with("magnet:") {
            // a magnet link opens Add Torrent (apps/desktop/src-tauri/src/launch.rs)
            out.extend(magnet(a).map(Intent::Magnet));
        } else if lower.starts_with("http://") || lower.starts_with("https://") || lower.starts_with("ftp://") || lower.starts_with("voltget://") {
            if a.len() <= MAX_LINK_LEN && !a.contains(char::is_whitespace) {
                out.push(Intent::Link(a.to_string()));
            }
        } else if lower.ends_with(".torrent") || (FILE_URIS && lower.starts_with("file://")) {
            out.extend(torrent_arg(a).map(Intent::TorrentFile));
        }
    }
    out
}

/// Whether a `file://` URI stands for a path: on Linux, where a desktop
/// entry's `%U` hands a file manager's `.torrent` over as one. Windows
/// passes paths only.
const FILE_URIS: bool = cfg!(not(windows));

/// A `.torrent` argument: an absolute path, or (Linux) a `file://` URI of one.
fn torrent_arg(a: &str) -> Option<String> {
    if FILE_URIS && a.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("file://")) {
        return torrent_path(&file_uri_path(a)?);
    }
    torrent_path(a)
}

/// The local path a `file://` URI names: on this machine only (no host, or
/// `localhost`), percent-decoded, absolute, with no query or fragment and no
/// encoded NUL or control character (refused by [`torrent_path`] after).
fn file_uri_path(a: &str) -> Option<String> {
    if a.len() > MAX_LINK_LEN * 4 {
        return None;
    }
    let u = url::Url::parse(a).ok()?;
    if u.scheme() != "file" || u.query().is_some() || u.fragment().is_some() {
        return None;
    }
    if !matches!(u.host_str(), None | Some("") | Some("localhost")) {
        return None;
    }
    let p = u.to_file_path().ok()?;
    let s = p.to_str()?.to_string();
    p.is_absolute().then_some(s)
}

/// A magnet link as Windows hands one over: one piece of URI text (no
/// spaces, quotes, angle brackets or control characters, which no real link
/// carries unencoded) of a sane length.
fn magnet(a: &str) -> Option<String> {
    let ok = a.len() <= MAX_LINK_LEN
        && a.get(..7).is_some_and(|p| p.eq_ignore_ascii_case("magnet:"))
        && !a.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '<' | '>'));
    ok.then(|| a.to_string())
}

/// The absolute path of a `.torrent` file, as Explorer names one: a drive
/// or share path, never a device or raw namespace, never relative. Whether
/// it is a file is `route`'s to ask.
fn torrent_path(a: &str) -> Option<String> {
    if a.is_empty() || a.len() > MAX_PATH_LEN || a.chars().any(|c| c.is_control() || c == '"') {
        return None;
    }
    let raw = a.replace('/', "\\");
    if raw.starts_with(r"\\.\") || raw.starts_with(r"\\?\") || raw.starts_with(r"\??\") {
        return None;
    }
    let path = std::path::Path::new(a);
    let named = path.extension().is_some_and(|e| e.eq_ignore_ascii_case("torrent"));
    (path.is_absolute() && named).then(|| a.to_string())
}

/// The first launch's own command line, once the windows exist.
pub fn route(argv: &[String]) {
    for i in intents(argv) {
        match i {
            Intent::Magnet(m) => crate::windows::open_magnet(m),
            Intent::Link(l) => crate::windows::open_add(Some(l)),
            Intent::TorrentFile(p) => {
                // it may be on a server that is switched off
                let path = std::path::PathBuf::from(&p);
                crate::aside::run(
                    move || path.is_file(),
                    move |there| {
                        if there {
                            crate::windows::open_torrent_file(p);
                        }
                    },
                );
            }
        }
    }
}

/// A second launch handed over its command line: show the main window
/// unless it was Windows' sign-in start, then route its links.
pub fn second_launch(argv: Vec<String>) {
    if crate::autostart::second_launch_shows(&argv) {
        crate::windows::show_main();
    }
    route(&argv);
}

#[cfg(test)]
mod tests {
    use super::{intents, Intent};

    const EXE: &str = r"C:\Program Files\VoltGet\VoltGet.exe";
    const MAGNET: &str = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";
    /// An absolute `.torrent` path on this system.
    #[cfg(windows)]
    const TORRENT: &str = r"C:\dl\a.torrent";
    #[cfg(not(windows))]
    const TORRENT: &str = "/home/u/dl/a.torrent";

    /// Audit run 3, F8: Windows starts VoltGet for a magnet link as
    /// `VoltGet.exe --magnet "%1"`. A link that carried a quote and a space
    /// splits into more arguments; none of them is acted on: the whole
    /// launch is refused, so no UNC `.torrent` is touched (an SMB logon) and
    /// no page-chosen link is probed.
    #[test]
    fn a_split_magnet_launch_is_refused_whole() {
        let argv = [EXE, "--magnet", MAGNET, r"\\127.0.0.1\nosuch\a.torrent", "http://127.0.0.1:9/x.zip"];
        assert_eq!(intents(&argv), vec![], "a quote-split %1 is not three requests");
        let argv = [EXE, "--torrent-file", r"C:\dl\a.torrent", MAGNET];
        assert_eq!(intents(&argv), vec![]);
        let argv = [EXE, "https://files.example/a.zip", "--magnet", MAGNET];
        assert_eq!(intents(&argv), vec![], "the flag is never anywhere but first");
    }

    /// F8: the value behind a flag is what the flag says, or nothing.
    #[test]
    fn a_flags_value_that_is_not_what_the_flag_says_is_refused() {
        for (flag, value) in [
            ("--magnet", "http://127.0.0.1:9/x.zip"),
            ("--magnet", r"\\127.0.0.1\s\a.torrent"),
            ("--magnet", "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567\" x"),
            ("--magnet", "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567 x"),
            ("--magnet", "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567\n"),
            ("--torrent-file", "http://files.example/a.torrent"),
            ("--torrent-file", MAGNET),
            ("--torrent-file", "a.torrent"),
            ("--torrent-file", r"\\.\pipe\a.torrent"),
            ("--torrent-file", r"\\?\C:\dl\a.torrent"),
            ("--torrent-file", r"C:\dl\a.exe"),
        ] {
            assert_eq!(intents(&[EXE, flag, value]), vec![], "{flag} {value:?}");
        }
    }

    /// Windows' own launches, exactly as registered, still work.
    #[test]
    fn windows_exact_launches_are_taken() {
        assert_eq!(intents(&[EXE, "--magnet", MAGNET]), vec![Intent::Magnet(MAGNET.into())]);
        assert_eq!(intents(&[EXE, "--torrent-file", TORRENT]), vec![Intent::TorrentFile(TORRENT.into())]);
        if cfg!(windows) {
            assert_eq!(intents(&[EXE, "--torrent-file", r"\\nas\share\a.TORRENT"]), vec![Intent::TorrentFile(r"\\nas\share\a.TORRENT".into())], "opened from a share in Explorer");
        }
        assert_eq!(intents(&[EXE, "--startup"]), vec![]);
        assert_eq!(intents(&[EXE, "--from-browser"]), vec![]);
        assert_eq!(intents(&[EXE]), vec![]);
    }

    /// A command line someone typed (a shortcut, a script) opens its links.
    #[test]
    fn a_typed_command_line_still_opens_its_links() {
        assert_eq!(intents(&[EXE, "https://files.example/a.zip"]), vec![Intent::Link("https://files.example/a.zip".into())]);
        assert_eq!(intents(&[EXE, MAGNET]), vec![Intent::Magnet(MAGNET.into())]);
        assert_eq!(intents(&[EXE, TORRENT]), vec![Intent::TorrentFile(TORRENT.into())]);
        assert_eq!(intents(&[EXE, "--startup", "https://files.example/a.zip"]), vec![Intent::Link("https://files.example/a.zip".into())]);
    }

    /// Linux: a desktop's `%U` hands a file manager's `.torrent` over as a
    /// `file://` URI; it opens as the path it names, on this machine only.
    #[cfg(not(windows))]
    #[test]
    fn a_file_uri_of_a_local_torrent_is_its_path() {
        let t = |p: &str| vec![Intent::TorrentFile(p.into())];
        assert_eq!(intents(&[EXE, "file:///home/u/dl/a.torrent"]), t("/home/u/dl/a.torrent"));
        assert_eq!(intents(&[EXE, "file:///home/u/My%20Files/%D9%85.torrent"]), t("/home/u/My Files/\u{645}.torrent"), "percent-decoded");
        assert_eq!(intents(&[EXE, "file://localhost/home/u/a.TORRENT"]), t("/home/u/a.TORRENT"));
        assert_eq!(intents(&[EXE, "FILE:///home/u/a.torrent"]), t("/home/u/a.torrent"));
        assert_eq!(intents(&[EXE, "--torrent-file", "file:///home/u/a.torrent"]), t("/home/u/a.torrent"));
        assert_eq!(intents(&[EXE, "file:///home/u/a.torrent", "https://files.example/b.zip"]), vec![Intent::TorrentFile("/home/u/a.torrent".into()), Intent::Link("https://files.example/b.zip".into())]);
        for bad in [
            "file://nas.example/share/a.torrent",
            "file://192.168.1.2/a.torrent",
            "file:///home/u/a.zip",
            "file:///home/u/a.torrent?x=1",
            "file:///home/u/a.torrent#x",
            "file:///home/u/a%00.torrent",
            "file:///home/u/a%0A.torrent",
            "file:///home/u/a.torren%74%00",
            "file:a.torrent",
        ] {
            assert_eq!(intents(&[EXE, bad]), vec![], "{bad}");
            assert_eq!(intents(&[EXE, "--torrent-file", bad]), vec![], "--torrent-file {bad}");
        }
        assert_eq!(intents(&[EXE, "file:///home/u/a.torren%74"]), t("/home/u/a.torrent"), "an encoded name is read decoded");
    }
}
