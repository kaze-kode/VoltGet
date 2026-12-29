// SPDX-License-Identifier: AGPL-3.0-only
//! Windows integrated authentication: `Negotiate` (Kerberos where the
//! network has it, otherwise NTLM inside SPNEGO) and `NTLM`, answered through
//! Windows' own Security Support Provider Interface.
//!
//! **No authentication cryptography is implemented here.** Windows builds
//! every token and checks every answer; this module only carries tokens
//! between SSPI and HTTP headers. The credentials are either the Windows
//! logon of the user running VoltGet (nothing is stored: SSPI uses the logon
//! session) or an explicit user name, domain and password the user gave for
//! the site, handed to SSPI for the length of one call and wiped.
//!
//! Integrated authentication is connection-bound: every leg of a handshake
//! must travel on the same connection, and the connection is what is then
//! authenticated. The client runs it (`InterfaceClient`), on HTTP/1.1 only
//! (Windows does not do it over HTTP/2), and pools an authenticated
//! connection under the identity it was authenticated as.
//!
//! **Extended Protection.** On HTTPS the TLS channel is bound into the
//! handshake (`tls-server-end-point`, RFC 5929): a server that requires
//! channel binding accepts it, and a token relayed to another TLS channel is
//! refused there.
//!
//! **Which mechanism answered.** `Negotiate` is a wrapper: Windows puts a
//! Kerberos ticket in it when a domain can issue one for `HTTP/host`, and NTLM
//! otherwise, and the two look the same from the header. A handshake reports
//! the mechanism it actually used ([`Handshake::mechanism`]): what Windows
//! says it negotiated, else what the tokens on the wire carried
//! ([`token_mechanism`]). The client logs it with every accepted sign-in, so
//! "Kerberos, not NTLM inside SPNEGO" can be read off a real domain's log.

use crate::net::auth::Login;
use crate::{Error, Result};

/// Which SSPI package answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Package {
    /// SPNEGO: Kerberos when a domain can issue a ticket for the server,
    /// NTLM otherwise.
    Negotiate,
    Ntlm,
}

impl Package {
    /// The HTTP authentication scheme, as in `WWW-Authenticate`.
    pub fn scheme(self) -> &'static str {
        match self {
            Package::Negotiate => "Negotiate",
            Package::Ntlm => "NTLM",
        }
    }
}

/// Whose credentials answer.
#[derive(Clone, PartialEq, Eq)]
pub enum Identity {
    /// The Windows logon of the user running VoltGet. Nothing is stored.
    CurrentUser,
    /// A user name (`DOMAIN\user`, `user@domain` or `user`) and password the
    /// user gave for the site.
    Explicit(Login),
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Identity::CurrentUser => f.write_str("CurrentUser"),
            Identity::Explicit(l) => f.debug_tuple("Explicit").field(&l.username).finish(),
        }
    }
}

impl Identity {
    /// What a connection authenticated as this identity is pooled under. It
    /// names the user, never the password.
    pub fn pool_key(&self) -> String {
        match self {
            Identity::CurrentUser => "windows:current-user".into(),
            Identity::Explicit(l) => format!("windows:{}", l.username.to_lowercase()),
        }
    }
}

/// What a server's `WWW-Authenticate` headers offer that SSPI can answer:
/// `Negotiate` before `NTLM`, and the token that came with it, if any.
pub fn offered<'a>(values: impl Iterator<Item = &'a str>) -> Option<(Package, Option<Vec<u8>>)> {
    let mut best: Option<(Package, Option<Vec<u8>>)> = None;
    for value in values {
        // A header may carry several challenges separated by commas; the
        // integrated ones take no parameters, only an optional token.
        for part in value.split(',') {
            let part = part.trim();
            let (scheme, rest) = part.split_once(' ').map_or((part, ""), |(s, r)| (s, r.trim()));
            let package = if scheme.eq_ignore_ascii_case("negotiate") {
                Package::Negotiate
            } else if scheme.eq_ignore_ascii_case("ntlm") {
                Package::Ntlm
            } else {
                continue;
            };
            let token = if rest.is_empty() || rest.contains('=') && !rest.ends_with('=') {
                None
            } else {
                use base64::Engine as _;
                base64::engine::general_purpose::STANDARD.decode(rest).ok()
            };
            let better = match &best {
                None => true,
                Some((p, _)) => *p == Package::Ntlm && package == Package::Negotiate,
            };
            if better {
                best = Some((package, token));
            }
        }
    }
    best
}

/// The `Authorization` value for a token.
pub fn authorization(package: Package, token: &[u8]) -> String {
    use base64::Engine as _;
    format!("{} {}", package.scheme(), base64::engine::general_purpose::STANDARD.encode(token))
}

/// The mechanism under a handshake: what `Negotiate` became.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mechanism {
    Kerberos,
    Ntlm,
    /// Not (yet) told: no token read, or one this module does not recognise.
    Unknown,
}

impl Mechanism {
    pub fn name(self) -> &'static str {
        match self {
            Mechanism::Kerberos => "Kerberos",
            Mechanism::Ntlm => "NTLM",
            Mechanism::Unknown => "unknown",
        }
    }

    /// A package name as Windows reports it.
    #[cfg_attr(target_os = "android", allow(dead_code))]
    fn from_package(name: &str) -> Self {
        if name.eq_ignore_ascii_case("kerberos") {
            Mechanism::Kerberos
        } else if name.eq_ignore_ascii_case("ntlm") {
            Mechanism::Ntlm
        } else {
            Mechanism::Unknown
        }
    }
}

// DER object identifiers (contents only).
/// SPNEGO, 1.3.6.1.5.5.2 (RFC 4178).
const OID_SPNEGO: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x02];
/// Kerberos 5, 1.2.840.113554.1.2.2 (RFC 4121).
const OID_KRB5: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x12, 0x01, 0x02, 0x02];
/// Microsoft's Kerberos 5 OID, 1.2.840.48018.1.2.2, which Windows lists first.
const OID_MS_KRB5: &[u8] = &[0x2a, 0x86, 0x48, 0x82, 0xf7, 0x12, 0x01, 0x02, 0x02];
/// NTLMSSP, 1.3.6.1.4.1.311.2.2.10.
const OID_NTLM: &[u8] = &[0x2b, 0x06, 0x01, 0x04, 0x01, 0x82, 0x37, 0x02, 0x02, 0x0a];

fn oid_mechanism(oid: &[u8]) -> Mechanism {
    if oid == OID_KRB5 || oid == OID_MS_KRB5 {
        Mechanism::Kerberos
    } else if oid == OID_NTLM {
        Mechanism::Ntlm
    } else {
        Mechanism::Unknown
    }
}

/// One DER element: its tag, its contents and what follows it.
fn der(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let tag = *b.first()?;
    let first = *b.get(1)? as usize;
    let (head, len) = if first < 0x80 {
        (2, first)
    } else {
        let n = first & 0x7f;
        if n == 0 || n > 4 {
            return None;
        }
        let mut len = 0usize;
        for i in 0..n {
            len = (len << 8) | *b.get(2 + i)? as usize;
        }
        (2 + n, len)
    };
    let end = head.checked_add(len)?;
    Some((tag, b.get(head..end)?, b.get(end..)?))
}

/// The mechanism a token carries, read from the token itself: a bare NTLM
/// message, a Kerberos GSS-API token or a bare `AP-REQ`/`AP-REP`, or SPNEGO
/// around either — `NegTokenInit` by its optimistic token (else the mechanism
/// it lists first), `NegTokenResp` by its response token (else the mechanism
/// the server chose). `Unknown` for anything else; never panics.
pub fn token_mechanism(token: &[u8]) -> Mechanism {
    token_mechanism_at(token, 0)
}

fn token_mechanism_at(token: &[u8], depth: u8) -> Mechanism {
    if depth > 4 {
        return Mechanism::Unknown;
    }
    if token.starts_with(b"NTLMSSP\0") {
        return Mechanism::Ntlm;
    }
    let Some((tag, body, _)) = der(token) else { return Mechanism::Unknown };
    match tag {
        // [APPLICATION 14] AP-REQ, [APPLICATION 15] AP-REP.
        0x6e | 0x6f => Mechanism::Kerberos,
        // GSS-API InitialContextToken: [APPLICATION 0] { thisMech OID, inner }.
        0x60 => {
            let Some((0x06, oid, inner)) = der(body) else { return Mechanism::Unknown };
            if oid == OID_SPNEGO {
                // NegotiationToken: [0] NegTokenInit.
                match der(inner) {
                    Some((0xa0, init, _)) => neg_token_init(init, depth),
                    Some((0xa1, resp, _)) => neg_token_resp(resp, depth),
                    _ => Mechanism::Unknown,
                }
            } else {
                oid_mechanism(oid)
            }
        }
        // A bare NegTokenInit or NegTokenResp (later legs of SPNEGO).
        0xa0 => neg_token_init(body, depth),
        0xa1 => neg_token_resp(body, depth),
        _ => Mechanism::Unknown,
    }
}

/// `NegTokenInit ::= SEQUENCE { [0] mechTypes, [1] reqFlags, [2] mechToken, ... }`.
fn neg_token_init(init: &[u8], depth: u8) -> Mechanism {
    let Some((0x30, mut fields, _)) = der(init) else { return Mechanism::Unknown };
    let mut listed_first = Mechanism::Unknown;
    while let Some((tag, value, rest)) = der(fields) {
        match tag {
            0xa0 => {
                if let Some((0x30, list, _)) = der(value) {
                    if let Some((0x06, oid, _)) = der(list) {
                        listed_first = oid_mechanism(oid);
                    }
                }
            }
            0xa2 => {
                if let Some((0x04, inner, _)) = der(value) {
                    let m = token_mechanism_at(inner, depth + 1);
                    if m != Mechanism::Unknown {
                        return m;
                    }
                }
            }
            _ => {}
        }
        fields = rest;
    }
    listed_first
}

/// `NegTokenResp ::= SEQUENCE { [0] negState, [1] supportedMech, [2] responseToken, [3] mechListMIC }`.
fn neg_token_resp(resp: &[u8], depth: u8) -> Mechanism {
    let Some((0x30, mut fields, _)) = der(resp) else { return Mechanism::Unknown };
    let mut chosen = Mechanism::Unknown;
    while let Some((tag, value, rest)) = der(fields) {
        match tag {
            0xa1 => {
                if let Some((0x06, oid, _)) = der(value) {
                    chosen = oid_mechanism(oid);
                }
            }
            0xa2 => {
                if let Some((0x04, inner, _)) = der(value) {
                    let m = token_mechanism_at(inner, depth + 1);
                    if m != Mechanism::Unknown {
                        return m;
                    }
                }
            }
            _ => {}
        }
        fields = rest;
    }
    chosen
}

/// The next move in a handshake.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    /// Send this token and wait for the server's answer.
    Send(Vec<u8>),
    /// Windows has finished its side. Anything more comes from the server.
    Done,
}

/// `tls-server-end-point` channel binding data (RFC 5929 section 4.1) for a
/// server certificate: the certificate's hash with the hash function of its
/// own signature, SHA-256 when that is MD5 or SHA-1 or cannot be told.
pub fn tls_server_end_point(cert_der: &[u8]) -> Vec<u8> {
    use sha2::Digest as _;
    let hash = match signature_hash(cert_der) {
        Some(SigHash::Sha384) => sha2::Sha384::digest(cert_der).to_vec(),
        Some(SigHash::Sha512) => sha2::Sha512::digest(cert_der).to_vec(),
        _ => sha2::Sha256::digest(cert_der).to_vec(),
    };
    let mut out = b"tls-server-end-point:".to_vec();
    out.extend_from_slice(&hash);
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SigHash {
    Sha256,
    Sha384,
    Sha512,
}

/// The hash of a certificate's `signatureAlgorithm`: the second element of
/// the outer `Certificate` SEQUENCE. A minimal DER walk; anything it does
/// not recognise answers `None` (SHA-256 then applies).
fn signature_hash(der: &[u8]) -> Option<SigHash> {
    fn header(b: &[u8]) -> Option<(u8, usize, usize)> {
        let tag = *b.first()?;
        let first = *b.get(1)? as usize;
        if first < 0x80 {
            return Some((tag, 2, first));
        }
        let n = first & 0x7f;
        if n == 0 || n > 4 {
            return None;
        }
        let mut len = 0usize;
        for i in 0..n {
            len = (len << 8) | *b.get(2 + i)? as usize;
        }
        Some((tag, 2 + n, len))
    }
    let (tag, hl, _) = header(der)?;
    if tag != 0x30 {
        return None;
    }
    let body = der.get(hl..)?;
    let (_, tbs_hl, tbs_len) = header(body)?;
    let alg = body.get(tbs_hl + tbs_len..)?;
    let (tag, ahl, _) = header(alg)?;
    if tag != 0x30 {
        return None;
    }
    let oid = alg.get(ahl..)?;
    let (tag, ohl, olen) = header(oid)?;
    if tag != 0x06 {
        return None;
    }
    let oid = oid.get(ohl..ohl + olen)?;
    const RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01];
    const ECDSA: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03];
    match oid {
        [p @ .., 11] if p == RSA => Some(SigHash::Sha256),
        [p @ .., 12] if p == RSA => Some(SigHash::Sha384),
        [p @ .., 13] if p == RSA => Some(SigHash::Sha512),
        [p @ .., 2] if p == ECDSA => Some(SigHash::Sha256),
        [p @ .., 3] if p == ECDSA => Some(SigHash::Sha384),
        [p @ .., 4] if p == ECDSA => Some(SigHash::Sha512),
        _ => None,
    }
}

#[cfg(windows)]
pub use windows_impl::Handshake;

#[cfg(windows)]
mod windows_impl {
    use super::*;
    use windows_sys::Win32::Foundation::{SEC_E_OK, SEC_I_COMPLETE_AND_CONTINUE, SEC_I_COMPLETE_NEEDED, SEC_I_CONTINUE_NEEDED};
    use windows_sys::Win32::Security::Authentication::Identity::{
        AcquireCredentialsHandleW, CompleteAuthToken, DeleteSecurityContext, FreeContextBuffer, FreeCredentialsHandle,
        InitializeSecurityContextW, QueryContextAttributesW, SecBuffer, SecBufferDesc, SecPkgContext_NegotiationInfoW,
        ISC_REQ_ALLOCATE_MEMORY, SECBUFFER_CHANNEL_BINDINGS, SECBUFFER_TOKEN, SECBUFFER_VERSION, SECPKG_ATTR_NEGOTIATION_INFO,
        SECPKG_CRED_OUTBOUND, SECURITY_NATIVE_DREP, SEC_CHANNEL_BINDINGS,
    };
    use windows_sys::Win32::Security::Credentials::SecHandle;
    use windows_sys::Win32::System::Rpc::{SEC_WINNT_AUTH_IDENTITY_UNICODE, SEC_WINNT_AUTH_IDENTITY_W};

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn failed(what: &str, hr: i32) -> Error {
        // The code only: SSPI's messages can name the user.
        Error::Http(format!("Windows sign-in {what} failed (0x{:08x})", hr as u32))
    }

    /// One handshake with one server, on one connection. Dropped, it
    /// releases its SSPI handles.
    pub struct Handshake {
        package: Package,
        cred: SecHandle,
        ctx: Option<SecHandle>,
        target: Vec<u16>,
        binding: Option<Vec<u8>>,
        /// The mechanism the tokens so far carried, ours or the server's.
        seen: Mechanism,
    }

    // SAFETY: SSPI handles are opaque values, usable from any thread as long
    // as calls on one context are not concurrent; `&mut self` ensures that.
    unsafe impl Send for Handshake {}

    impl std::fmt::Debug for Handshake {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("Handshake").field("package", &self.package).finish_non_exhaustive()
        }
    }

    impl Handshake {
        /// Credentials for `identity`, a handshake with `host` (its service
        /// name `HTTP/host`, for Kerberos), bound to the TLS channel when
        /// `binding` is the channel's `tls-server-end-point` data.
        pub fn new(package: Package, host: &str, identity: &Identity, binding: Option<Vec<u8>>) -> Result<Self> {
            let pkg = wide(match package {
                Package::Negotiate => "Negotiate",
                Package::Ntlm => "NTLM",
            });
            let mut cred = SecHandle { dwLower: 0, dwUpper: 0 };
            let mut expiry = 0i64;
            let hr = match identity {
                // SAFETY: a NUL-terminated package name; no auth data means
                // the caller's logon session; the out-pointers are live.
                Identity::CurrentUser => unsafe {
                    AcquireCredentialsHandleW(
                        std::ptr::null(),
                        pkg.as_ptr(),
                        SECPKG_CRED_OUTBOUND,
                        std::ptr::null(),
                        std::ptr::null(),
                        None,
                        std::ptr::null(),
                        &mut cred,
                        &mut expiry,
                    )
                },
                Identity::Explicit(login) => {
                    let (domain, user) = split_user(&login.username);
                    let mut user: Vec<u16> = user.encode_utf16().collect();
                    let mut domain: Vec<u16> = domain.encode_utf16().collect();
                    let mut password: Vec<u16> = login.password.encode_utf16().collect();
                    let auth = SEC_WINNT_AUTH_IDENTITY_W {
                        User: user.as_mut_ptr(),
                        UserLength: user.len() as u32,
                        Domain: if domain.is_empty() { std::ptr::null_mut() } else { domain.as_mut_ptr() },
                        DomainLength: domain.len() as u32,
                        Password: password.as_mut_ptr(),
                        PasswordLength: password.len() as u32,
                        Flags: SEC_WINNT_AUTH_IDENTITY_UNICODE,
                    };
                    // SAFETY: the identity's buffers outlive the call, which
                    // copies what it needs; the out-pointers are live.
                    let hr = unsafe {
                        AcquireCredentialsHandleW(
                            std::ptr::null(),
                            pkg.as_ptr(),
                            SECPKG_CRED_OUTBOUND,
                            std::ptr::null(),
                            (&auth as *const SEC_WINNT_AUTH_IDENTITY_W).cast(),
                            None,
                            std::ptr::null(),
                            &mut cred,
                            &mut expiry,
                        )
                    };
                    // Wiped whatever happened; volatile so it is not elided.
                    for c in password.iter_mut() {
                        // SAFETY: a valid, aligned element of a live buffer.
                        unsafe { std::ptr::write_volatile(c, 0) };
                    }
                    hr
                }
            };
            if hr != SEC_E_OK {
                return Err(failed("credentials", hr));
            }
            let seen = match package {
                Package::Ntlm => Mechanism::Ntlm,
                Package::Negotiate => Mechanism::Unknown,
            };
            Ok(Self { package, cred, ctx: None, target: wide(&format!("HTTP/{host}")), binding, seen })
        }

        pub fn package(&self) -> Package {
            self.package
        }

        /// The mechanism this handshake used: `NTLM` for the NTLM package;
        /// for `Negotiate`, what Windows says it negotiated, else what the
        /// last recognised token carried.
        pub fn mechanism(&self) -> Mechanism {
            if self.package == Package::Ntlm {
                return Mechanism::Ntlm;
            }
            self.negotiated().filter(|m| *m != Mechanism::Unknown).unwrap_or(self.seen)
        }

        /// Windows' own answer (`SECPKG_ATTR_NEGOTIATION_INFO`), once there
        /// is a context to ask.
        fn negotiated(&self) -> Option<Mechanism> {
            let ctx = self.ctx.as_ref()?;
            let mut info = SecPkgContext_NegotiationInfoW { PackageInfo: std::ptr::null_mut(), NegotiationState: 0 };
            // SAFETY: a live context and an out-structure of the attribute's
            // type; the package information SSPI allocates is freed below.
            let hr = unsafe { QueryContextAttributesW(ctx, SECPKG_ATTR_NEGOTIATION_INFO, (&mut info as *mut SecPkgContext_NegotiationInfoW).cast()) };
            if hr != SEC_E_OK || info.PackageInfo.is_null() {
                return None;
            }
            // SAFETY: SSPI returned a valid SecPkgInfoW whose Name, when set,
            // is a NUL-terminated UTF-16 string; both are read before the free.
            let name = unsafe {
                let p = (*info.PackageInfo).Name;
                let name = if p.is_null() {
                    String::new()
                } else {
                    let mut len = 0;
                    while *p.add(len) != 0 {
                        len += 1;
                    }
                    String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
                };
                FreeContextBuffer(info.PackageInfo.cast());
                name
            };
            Some(Mechanism::from_package(&name))
        }

        fn note(&mut self, token: &[u8]) {
            let m = token_mechanism(token);
            if m != Mechanism::Unknown {
                self.seen = m;
            }
        }

        /// The next token, given the server's last one (`None` to begin).
        pub fn step(&mut self, server: Option<&[u8]>) -> Result<Step> {
            if let Some(t) = server {
                self.note(t);
            }
            let mut input_token = server.map(<[u8]>::to_vec);
            let mut bindings = self.binding.as_ref().map(|data| {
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
                // SAFETY: the buffer is at least `head` bytes; an unaligned
                // write of a plain-old-data struct.
                unsafe { std::ptr::write_unaligned(buf.as_mut_ptr().cast::<SEC_CHANNEL_BINDINGS>(), cb) };
                buf[head..].copy_from_slice(data);
                buf
            });
            let mut in_buffers: Vec<SecBuffer> = Vec::new();
            if let Some(t) = input_token.as_mut() {
                in_buffers.push(SecBuffer { cbBuffer: t.len() as u32, BufferType: SECBUFFER_TOKEN, pvBuffer: t.as_mut_ptr().cast() });
            }
            if let Some(b) = bindings.as_mut() {
                in_buffers.push(SecBuffer { cbBuffer: b.len() as u32, BufferType: SECBUFFER_CHANNEL_BINDINGS, pvBuffer: b.as_mut_ptr().cast() });
            }
            let input = SecBufferDesc { ulVersion: SECBUFFER_VERSION, cBuffers: in_buffers.len() as u32, pBuffers: in_buffers.as_mut_ptr() };
            let mut out_buffer = SecBuffer { cbBuffer: 0, BufferType: SECBUFFER_TOKEN, pvBuffer: std::ptr::null_mut() };
            let mut output = SecBufferDesc { ulVersion: SECBUFFER_VERSION, cBuffers: 1, pBuffers: &mut out_buffer };
            let mut new_ctx = SecHandle { dwLower: 0, dwUpper: 0 };
            let mut attrs = 0u32;
            let mut expiry = 0i64;
            let existing = self.ctx;
            // SAFETY: every buffer described in `input` lives until the call
            // returns; the output token is allocated by SSPI and freed below.
            let hr = unsafe {
                InitializeSecurityContextW(
                    &self.cred,
                    existing.as_ref().map_or(std::ptr::null(), |c| c as *const SecHandle),
                    self.target.as_ptr(),
                    ISC_REQ_ALLOCATE_MEMORY,
                    0,
                    SECURITY_NATIVE_DREP,
                    if in_buffers.is_empty() { std::ptr::null() } else { &input },
                    0,
                    &mut new_ctx,
                    &mut output,
                    &mut attrs,
                    &mut expiry,
                )
            };
            if existing.is_none() && (hr == SEC_E_OK || hr >= 0) {
                self.ctx = Some(new_ctx);
            }
            let token = if out_buffer.pvBuffer.is_null() || out_buffer.cbBuffer == 0 {
                Vec::new()
            } else {
                // SAFETY: SSPI allocated `cbBuffer` bytes at `pvBuffer`.
                let t = unsafe { std::slice::from_raw_parts(out_buffer.pvBuffer.cast::<u8>(), out_buffer.cbBuffer as usize).to_vec() };
                // SAFETY: allocated by SSPI because of ISC_REQ_ALLOCATE_MEMORY.
                unsafe { FreeContextBuffer(out_buffer.pvBuffer) };
                t
            };
            if !token.is_empty() {
                self.note(&token);
            }
            if hr == SEC_I_COMPLETE_NEEDED || hr == SEC_I_COMPLETE_AND_CONTINUE {
                let mut done_buffer = SecBuffer { cbBuffer: token.len() as u32, BufferType: SECBUFFER_TOKEN, pvBuffer: token.as_ptr() as *mut _ };
                let done = SecBufferDesc { ulVersion: SECBUFFER_VERSION, cBuffers: 1, pBuffers: &mut done_buffer };
                if let Some(ctx) = self.ctx.as_ref() {
                    // SAFETY: a live context and a buffer that outlives the call.
                    let c = unsafe { CompleteAuthToken(ctx, &done) };
                    if c != SEC_E_OK {
                        return Err(failed("completion", c));
                    }
                }
            }
            match hr {
                h if h == SEC_I_CONTINUE_NEEDED || h == SEC_I_COMPLETE_AND_CONTINUE => Ok(Step::Send(token)),
                h if h == SEC_E_OK || h == SEC_I_COMPLETE_NEEDED => Ok(if token.is_empty() { Step::Done } else { Step::Send(token) }),
                h => Err(failed("handshake", h)),
            }
        }
    }

    impl Drop for Handshake {
        fn drop(&mut self) {
            // SAFETY: handles this value acquired and has not released.
            unsafe {
                if let Some(ctx) = self.ctx.take() {
                    DeleteSecurityContext(&ctx);
                }
                FreeCredentialsHandle(&self.cred);
            }
        }
    }

    /// `DOMAIN\user` into its parts; `user@domain` and `user` stay whole
    /// (SSPI takes a user principal name in the user field).
    fn split_user(name: &str) -> (&str, &str) {
        match name.split_once('\\') {
            Some((d, u)) => (d, u),
            None => ("", name),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_domain_is_split_off_only_from_the_backslash_form() {
            assert_eq!(split_user(r"CORP\alice"), ("CORP", "alice"));
            assert_eq!(split_user("alice@corp.example"), ("", "alice@corp.example"));
            assert_eq!(split_user("alice"), ("", "alice"));
        }

        #[test]
        fn the_current_user_can_begin_an_ntlm_handshake() {
            let mut h = Handshake::new(Package::Ntlm, "intranet.example", &Identity::CurrentUser, None).unwrap();
            match h.step(None).unwrap() {
                Step::Send(t) => assert!(t.starts_with(b"NTLMSSP\0\x01\0\0\0"), "an NTLM NEGOTIATE message"),
                Step::Done => panic!("NTLM always sends a first message"),
            }
            assert_eq!(h.mechanism(), Mechanism::Ntlm);
        }

        #[test]
        fn negotiate_without_a_ticket_for_the_server_says_ntlm_in_its_first_token() {
            // No domain can issue a ticket for HTTP/intranet.example (this
            // machine has no domain at all; a domain machine has no such
            // service): Windows' SPNEGO carries NTLM, and says so on the wire.
            let mut h = Handshake::new(Package::Negotiate, "intranet.example", &Identity::CurrentUser, None).unwrap();
            let Step::Send(first) = h.step(None).unwrap() else { panic!("Negotiate always sends a first token") };
            assert_eq!(token_mechanism(&first), Mechanism::Ntlm, "{first:02x?}");
            assert_eq!(h.mechanism(), Mechanism::Ntlm);
        }
    }
}

#[cfg(not(windows))]
pub use other_impl::Handshake;

#[cfg(not(windows))]
mod other_impl {
    use super::*;

    /// Integrated authentication needs Windows.
    #[derive(Debug)]
    pub struct Handshake;

    impl Handshake {
        pub fn new(_: Package, _: &str, _: &Identity, _: Option<Vec<u8>>) -> Result<Self> {
            Err(Error::Http("Windows sign-in is available only on Windows".into()))
        }
        pub fn package(&self) -> Package {
            Package::Negotiate
        }
        pub fn mechanism(&self) -> Mechanism {
            Mechanism::Unknown
        }
        pub fn step(&mut self, _: Option<&[u8]>) -> Result<Step> {
            Err(Error::Http("Windows sign-in is available only on Windows".into()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiate_is_preferred_and_its_token_read() {
        let (p, t) = offered([r#"Basic realm="x""#, "NTLM", "Negotiate"].into_iter()).unwrap();
        assert_eq!((p, t), (Package::Negotiate, None));
        let (p, t) = offered(["NTLM TlRMTVNTUAACAAAA"].into_iter()).unwrap();
        assert_eq!(p, Package::Ntlm);
        assert!(t.unwrap().starts_with(b"NTLMSSP\0\x02"));
        assert!(offered([r#"Digest realm="x", nonce="n""#].into_iter()).is_none());
        assert_eq!(authorization(Package::Ntlm, b"abc"), "NTLM YWJj");
    }

    #[test]
    fn the_pool_key_names_the_user_never_the_password() {
        let id = Identity::Explicit(Login { username: r"CORP\Alice".into(), password: "hunter2".into() });
        assert_eq!(id.pool_key(), r"windows:corp\alice");
        assert!(!format!("{id:?}").contains("hunter2"));
        assert_ne!(id.pool_key(), Identity::CurrentUser.pool_key());
    }

    /// A DER element (lengths up to 64 KiB).
    fn tlv(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        match content.len() {
            n if n < 0x80 => out.push(n as u8),
            n if n < 0x100 => out.extend_from_slice(&[0x81, n as u8]),
            n => out.extend_from_slice(&[0x82, (n >> 8) as u8, n as u8]),
        }
        out.extend_from_slice(content);
        out
    }

    fn oid(o: &[u8]) -> Vec<u8> {
        tlv(0x06, o)
    }

    /// A Kerberos GSS-API token: krb5 OID, TOK_ID, then an AP-REQ (or AP-REP).
    fn krb5_token(tok_id: [u8; 2], app: u8) -> Vec<u8> {
        tlv(0x60, &[oid(OID_KRB5), tok_id.to_vec(), tlv(app, &tlv(0x30, &[0xa0, 0x03, 0x02, 0x01, 0x05]))].concat())
    }

    fn ntlm_message(kind: u8) -> Vec<u8> {
        [&b"NTLMSSP\0"[..], &[kind, 0, 0, 0], &[0u8; 24]].concat()
    }

    /// SPNEGO NegTokenInit, as the first token of `Negotiate`.
    fn neg_token_init(mechs: &[&[u8]], token: Option<&[u8]>) -> Vec<u8> {
        let list: Vec<u8> = mechs.iter().flat_map(|m| oid(m)).collect();
        let mut fields = tlv(0xa0, &tlv(0x30, &list));
        if let Some(t) = token {
            fields.extend(tlv(0xa2, &tlv(0x04, t)));
        }
        tlv(0x60, &[oid(OID_SPNEGO), tlv(0xa0, &tlv(0x30, &fields))].concat())
    }

    /// SPNEGO NegTokenResp, as later legs carry it.
    fn neg_token_resp(mech: Option<&[u8]>, token: Option<&[u8]>) -> Vec<u8> {
        let mut fields = tlv(0xa0, &tlv(0x0a, &[1]));
        if let Some(m) = mech {
            fields.extend(tlv(0xa1, &oid(m)));
        }
        if let Some(t) = token {
            fields.extend(tlv(0xa2, &tlv(0x04, t)));
        }
        tlv(0xa1, &tlv(0x30, &fields))
    }

    #[test]
    fn the_mechanism_is_read_from_kerberos_ntlm_and_spnego_tokens() {
        let ap_req = krb5_token([0x01, 0x00], 0x6e);
        let ap_rep = krb5_token([0x02, 0x00], 0x6f);
        // Bare tokens.
        assert_eq!(token_mechanism(&ntlm_message(1)), Mechanism::Ntlm);
        assert_eq!(token_mechanism(&ap_req), Mechanism::Kerberos);
        assert_eq!(token_mechanism(&tlv(0x6e, &[0x30, 0x00])), Mechanism::Kerberos, "a bare AP-REQ");
        // Windows' first Negotiate token on a domain: Kerberos listed first
        // (Microsoft's OID, then the standard one), with an optimistic AP-REQ.
        let kerberos = neg_token_init(&[OID_MS_KRB5, OID_KRB5, OID_NTLM], Some(&ap_req));
        assert_eq!(token_mechanism(&kerberos), Mechanism::Kerberos);
        // Without a ticket: NTLM only, with an NTLM NEGOTIATE inside.
        let ntlm = neg_token_init(&[OID_NTLM], Some(&ntlm_message(1)));
        assert_eq!(token_mechanism(&ntlm), Mechanism::Ntlm);
        // The token wins over the list: Kerberos listed, NTLM sent.
        assert_eq!(token_mechanism(&neg_token_init(&[OID_MS_KRB5, OID_NTLM], Some(&ntlm_message(1)))), Mechanism::Ntlm);
        // No optimistic token: the first mechanism listed.
        assert_eq!(token_mechanism(&neg_token_init(&[OID_MS_KRB5, OID_NTLM], None)), Mechanism::Kerberos);
        assert_eq!(token_mechanism(&neg_token_init(&[OID_NTLM, OID_MS_KRB5], None)), Mechanism::Ntlm);
        // Later legs: the server's choice and its token.
        assert_eq!(token_mechanism(&neg_token_resp(Some(OID_NTLM), Some(&ntlm_message(2)))), Mechanism::Ntlm);
        assert_eq!(token_mechanism(&neg_token_resp(Some(OID_MS_KRB5), Some(&ap_rep))), Mechanism::Kerberos);
        assert_eq!(token_mechanism(&neg_token_resp(Some(OID_KRB5), None)), Mechanism::Kerberos, "accept-completed, no token");
        assert_eq!(token_mechanism(&neg_token_resp(Some(OID_NTLM), Some(&ntlm_message(3)))), Mechanism::Ntlm);
        // Long-form lengths are read too.
        let mut long = ap_req.clone();
        long.extend(vec![0u8; 300]);
        let big = neg_token_init(&[OID_MS_KRB5], Some(&long));
        assert_eq!(token_mechanism(&big), Mechanism::Kerberos);
        // Package names as Windows reports them.
        assert_eq!(Mechanism::from_package("Kerberos"), Mechanism::Kerberos);
        assert_eq!(Mechanism::from_package("NTLM"), Mechanism::Ntlm);
        assert_eq!(Mechanism::from_package("Negotiate"), Mechanism::Unknown);
        assert_eq!((Mechanism::Kerberos.name(), Mechanism::Ntlm.name()), ("Kerberos", "NTLM"));
    }

    #[test]
    fn a_damaged_or_foreign_token_is_unknown_and_never_panics() {
        let ap_req = krb5_token([0x01, 0x00], 0x6e);
        let samples = [
            neg_token_init(&[OID_MS_KRB5, OID_KRB5, OID_NTLM], Some(&ap_req)),
            neg_token_resp(Some(OID_NTLM), Some(&ntlm_message(2))),
            ap_req.clone(),
        ];
        // Every truncation of a real-shaped token: no panic.
        for s in &samples {
            for cut in 0..s.len() {
                let _ = token_mechanism(&s[..cut]);
            }
        }
        assert_eq!(token_mechanism(&[]), Mechanism::Unknown);
        assert_eq!(token_mechanism(b"NTLMSSP"), Mechanism::Unknown, "seven bytes are not the signature");
        assert_eq!(token_mechanism(&[0x60, 0x84, 0xff, 0xff, 0xff, 0xff]), Mechanism::Unknown, "a length past the end");
        assert_eq!(token_mechanism(&[0x60, 0x85, 1, 1, 1, 1, 1]), Mechanism::Unknown, "a five-byte length");
        assert_eq!(token_mechanism(&tlv(0x60, &oid(&[0x2a, 0x03]))), Mechanism::Unknown, "another GSS mechanism");
        assert_eq!(token_mechanism(&tlv(0x30, &[])), Mechanism::Unknown);
        // SPNEGO nested in itself past any real depth stops.
        let mut nested = ntlm_message(1);
        for _ in 0..10 {
            nested = neg_token_resp(None, Some(&nested));
        }
        assert_eq!(token_mechanism(&nested), Mechanism::Unknown);
        // Pseudo-random bytes.
        let mut x: u32 = 0x9e37_79b9;
        for len in 0..512 {
            let bytes: Vec<u8> = (0..len)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    x as u8
                })
                .collect();
            let _ = token_mechanism(&bytes);
        }
    }

    #[test]
    fn channel_binding_hashes_with_the_certificate_s_own_hash() {
        // A skeletal certificate: SEQUENCE { tbs SEQUENCE {}, alg SEQUENCE { OID } }.
        let cert = |oid: &[u8]| {
            let alg = [&[0x30, (oid.len() + 2) as u8, 0x06, oid.len() as u8][..], oid].concat();
            let body = [&[0x30, 0x00][..], &alg].concat();
            [&[0x30, body.len() as u8][..], &body].concat()
        };
        let sha384_rsa = cert(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 12]);
        let ecdsa256 = cert(&[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 2]);
        let sha1_rsa = cert(&[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 5]);
        assert_eq!(signature_hash(&sha384_rsa), Some(SigHash::Sha384));
        assert_eq!(signature_hash(&ecdsa256), Some(SigHash::Sha256));
        assert_eq!(signature_hash(&sha1_rsa), None);
        let prefix = b"tls-server-end-point:".len();
        assert_eq!(tls_server_end_point(&sha384_rsa).len(), prefix + 48);
        assert_eq!(tls_server_end_point(&sha1_rsa).len(), prefix + 32, "SHA-1 is upgraded to SHA-256");
        assert_eq!(tls_server_end_point(b"not a certificate").len(), prefix + 32);
    }
}
