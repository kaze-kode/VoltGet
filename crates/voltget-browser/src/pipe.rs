// SPDX-License-Identifier: AGPL-3.0-only
//! The per-user named pipe between the native messaging host and VoltGet.
//!
//! Chosen over a loopback TCP port because a pipe can carry an ACL. Three
//! properties matter, and each is enforced here rather than assumed:
//!
//! 1. **Only this user can open it.** The server creates every instance with a
//!    DACL that grants access to the current user's SID and nobody else, and
//!    refuses remote (SMB) clients.
//! 2. **Nobody else can pre-create it.** The name contains the user's SID, the
//!    first instance is created with `FILE_FLAG_FIRST_PIPE_INSTANCE`, and the
//!    *client* checks that the pipe it opened is owned by its own user, and
//!    was not made by a low-integrity (sandboxed) program of that user, before
//!    sending anything. A pipe squatted by another account, or by a sandboxed
//!    process before VoltGet started, fails that check, so a token is never
//!    written into it.
//! 3. **No network exposure.** There is no port to scan and nothing reachable
//!    from a web page.
//!
//! What a pipe cannot defend against is malware already running as the same
//! user: it can open the pipe exactly as the host does. That is outside what
//! any local IPC can prevent, and is why pairing tokens are also required.

use std::io;
use std::time::Duration;

#[cfg(windows)]
pub use windows_impl::*;

#[cfg(target_os = "linux")]
pub use linux_impl::*;

#[cfg(not(any(windows, target_os = "linux")))]
pub use unsupported::*;

/// How long a client keeps retrying a busy or not-yet-created pipe.
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);

/// Development only: a QA instance on scratch data (`VOLTGET_DEV_DATA`) runs
/// beside an installed VoltGet. With this set, its local API gets a pipe of
/// its own instead of failing to take the installed one's, and a client
/// started with the same value talks to it alone. The browser's pipe never
/// takes it: no development build serves or uses a browser pipe of its own
/// (ENG-081, owner decision).
pub const DEV_PIPE_SUFFIX: &str = "VOLTGET_DEV_PIPE_SUFFIX";

/// What [`DEV_PIPE_SUFFIX`] adds to a pipe name: nothing in a release build,
/// and nothing unless the value is a plain tag (ASCII letters, digits and
/// `-`, at most 32), so it can never reach outside the user's own name.
#[cfg_attr(target_os = "android", allow(dead_code))]
fn dev_suffix(debug_build: bool, value: Option<&str>) -> String {
    match value {
        Some(v) if debug_build && !v.is_empty() && v.len() <= 32 && v.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') => {
            format!("-dev-{v}")
        }
        _ => String::new(),
    }
}

/// The suffix one service's pipe takes: the local API's may take a
/// development tag; the browser's never does, in any build (ENG-081).
#[cfg_attr(target_os = "android", allow(dead_code))]
fn suffix_for(service: &str, debug_build: bool, value: Option<&str>) -> String {
    if service == "browser" {
        return String::new();
    }
    dev_suffix(debug_build, value)
}

#[cfg(not(any(windows, target_os = "linux")))]
mod unsupported {
    use super::*;

    /// A connection that is never made on this platform.
    pub type Client = tokio::io::DuplexStream;
    pub type Server = tokio::io::DuplexStream;

    fn unsupported<T>() -> io::Result<T> {
        Err(io::Error::new(io::ErrorKind::Unsupported, "VoltGet's local channel is implemented for Windows and Linux"))
    }

    pub fn pipe_name() -> io::Result<String> {
        unsupported()
    }

    pub fn pipe_name_for(_service: &str) -> io::Result<String> {
        unsupported()
    }

    pub struct PipeListener;

    impl PipeListener {
        pub fn bind(_name: &str) -> io::Result<Self> {
            unsupported()
        }
        pub async fn accept(&mut self) -> io::Result<Server> {
            unsupported()
        }
    }

    pub async fn connect(_name: &str, _timeout: Duration) -> io::Result<Client> {
        unsupported()
    }

    pub fn client_process_image(_server: &Server) -> io::Result<(u32, std::path::PathBuf)> {
        unsupported()
    }

    pub fn server_process_id(_client: &Client) -> io::Result<u32> {
        unsupported()
    }
}

/// Linux: the same channel as a Unix domain socket.
///
/// The three properties of the module's head, as Linux gives them:
///
/// 1. **Only this user can open it.** The socket lives in
///    `$XDG_RUNTIME_DIR/voltget`, a folder made with mode 0700 and checked to
///    be this user's own, in a runtime folder that is this user's own. The
///    server also reads every client's user from the kernel (`SO_PEERCRED`)
///    and drops any that is not its own.
/// 2. **Nobody else can pre-create it.** Only this user can write in that
///    folder; the *client* still checks the folder and the socket are its own
///    user's and that the process that answers is too, before it sends
///    anything. One listener at a time is kept by a lock file held for the
///    listener's life (`flock`), so a socket left by a VoltGet that died is
///    replaced and a live one is never taken over.
/// 3. **No network exposure.** A path, not a port.
///
/// Without `XDG_RUNTIME_DIR` there is no per-user place for it and nothing
/// is served or connected to: never `/tmp`.
///
/// What Linux has no counterpart for is the low-integrity check: a sandboxed
/// program of the same user (a Flatpak or Snap) cannot reach the runtime
/// folder unless its sandbox was given it.
#[cfg(target_os = "linux")]
mod linux_impl {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::os::unix::io::AsRawFd;
    use std::path::{Path, PathBuf};
    use tokio::net::{UnixListener, UnixStream};

    /// The client's and the server's end of a connection.
    pub type Client = UnixStream;
    pub type Server = UnixStream;

    fn my_uid() -> u32 {
        // SAFETY: no arguments, cannot fail.
        unsafe { libc::geteuid() }
    }

    fn denied(why: &str) -> io::Error {
        io::Error::new(io::ErrorKind::PermissionDenied, why.to_string())
    }

    /// `$XDG_RUNTIME_DIR/voltget`. A runtime folder that is not absolute is
    /// not one (the XDG base directory specification).
    fn runtime_dir() -> io::Result<PathBuf> {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "XDG_RUNTIME_DIR is not set: there is no per-user place for VoltGet's socket"))?;
        Ok(base.join("voltget"))
    }

    /// The socket path for the current user.
    pub fn pipe_name() -> io::Result<String> {
        pipe_name_for("browser")
    }

    /// The socket path of one of VoltGet's services (`browser`, `api`) for
    /// the current user: it lies in the user's own runtime folder, so another
    /// account's can never share it.
    pub fn pipe_name_for(service: &str) -> io::Result<String> {
        let dev = suffix_for(service, cfg!(debug_assertions), std::env::var(DEV_PIPE_SUFFIX).ok().as_deref());
        runtime_dir()?
            .join(format!("{service}-v1{dev}.sock"))
            .into_os_string()
            .into_string()
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "the runtime folder's name is not text"))
    }

    /// `dir` is a real folder (not a link) of this user that nobody else can
    /// enter, inside a folder of this user that nobody else can write in.
    fn check_owner_only(dir: &Path) -> io::Result<()> {
        let me = my_uid();
        let meta = std::fs::symlink_metadata(dir)?;
        if !meta.file_type().is_dir() || meta.uid() != me || meta.mode() & 0o077 != 0 {
            return Err(denied("the socket's folder is not this user's own private folder"));
        }
        let parent = dir.parent().ok_or_else(|| denied("the socket's folder has no parent"))?;
        let up = std::fs::metadata(parent)?;
        if up.uid() != me || up.mode() & 0o022 != 0 {
            return Err(denied("the runtime folder is not this user's own"));
        }
        Ok(())
    }

    fn folder_of(path: &Path) -> io::Result<&Path> {
        path.parent().filter(|d| !d.as_os_str().is_empty()).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "a socket path names its folder"))
    }

    /// Accepts host connections on the per-user socket.
    pub struct PipeListener {
        listener: UnixListener,
        path: PathBuf,
        /// Held (`flock`) for the listener's life: one listener per name.
        _lock: std::fs::File,
    }

    impl PipeListener {
        /// Become the one listener on `name`. Fails if another VoltGet is
        /// listening there, or the folder is not this user's own.
        pub fn bind(name: &str) -> io::Result<Self> {
            let path = PathBuf::from(name);
            let dir = folder_of(&path)?;
            match std::fs::DirBuilder::new().mode(0o700).create(dir) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
            check_owner_only(dir)?;
            // The whole name plus ".lock": two names never share a lock.
            let mut lock_path = path.clone().into_os_string();
            lock_path.push(".lock");
            let lock = std::fs::OpenOptions::new().write(true).create(true).truncate(false).mode(0o600).open(&lock_path)?;
            // SAFETY: a valid descriptor; the result is checked.
            if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
                return Err(io::Error::new(io::ErrorKind::AddrInUse, "another VoltGet is listening on this socket"));
            }
            // The lock is ours, so whatever socket is there was left behind.
            match std::fs::symlink_metadata(&path) {
                Ok(m) if m.file_type().is_socket() && m.uid() == my_uid() => std::fs::remove_file(&path)?,
                Ok(_) => return Err(io::Error::new(io::ErrorKind::AlreadyExists, "something that is not VoltGet's socket has its name")),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            let listener = UnixListener::bind(&path)?;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
            Ok(Self { listener, path, _lock: lock })
        }

        /// Wait for the next client of this user and hand back its
        /// connection. Any other user's is dropped unanswered.
        pub async fn accept(&mut self) -> io::Result<Server> {
            loop {
                let (conn, _) = self.listener.accept().await?;
                if conn.peer_cred().is_ok_and(|c| c.uid() == my_uid()) {
                    return Ok(conn);
                }
            }
        }
    }

    impl Drop for PipeListener {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    /// Connect to VoltGet's socket, retrying while it is not yet there, and
    /// verify it is this user's before returning it. A socket nobody listens
    /// on is reported as not found, as a missing one is.
    pub async fn connect(name: &str, timeout: Duration) -> io::Result<Client> {
        let path = PathBuf::from(name);
        let dir = folder_of(&path)?.to_path_buf();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            match open_checked(&dir, &path).await {
                Ok(client) => return Ok(client),
                Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(io::Error::new(io::ErrorKind::NotFound, e));
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    async fn open_checked(dir: &Path, path: &Path) -> io::Result<Client> {
        check_owner_only(dir)?;
        let meta = std::fs::symlink_metadata(path)?;
        if !meta.file_type().is_socket() || meta.uid() != my_uid() {
            return Err(denied("the socket is not this user's own"));
        }
        let client = UnixStream::connect(path).await?;
        if !client.peer_cred().is_ok_and(|c| c.uid() == my_uid()) {
            return Err(denied("the socket is answered by another user"));
        }
        Ok(client)
    }

    fn peer_pid(conn: &UnixStream) -> io::Result<u32> {
        conn.peer_cred()?.pid().and_then(|p| u32::try_from(p).ok()).ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the peer has no process id"))
    }

    /// Process id and image path of the host at the other end of a server
    /// connection. The path is read from `/proc` after the connection was
    /// made: a check of what is talking, not a boundary (as on Windows).
    pub fn client_process_image(server: &Server) -> io::Result<(u32, PathBuf)> {
        let pid = peer_pid(server)?;
        Ok((pid, std::fs::read_link(format!("/proc/{pid}/exe"))?))
    }

    /// Process id of the server at the other end of a client connection.
    pub fn server_process_id(client: &Client) -> io::Result<u32> {
        peer_pid(client)
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A private folder for one test's socket, in the test's temp folder.
    fn scratch(tag: &str) -> std::path::PathBuf {
        let base = std::env::temp_dir().join(format!("vg-sock-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::DirBuilder::new().mode(0o700).create(&base).unwrap();
        base.join("voltget")
    }

    fn name(dir: &std::path::Path) -> String {
        dir.join("browser-v1.sock").to_string_lossy().into_owned()
    }

    #[tokio::test]
    async fn host_and_app_exchange_frames_over_the_user_socket() {
        let dir = scratch("frames");
        let name = name(&dir);
        let mut listener = PipeListener::bind(&name).unwrap();
        // while it listens (its socket goes with it): the folder and the socket are the user's alone
        assert_eq!(std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(std::fs::metadata(&name).unwrap().permissions().mode() & 0o777, 0o600);
        let server = tokio::spawn(async move {
            let mut conn = listener.accept().await.unwrap();
            let (pid, image) = client_process_image(&conn).unwrap();
            assert_eq!(pid, std::process::id());
            assert_eq!(image, std::env::current_exe().unwrap().canonicalize().unwrap());
            let mut buf = [0u8; 5];
            conn.read_exact(&mut buf).await.unwrap();
            conn.write_all(b"world").await.unwrap();
            buf
        });
        let mut client = connect(&name, Duration::from_secs(3)).await.unwrap();
        assert_eq!(server_process_id(&client).unwrap(), std::process::id());
        client.write_all(b"hello").await.unwrap();
        let mut answer = [0u8; 5];
        client.read_exact(&mut answer).await.unwrap();
        assert_eq!(&server.await.unwrap(), b"hello");
        assert_eq!(&answer, b"world");
    }

    #[tokio::test]
    async fn a_second_listener_cannot_take_over_a_live_one() {
        let dir = scratch("second");
        let name = name(&dir);
        let _first = PipeListener::bind(&name).unwrap();
        let second = PipeListener::bind(&name).err().expect("the name is taken");
        assert_eq!(second.kind(), io::ErrorKind::AddrInUse);
        // The live socket is still there and still answers.
        connect(&name, Duration::from_secs(1)).await.unwrap();
    }

    #[tokio::test]
    async fn a_socket_left_by_a_listener_that_died_is_replaced() {
        let dir = scratch("stale");
        let name = name(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        // As a crash leaves it: the socket file with nobody listening.
        drop(std::os::unix::net::UnixListener::bind(&name).unwrap());
        assert!(std::path::Path::new(&name).exists());
        let refused = connect(&name, Duration::from_millis(200)).await.unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::NotFound, "nobody listening reads as not running");
        let _listener = PipeListener::bind(&name).unwrap();
        connect(&name, Duration::from_secs(1)).await.unwrap();
    }

    #[tokio::test]
    async fn the_socket_file_goes_with_its_listener() {
        let dir = scratch("gone");
        let name = name(&dir);
        drop(PipeListener::bind(&name).unwrap());
        assert!(!std::path::Path::new(&name).exists());
        // And the name is free for the next one.
        PipeListener::bind(&name).unwrap();
    }

    #[tokio::test]
    async fn connecting_to_a_missing_socket_times_out_cleanly() {
        let dir = scratch("missing");
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let started = std::time::Instant::now();
        let e = connect(&name(&dir), Duration::from_millis(300)).await.unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        assert!(started.elapsed() >= Duration::from_millis(300) && started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn a_folder_others_can_enter_is_refused_by_server_and_client() {
        let dir = scratch("open");
        let name = name(&dir);
        std::fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(PipeListener::bind(&name).err().unwrap().kind(), io::ErrorKind::PermissionDenied);
        // A socket somebody put there is never written to.
        let _squatter = std::os::unix::net::UnixListener::bind(&name).unwrap();
        assert_eq!(connect(&name, Duration::from_millis(200)).await.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }

    #[tokio::test]
    async fn a_folder_that_is_a_link_is_refused() {
        let dir = scratch("link");
        let real = dir.with_file_name("elsewhere");
        std::fs::DirBuilder::new().mode(0o700).create(&real).unwrap();
        std::os::unix::fs::symlink(&real, &dir).unwrap();
        assert_eq!(PipeListener::bind(&name(&dir)).err().unwrap().kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn the_browser_socket_never_takes_a_development_suffix() {
        assert_eq!(suffix_for("browser", true, Some("qa")), "");
        assert_eq!(suffix_for("api", true, Some("qa")), "-dev-qa");
        assert_eq!(suffix_for("api", false, Some("qa")), "");
    }
}

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use std::ffi::c_void;
    use std::os::windows::io::AsRawHandle;
    use std::ptr;

    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions};
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, ERROR_PIPE_BUSY, HANDLE};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo,
        SDDL_REVISION_1, SE_KERNEL_OBJECT,
    };
    use windows_sys::Win32::Security::{
        EqualSid, GetTokenInformation, TokenUser, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
        SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::System::Pipes::{GetNamedPipeClientProcessId, GetNamedPipeServerProcessId};
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };

    /// A process token user SID, owned.
    struct UserSid {
        buf: Vec<u8>,
    }

    impl UserSid {
        fn psid(&self) -> PSID {
            // SAFETY: buf holds a TOKEN_USER written by GetTokenInformation.
            unsafe { (*(self.buf.as_ptr() as *const TOKEN_USER)).User.Sid }
        }

        fn of_process(process: HANDLE) -> io::Result<Self> {
            let mut token: HANDLE = ptr::null_mut();
            // SAFETY: plain Win32 calls with checked results; token is closed below.
            unsafe {
                if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
                    return Err(io::Error::last_os_error());
                }
                let mut len = 0u32;
                GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut len);
                if len == 0 {
                    let e = io::Error::last_os_error();
                    CloseHandle(token);
                    return Err(e);
                }
                let mut buf = vec![0u8; len as usize];
                let ok = GetTokenInformation(token, TokenUser, buf.as_mut_ptr() as *mut c_void, len, &mut len);
                let e = io::Error::last_os_error();
                CloseHandle(token);
                if ok == 0 {
                    return Err(e);
                }
                Ok(Self { buf })
            }
        }

        fn current() -> io::Result<Self> {
            // SAFETY: GetCurrentProcess returns a pseudo-handle that needs no closing.
            Self::of_process(unsafe { GetCurrentProcess() })
        }

        fn to_string_sid(&self) -> io::Result<String> {
            let mut out: *mut u16 = ptr::null_mut();
            // SAFETY: out is freed with LocalFree after copying.
            unsafe {
                if ConvertSidToStringSidW(self.psid(), &mut out) == 0 {
                    return Err(io::Error::last_os_error());
                }
                let s = wide_to_string(out);
                LocalFree(out as *mut c_void);
                Ok(s)
            }
        }
    }

    unsafe fn wide_to_string(p: *const u16) -> String {
        let mut len = 0;
        while *p.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
    }

    /// The client's and the server's end of a connection.
    pub type Client = NamedPipeClient;
    pub type Server = NamedPipeServer;

    /// The pipe name for the current user.
    pub fn pipe_name() -> io::Result<String> {
        pipe_name_for("browser")
    }

    /// The pipe name of one of VoltGet's services (`browser`, `api`) for
    /// the current user: the user's SID is in it, so another account's pipe
    /// can never share it.
    pub fn pipe_name_for(service: &str) -> io::Result<String> {
        let sid = UserSid::current()?.to_string_sid()?;
        let dev = suffix_for(service, cfg!(debug_assertions), std::env::var(DEV_PIPE_SUFFIX).ok().as_deref());
        Ok(format!(r"\\.\pipe\voltget-{service}-v1-{sid}{dev}"))
    }

    /// A security descriptor granting full access to one SID only.
    struct OwnerOnlyDescriptor {
        sd: PSECURITY_DESCRIPTOR,
    }

    // SAFETY: the descriptor is immutable after creation and only read by the OS.
    unsafe impl Send for OwnerOnlyDescriptor {}
    unsafe impl Sync for OwnerOnlyDescriptor {}

    impl OwnerOnlyDescriptor {
        fn for_current_user() -> io::Result<Self> {
            let sid = UserSid::current()?.to_string_sid()?;
            // Protected DACL (no inheritance), one ACE: generic-all for this SID.
            // Owner set explicitly so clients can verify it.
            let sddl: Vec<u16> = format!("O:{sid}D:P(A;;GA;;;{sid})")
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
            // SAFETY: sd is freed in Drop with LocalFree.
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self { sd })
        }

        fn attributes(&self) -> SECURITY_ATTRIBUTES {
            SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.sd,
                bInheritHandle: 0,
            }
        }
    }

    impl Drop for OwnerOnlyDescriptor {
        fn drop(&mut self) {
            // SAFETY: allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
            unsafe { LocalFree(self.sd) };
        }
    }

    /// Accepts host connections on the per-user pipe.
    pub struct PipeListener {
        name: String,
        descriptor: OwnerOnlyDescriptor,
        next: NamedPipeServer,
    }

    impl PipeListener {
        /// Create the first instance. Fails if the name already exists — which
        /// means another VoltGet is running, or someone squatted the name.
        pub fn bind(name: &str) -> io::Result<Self> {
            let descriptor = OwnerOnlyDescriptor::for_current_user()?;
            let next = Self::create(name, &descriptor, true)?;
            Ok(Self {
                name: name.to_string(),
                descriptor,
                next,
            })
        }

        fn create(name: &str, d: &OwnerOnlyDescriptor, first: bool) -> io::Result<NamedPipeServer> {
            let mut attrs = d.attributes();
            let mut opts = ServerOptions::new();
            opts.first_pipe_instance(first).reject_remote_clients(true).max_instances(64);
            // SAFETY: attrs points at a valid SECURITY_ATTRIBUTES whose
            // descriptor outlives this call; the OS copies it into the pipe.
            unsafe { opts.create_with_security_attributes_raw(name, &mut attrs as *mut _ as *mut c_void) }
        }

        /// Wait for the next client and hand back its connection.
        pub async fn accept(&mut self) -> io::Result<NamedPipeServer> {
            self.next.connect().await?;
            let fresh = Self::create(&self.name, &self.descriptor, false)?;
            Ok(std::mem::replace(&mut self.next, fresh))
        }
    }

    /// Connect to VoltGet's pipe, retrying while it is busy or not yet created,
    /// and verify it is owned by this user before returning it.
    pub async fn connect(name: &str, timeout: Duration) -> io::Result<NamedPipeClient> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            match ClientOptions::new().open(name) {
                Ok(client) => {
                    verify_server_owner(&client)?;
                    verify_server_integrity(&client)?;
                    return Ok(client);
                }
                Err(e)
                    if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32)
                        || e.kind() == io::ErrorKind::NotFound =>
                {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(e);
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Refuse a pipe whose owner is not the current user.
    fn verify_server_owner(client: &NamedPipeClient) -> io::Result<()> {
        let me = UserSid::current()?;
        let mut owner: PSID = ptr::null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: owner points into sd, which is freed after the comparison.
        unsafe {
            let rc = GetSecurityInfo(
                client.as_raw_handle() as HANDLE,
                SE_KERNEL_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut sd,
            );
            if rc != 0 {
                return Err(io::Error::from_raw_os_error(rc as i32));
            }
            let same = EqualSid(owner, me.psid()) != 0;
            LocalFree(sd);
            if !same {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "the VoltGet pipe is owned by another account; refusing to use it",
                ));
            }
        }
        Ok(())
    }

    /// Refuse a pipe labelled below Medium integrity: one a sandboxed
    /// (low-integrity) program of this same user made to squat the name
    /// before VoltGet created it. Everything such a program creates carries
    /// its label; VoltGet's own pipe carries none, which is Medium (O-API-D3).
    fn verify_server_integrity(client: &NamedPipeClient) -> io::Result<()> {
        use windows_sys::Win32::Security::{
            GetAce, GetSidSubAuthority, GetSidSubAuthorityCount, ACE_HEADER, ACL, LABEL_SECURITY_INFORMATION,
            SYSTEM_MANDATORY_LABEL_ACE,
        };
        const MANDATORY_LABEL_ACE_TYPE: u8 = 0x11;
        const MEDIUM_RID: u32 = 0x2000;
        let mut sacl: *mut ACL = ptr::null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = ptr::null_mut();
        let mut lowest: Option<u32> = None;
        // SAFETY: sacl points into sd, which is freed after the walk; each ACE
        // is read within the ACL GetAce hands back.
        unsafe {
            let rc = GetSecurityInfo(
                client.as_raw_handle() as HANDLE,
                SE_KERNEL_OBJECT,
                LABEL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                ptr::null_mut(),
                &mut sacl,
                &mut sd,
            );
            if rc != 0 {
                return Err(io::Error::from_raw_os_error(rc as i32));
            }
            if !sacl.is_null() {
                for i in 0..u32::from((*sacl).AceCount) {
                    let mut ace: *mut c_void = ptr::null_mut();
                    if GetAce(sacl, i, &mut ace) == 0 || ace.is_null() {
                        continue;
                    }
                    if (*(ace as *const ACE_HEADER)).AceType != MANDATORY_LABEL_ACE_TYPE {
                        continue;
                    }
                    let sid = ptr::addr_of!((*(ace as *const SYSTEM_MANDATORY_LABEL_ACE)).SidStart) as PSID;
                    let count = *GetSidSubAuthorityCount(sid);
                    if count == 0 {
                        continue;
                    }
                    let rid = *GetSidSubAuthority(sid, u32::from(count) - 1);
                    lowest = Some(lowest.map_or(rid, |l: u32| l.min(rid)));
                }
            }
            LocalFree(sd);
        }
        if lowest.is_some_and(|rid| rid < MEDIUM_RID) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the VoltGet pipe was made by a low-integrity program; refusing to use it",
            ));
        }
        Ok(())
    }

    /// Process id and image path of the host at the other end of a server pipe.
    pub fn client_process_image(server: &NamedPipeServer) -> io::Result<(u32, std::path::PathBuf)> {
        let mut pid = 0u32;
        // SAFETY: valid pipe handle; checked result.
        if unsafe { GetNamedPipeClientProcessId(server.as_raw_handle() as HANDLE, &mut pid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((pid, process_image(pid)?))
    }

    /// Process id of the server at the other end of a client pipe.
    pub fn server_process_id(client: &NamedPipeClient) -> io::Result<u32> {
        let mut pid = 0u32;
        // SAFETY: valid pipe handle; checked result.
        if unsafe { GetNamedPipeServerProcessId(client.as_raw_handle() as HANDLE, &mut pid) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(pid)
    }

    fn process_image(pid: u32) -> io::Result<std::path::PathBuf> {
        // SAFETY: handle closed on every path; buffer sized and length checked.
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return Err(io::Error::last_os_error());
            }
            let mut buf = vec![0u16; 32768];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len);
            let e = io::Error::last_os_error();
            CloseHandle(h);
            if ok == 0 {
                return Err(e);
            }
            Ok(std::path::PathBuf::from(String::from_utf16_lossy(&buf[..len as usize])))
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::frame::{read_frame, write_frame};

    fn unique_name() -> String {
        // Tests share the user's namespace. Process id and a counter keep
        // parallel tests apart; the clock alone has only 100 ns resolution.
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        format!("{}-test-{}-{seq}-{n:x}", pipe_name().unwrap(), std::process::id())
    }

    #[tokio::test]
    async fn host_and_app_exchange_frames_over_the_user_pipe() {
        let name = unique_name();
        let mut listener = PipeListener::bind(&name).unwrap();
        let server = tokio::spawn(async move {
            let mut conn = listener.accept().await.unwrap();
            let (pid, image) = client_process_image(&conn).unwrap();
            assert_eq!(pid, std::process::id());
            assert!(image.exists());
            let got = read_frame(&mut conn).await.unwrap().unwrap();
            write_frame(&mut conn, &got).await.unwrap();
        });
        let mut client = connect(&name, DEFAULT_CONNECT_TIMEOUT).await.unwrap();
        assert_eq!(server_process_id(&client).unwrap(), std::process::id());
        write_frame(&mut client, b"{\"ping\":1}").await.unwrap();
        assert_eq!(read_frame(&mut client).await.unwrap().unwrap(), b"{\"ping\":1}");
        server.await.unwrap();
    }

    #[tokio::test]
    async fn a_second_listener_cannot_take_over_an_existing_name() {
        let name = unique_name();
        let _first = PipeListener::bind(&name).unwrap();
        assert!(PipeListener::bind(&name).is_err(), "FIRST_PIPE_INSTANCE must refuse a squatter");
    }

    /// A pipe a low-integrity (sandboxed) program of this same user made to
    /// squat the name carries a Low label, as everything such a program
    /// creates does; its owner is this user. It is refused before a byte is
    /// written to it (O-API-D3). Made here with that label.
    #[tokio::test]
    async fn a_pipe_made_by_a_low_integrity_program_is_refused() {
        use windows_sys::Win32::Foundation::LocalFree;
        use windows_sys::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
        use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
        let name = unique_name();
        let sid = name.split("-v1-").nth(1).and_then(|r| r.split("-test-").next()).unwrap().to_string();
        assert!(sid.starts_with("S-1-"), "{sid}");
        let sddl: Vec<u16> = format!("O:{sid}D:P(A;;GA;;;{sid})S:(ML;;NW;;;LW)").encode_utf16().chain(std::iter::once(0)).collect();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: sd is freed below, after the pipe is made.
        assert_ne!(unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut()) }, 0);
        let mut attrs = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd, bInheritHandle: 0 };
        let mut opts = tokio::net::windows::named_pipe::ServerOptions::new();
        opts.first_pipe_instance(true).reject_remote_clients(true);
        // SAFETY: attrs is valid for the call; the OS copies the descriptor.
        let squatter = unsafe { opts.create_with_security_attributes_raw(&name, &mut attrs as *mut _ as *mut std::ffi::c_void) }.unwrap();
        unsafe { LocalFree(sd) };
        let e = connect(&name, Duration::from_millis(500)).await.expect_err("a pipe made at low integrity was used");
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied, "{e}");
        drop(squatter);
    }

    #[tokio::test]
    async fn connecting_to_a_missing_pipe_times_out_cleanly() {
        let name = unique_name();
        let started = std::time::Instant::now();
        assert!(connect(&name, Duration::from_millis(200)).await.is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn the_pipe_name_is_bound_to_the_user_sid() {
        let n = pipe_name().unwrap();
        assert!(n.starts_with(r"\\.\pipe\voltget-browser-v1-S-1-"), "{n}");
    }

    #[test]
    fn a_development_pipe_suffix_is_a_plain_tag_and_never_in_a_release_build() {
        assert_eq!(dev_suffix(true, Some("qa-1")), "-dev-qa-1");
        // A release build always uses the user's one name.
        assert_eq!(dev_suffix(false, Some("qa-1")), "");
        assert_eq!(dev_suffix(true, None), "");
        // Nothing that could leave the name or reach another pipe.
        for v in ["", r"..\x", "a/b", "a b", "x\0", "ü", &"a".repeat(33)] {
            assert_eq!(dev_suffix(true, Some(v)), "", "{v:?}");
        }
    }

    /// ENG-081: no development tag reaches the browser's pipe, so no
    /// development build has a browser pipe of its own to serve or use.
    #[test]
    fn the_browser_pipe_never_takes_a_development_suffix() {
        assert_eq!(suffix_for("browser", true, Some("qa-1")), "");
        assert_eq!(suffix_for("browser", false, Some("qa-1")), "");
        // The local API's pipe keeps the tag (debug builds only).
        assert_eq!(suffix_for("api", true, Some("qa-1")), "-dev-qa-1");
        assert_eq!(suffix_for("api", false, Some("qa-1")), "");
    }
}
