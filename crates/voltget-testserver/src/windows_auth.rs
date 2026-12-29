// SPDX-License-Identifier: AGPL-3.0-only
//! An origin that demands Windows integrated authentication, checked by
//! Windows itself: every token is handed to `AcceptSecurityContext`, per
//! connection, exactly as a Windows web server does. On this machine the
//! client and the server are the same Windows, so the current user's logon
//! really authenticates (Negotiate falls back to NTLM without a domain), and
//! wrong explicit credentials are really refused.
//!
//! Server-side evidence is recorded ([`WindowsAuthStats`]): who was
//! authenticated, which user name each refused attempt carried (read from
//! the NTLM AUTHENTICATE message, never a password, which NTLM never sends),
//! how many handshakes, how many requests an authenticated connection
//! carried without any header, and which mechanism Windows says each accepted
//! handshake used (`Kerberos` or `NTLM`: what `Negotiate` became).
//!
//! **Extended Protection.** Given the TLS channel's binding data
//! ([`check_bound`]), the origin hands it to `AcceptSecurityContext` with every
//! token, as IIS does with Extended Protection on: a client whose handshake
//! carries a different channel's binding is refused by Windows.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// Which scheme the origin challenges with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsScheme {
    Negotiate,
    Ntlm,
    /// Both headers, `Negotiate` first, as IIS sends them.
    Both,
}

/// What the origin demands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowsAuth {
    pub scheme: WindowsScheme,
    /// Once a connection is authenticated, later requests on it need no
    /// header (IIS's default for NTLM, "connection-based"). When false every
    /// request must authenticate again.
    pub persist: bool,
}

impl WindowsAuth {
    pub fn new(scheme: WindowsScheme) -> Self {
        Self { scheme, persist: true }
    }
}

#[derive(Debug, Default)]
pub struct WindowsAuthStats {
    /// Handshakes completed successfully.
    pub authenticated: AtomicU64,
    /// Handshakes Windows refused.
    pub refused: AtomicU64,
    /// Requests answered on an already authenticated connection without an
    /// `Authorization` header.
    pub reused: AtomicU64,
    /// Plain challenges sent (a request with no usable token).
    pub challenges: AtomicU64,
    /// Requests refused because they came over HTTP/2.
    pub over_http2: AtomicU64,
    /// Who was authenticated, as Windows names them (`MACHINE\user`).
    pub users: Mutex<Vec<String>>,
    /// The user and domain each NTLM AUTHENTICATE message carried, whether
    /// or not Windows accepted it.
    pub attempted: Mutex<Vec<String>>,
    /// The mechanism of each accepted handshake: Windows' name for it
    /// (`SECPKG_ATTR_NEGOTIATION_INFO`, else the context's package) unless
    /// Windows only says "Negotiate", which it does for a same-machine
    /// handshake; then `NTLM` if an NTLM AUTHENTICATE message came in that
    /// handshake. Where each answer came from is in `mechanism_sources`.
    pub mechanisms: Mutex<Vec<String>>,
    /// `negotiation-info`, `package-info`, `wire` or `none`, per entry of
    /// `mechanisms`.
    pub mechanism_sources: Mutex<Vec<&'static str>>,
    /// The Windows status of each refused handshake (`0x80090346` and the like).
    pub refusals: Mutex<Vec<u32>>,
}

impl WindowsAuthStats {
    pub fn authenticated(&self) -> u64 {
        self.authenticated.load(Ordering::Relaxed)
    }
}

/// One connection's handshake state.
#[derive(Default)]
pub struct ConnState {
    #[cfg(windows)]
    ctx: Option<imp::ServerContext>,
    authenticated: bool,
    /// The current handshake carried an NTLM AUTHENTICATE message.
    ntlm_authenticate: bool,
    /// An HTTP/2 connection: never authenticated, as IIS does not do
    /// Windows sign-in over HTTP/2 (it answers `HTTP_1_1_REQUIRED`).
    http2: bool,
}

impl ConnState {
    pub fn set_http2(&mut self) {
        self.http2 = true;
    }
}

/// What to answer a request.
pub enum Verdict {
    /// Serve it; with a final token for mutual authentication, if any.
    Allow(Option<String>),
    /// 401 with these `WWW-Authenticate` values.
    Challenge(Vec<String>),
}

fn plain(scheme: WindowsScheme) -> Vec<String> {
    match scheme {
        WindowsScheme::Negotiate => vec!["Negotiate".into()],
        WindowsScheme::Ntlm => vec!["NTLM".into()],
        WindowsScheme::Both => vec!["Negotiate".into(), "NTLM".into()],
    }
}

/// Decide one request on one connection.
pub fn check(cfg: &WindowsAuth, state: &Mutex<ConnState>, stats: &WindowsAuthStats, authorization: Option<&str>) -> Verdict {
    check_bound(cfg, None, state, stats, authorization)
}

/// [`check`], handing Windows `binding` (the TLS channel's
/// `tls-server-end-point` data, RFC 5929) with every token.
pub fn check_bound(
    cfg: &WindowsAuth,
    binding: Option<&[u8]>,
    state: &Mutex<ConnState>,
    stats: &WindowsAuthStats,
    authorization: Option<&str>,
) -> Verdict {
    let mut st = state.lock().unwrap();
    if st.http2 {
        stats.challenges.fetch_add(1, Ordering::Relaxed);
        stats.over_http2.fetch_add(1, Ordering::Relaxed);
        return Verdict::Challenge(plain(cfg.scheme));
    }
    let presented = authorization.and_then(|v| {
        let (scheme, token) = v.split_once(' ')?;
        let scheme = if scheme.eq_ignore_ascii_case("negotiate") {
            WindowsScheme::Negotiate
        } else if scheme.eq_ignore_ascii_case("ntlm") {
            WindowsScheme::Ntlm
        } else {
            return None;
        };
        let offered = match cfg.scheme {
            WindowsScheme::Both => true,
            s => s == scheme,
        };
        use base64::Engine as _;
        let token = base64::engine::general_purpose::STANDARD.decode(token.trim()).ok()?;
        offered.then_some((scheme, token))
    });
    let Some((scheme, token)) = presented else {
        if st.authenticated && cfg.persist {
            stats.reused.fetch_add(1, Ordering::Relaxed);
            return Verdict::Allow(None);
        }
        stats.challenges.fetch_add(1, Ordering::Relaxed);
        return Verdict::Challenge(plain(cfg.scheme));
    };
    if let Some(user) = ntlm_authenticate_user(&token) {
        stats.attempted.lock().unwrap().push(user);
        st.ntlm_authenticate = true;
    }
    imp::accept(&mut st, stats, scheme, &token, cfg.scheme, binding)
}

/// `DOMAIN\user` from an NTLM AUTHENTICATE message (type 3), found bare or
/// inside SPNEGO. `None` for any other message.
pub fn ntlm_authenticate_user(token: &[u8]) -> Option<String> {
    let at = token.windows(8).position(|w| w == b"NTLMSSP\0")?;
    let m = &token[at..];
    if m.get(8..12)? != [3, 0, 0, 0] {
        return None;
    }
    let field = |off: usize| -> Option<String> {
        let len = u16::from_le_bytes([*m.get(off)?, *m.get(off + 1)?]) as usize;
        let start = u32::from_le_bytes([*m.get(off + 4)?, *m.get(off + 5)?, *m.get(off + 6)?, *m.get(off + 7)?]) as usize;
        let raw = m.get(start..start + len)?;
        let wide: Vec<u16> = raw.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        Some(String::from_utf16_lossy(&wide))
    };
    // DomainNameFields at 28, UserNameFields at 36.
    let domain = field(28)?;
    let user = field(36)?;
    Some(if domain.is_empty() { user } else { format!("{domain}\\{user}") })
}

#[cfg(windows)]
mod imp {
    use super::*;
    use windows_sys::Win32::Foundation::{SEC_E_OK, SEC_I_CONTINUE_NEEDED};
    use windows_sys::Win32::Security::Authentication::Identity::{
        AcceptSecurityContext, AcquireCredentialsHandleW, DeleteSecurityContext, FreeContextBuffer, FreeCredentialsHandle,
        QueryContextAttributesW, SecBuffer, SecBufferDesc, SecPkgContext_NamesW, SecPkgContext_NegotiationInfoW,
        SecPkgContext_PackageInfoW, SecPkgInfoW, ASC_REQ_ALLOCATE_MEMORY, SECBUFFER_CHANNEL_BINDINGS, SECBUFFER_TOKEN,
        SECBUFFER_VERSION, SECPKG_ATTR_NAMES, SECPKG_ATTR_NEGOTIATION_INFO, SECPKG_ATTR_PACKAGE_INFO, SECPKG_CRED_INBOUND,
        SECURITY_NATIVE_DREP, SEC_CHANNEL_BINDINGS,
    };
    use windows_sys::Win32::Security::Credentials::SecHandle;

    pub struct ServerContext {
        cred: SecHandle,
        ctx: Option<SecHandle>,
    }

    // SAFETY: opaque handles, used under the connection's mutex.
    unsafe impl Send for ServerContext {}

    impl Drop for ServerContext {
        fn drop(&mut self) {
            // SAFETY: handles acquired here and not yet released.
            unsafe {
                if let Some(c) = self.ctx.take() {
                    DeleteSecurityContext(&c);
                }
                FreeCredentialsHandle(&self.cred);
            }
        }
    }

    fn server_context(scheme: WindowsScheme) -> Option<ServerContext> {
        let name: Vec<u16> = match scheme {
            WindowsScheme::Ntlm => "NTLM",
            _ => "Negotiate",
        }
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
        let mut cred = SecHandle { dwLower: 0, dwUpper: 0 };
        let mut expiry = 0i64;
        // SAFETY: a NUL-terminated package name and live out-pointers.
        let hr = unsafe {
            AcquireCredentialsHandleW(
                std::ptr::null(),
                name.as_ptr(),
                SECPKG_CRED_INBOUND,
                std::ptr::null(),
                std::ptr::null(),
                None,
                std::ptr::null(),
                &mut cred,
                &mut expiry,
            )
        };
        (hr == SEC_E_OK).then_some(ServerContext { cred, ctx: None })
    }

    /// A NUL-terminated UTF-16 string from SSPI.
    ///
    /// # Safety
    /// `p` is null or points to a NUL-terminated UTF-16 string.
    unsafe fn wide_str(p: *const u16) -> String {
        if p.is_null() {
            return String::new();
        }
        let mut len = 0;
        while *p.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
    }

    /// What a completed context used, and where that answer came from:
    /// Windows' name for it, unless that is only "Negotiate"; then what
    /// the handshake's own messages showed.
    fn mechanism(ctx: &SecHandle, ntlm_authenticate: bool) -> (String, &'static str) {
        let told = |n: &Option<String>| n.as_deref().is_some_and(|n| !n.is_empty() && !n.eq_ignore_ascii_case("negotiate"));
        let (negotiation, package) = windows_names(ctx);
        if told(&negotiation) {
            return (negotiation.unwrap_or_default(), "negotiation-info");
        }
        if told(&package) {
            return (package.unwrap_or_default(), "package-info");
        }
        if ntlm_authenticate {
            return ("NTLM".into(), "wire");
        }
        (negotiation.or(package).unwrap_or_default(), "none")
    }

    /// Windows' names for a context's package: `SECPKG_ATTR_NEGOTIATION_INFO`
    /// and `SECPKG_ATTR_PACKAGE_INFO`.
    fn windows_names(ctx: &SecHandle) -> (Option<String>, Option<String>) {
        let read = |info: *mut SecPkgInfoW| -> Option<String> {
            if info.is_null() {
                return None;
            }
            // SAFETY: a SecPkgInfoW SSPI allocated, whose Name is null or
            // NUL-terminated; freed after reading.
            let name = unsafe { wide_str((*info).Name) };
            unsafe { FreeContextBuffer(info.cast()) };
            Some(name)
        };
        let mut negotiation = SecPkgContext_NegotiationInfoW { PackageInfo: std::ptr::null_mut(), NegotiationState: 0 };
        // SAFETY: a live context and an out-structure of the attribute's type.
        let q = unsafe { QueryContextAttributesW(ctx, SECPKG_ATTR_NEGOTIATION_INFO, (&mut negotiation as *mut SecPkgContext_NegotiationInfoW).cast()) };
        let from_negotiation = if q == SEC_E_OK { read(negotiation.PackageInfo) } else { None };
        let mut package = SecPkgContext_PackageInfoW { PackageInfo: std::ptr::null_mut() };
        // SAFETY: as above.
        let q = unsafe { QueryContextAttributesW(ctx, SECPKG_ATTR_PACKAGE_INFO, (&mut package as *mut SecPkgContext_PackageInfoW).cast()) };
        let from_package = if q == SEC_E_OK { read(package.PackageInfo) } else { None };
        (from_negotiation, from_package)
    }

    pub fn accept(
        st: &mut ConnState,
        stats: &WindowsAuthStats,
        scheme: WindowsScheme,
        token: &[u8],
        offered: WindowsScheme,
        binding: Option<&[u8]>,
    ) -> Verdict {
        // A NEGOTIATE message (NTLM type 1, or a first SPNEGO token) begins
        // a new handshake on this connection.
        let first = st.ctx.as_ref().is_none_or(|c| c.ctx.is_none()) || token.windows(12).any(|w| w == b"NTLMSSP\0\x01\0\0\0");
        if first {
            st.ctx = server_context(scheme);
            st.authenticated = false;
            st.ntlm_authenticate = token.windows(12).any(|w| w.starts_with(b"NTLMSSP\0") && w[8..] == [3, 0, 0, 0]);
        }
        let Some(sc) = st.ctx.as_mut() else {
            return Verdict::Challenge(plain(offered));
        };
        let mut input_token = token.to_vec();
        // The channel's binding, laid out as SEC_CHANNEL_BINDINGS followed by
        // the application data, as the client side lays it out.
        let mut bindings = binding.map(|data| {
            let head = std::mem::size_of::<SEC_CHANNEL_BINDINGS>();
            let mut buf = vec![0u8; head + data.len()];
            let cb = SEC_CHANNEL_BINDINGS {
                dwInitiatorAddrType: 0,
                cbInitiatorLength: 0,
                dwInitiatorOffset: 0,
                dwAcceptorAddrType: 0,
                cbAcceptorLength: 0,
                dwAcceptorOffset: 0,
                cbApplicationDataLength: data.len() as u32,
                dwApplicationDataOffset: head as u32,
            };
            // SAFETY: the buffer holds at least `head` bytes; an unaligned
            // write of a plain-old-data struct.
            unsafe { std::ptr::write_unaligned(buf.as_mut_ptr().cast::<SEC_CHANNEL_BINDINGS>(), cb) };
            buf[head..].copy_from_slice(data);
            buf
        });
        let mut in_bufs = vec![SecBuffer { cbBuffer: input_token.len() as u32, BufferType: SECBUFFER_TOKEN, pvBuffer: input_token.as_mut_ptr().cast() }];
        if let Some(b) = bindings.as_mut() {
            in_bufs.push(SecBuffer { cbBuffer: b.len() as u32, BufferType: SECBUFFER_CHANNEL_BINDINGS, pvBuffer: b.as_mut_ptr().cast() });
        }
        let input = SecBufferDesc { ulVersion: SECBUFFER_VERSION, cBuffers: in_bufs.len() as u32, pBuffers: in_bufs.as_mut_ptr() };
        let mut out_buf = SecBuffer { cbBuffer: 0, BufferType: SECBUFFER_TOKEN, pvBuffer: std::ptr::null_mut() };
        let mut output = SecBufferDesc { ulVersion: SECBUFFER_VERSION, cBuffers: 1, pBuffers: &mut out_buf };
        let mut new_ctx = SecHandle { dwLower: 0, dwUpper: 0 };
        let mut attrs = 0u32;
        let mut expiry = 0i64;
        let existing = sc.ctx;
        // SAFETY: buffers live across the call; SSPI allocates the output.
        let hr = unsafe {
            AcceptSecurityContext(
                &sc.cred,
                existing.as_ref().map_or(std::ptr::null(), |c| c as *const SecHandle),
                &input,
                ASC_REQ_ALLOCATE_MEMORY,
                SECURITY_NATIVE_DREP,
                &mut new_ctx,
                &mut output,
                &mut attrs,
                &mut expiry,
            )
        };
        if existing.is_none() && hr >= 0 {
            sc.ctx = Some(new_ctx);
        }
        let reply = if out_buf.pvBuffer.is_null() || out_buf.cbBuffer == 0 {
            None
        } else {
            // SAFETY: SSPI allocated `cbBuffer` bytes; freed right after.
            let t = unsafe { std::slice::from_raw_parts(out_buf.pvBuffer.cast::<u8>(), out_buf.cbBuffer as usize).to_vec() };
            unsafe { FreeContextBuffer(out_buf.pvBuffer) };
            use base64::Engine as _;
            let name = match scheme {
                WindowsScheme::Ntlm => "NTLM",
                _ => "Negotiate",
            };
            Some(format!("{name} {}", base64::engine::general_purpose::STANDARD.encode(t)))
        };
        if hr == SEC_I_CONTINUE_NEEDED {
            return Verdict::Challenge(reply.into_iter().collect());
        }
        if hr == SEC_E_OK {
            let mut names = SecPkgContext_NamesW { sUserName: std::ptr::null_mut() };
            if let Some(ctx) = sc.ctx.as_ref() {
                // SAFETY: a completed context; the name is freed after copying.
                let q = unsafe { QueryContextAttributesW(ctx, SECPKG_ATTR_NAMES, (&mut names as *mut SecPkgContext_NamesW).cast()) };
                if q == SEC_E_OK && !names.sUserName.is_null() {
                    let mut len = 0;
                    // SAFETY: a NUL-terminated UTF-16 string from SSPI.
                    let name = unsafe {
                        while *names.sUserName.add(len) != 0 {
                            len += 1;
                        }
                        String::from_utf16_lossy(std::slice::from_raw_parts(names.sUserName, len))
                    };
                    unsafe { FreeContextBuffer(names.sUserName.cast()) };
                    stats.users.lock().unwrap().push(name);
                }
                let (name, source) = mechanism(ctx, st.ntlm_authenticate);
                stats.mechanisms.lock().unwrap().push(name);
                stats.mechanism_sources.lock().unwrap().push(source);
            }
            stats.authenticated.fetch_add(1, Ordering::Relaxed);
            st.authenticated = true;
            // A finished context is not continued: the next handshake on
            // this connection starts afresh.
            st.ctx = None;
            return Verdict::Allow(reply);
        }
        stats.refused.fetch_add(1, Ordering::Relaxed);
        stats.refusals.lock().unwrap().push(hr as u32);
        st.ctx = None;
        st.authenticated = false;
        Verdict::Challenge(plain(offered))
    }
}

#[cfg(not(windows))]
mod imp {
    use super::*;
    pub fn accept(_: &mut ConnState, _: &WindowsAuthStats, _: WindowsScheme, _: &[u8], offered: WindowsScheme, _: Option<&[u8]>) -> Verdict {
        Verdict::Challenge(plain(offered))
    }
}
