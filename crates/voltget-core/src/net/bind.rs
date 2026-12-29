// SPDX-License-Identifier: AGPL-3.0-only
//! Forcing a TCP socket out of a chosen adapter, and proving that it happened.
//!
//! This is the load-bearing piece of VoltGet's multi-link downloading. Everything
//! else — the scheduler, the per-interface pools, the telemetry — is only
//! meaningful if the bytes for a socket assigned to Wi-Fi genuinely leave
//! through Wi-Fi.
//!
//! # Why two mechanisms and not one
//!
//! We apply **both** `bind()` to the adapter's source address **and** the
//! `IP_UNICAST_IF` socket option, because they fail in different ways:
//!
//! * `bind()` alone pins the *source address*. Windows has used the strong host
//!   model since Vista, so a packet whose source is Wi-Fi's address will not be
//!   emitted on Ethernet — the route lookup is constrained to routes on the
//!   interface owning that address, and an impossible pairing fails the connect
//!   outright instead of silently leaking out of the wrong NIC. That failure
//!   mode is what we want: loud, not silent.
//! * `IP_UNICAST_IF` alone pins the *outgoing interface* during route lookup,
//!   overriding metric-based selection between two default routes. This is the
//!   case the old Node engine got wrong: it set `localAddress` only, which on a
//!   machine with two default gateways leaves the choice to route metrics.
//!
//! Together the source address and egress interface are both pinned and are
//! required to agree.
//!
//! # The byte-order trap
//!
//! `IP_UNICAST_IF` takes the interface index **in network byte order for IPv4**
//! and **in host byte order for IPv6**. Passing host order for IPv4 silently
//! selects a nonsense interface index — typically one that does not exist, so
//! traffic falls back to the default route and "bonding" quietly becomes one
//! link. There is a regression test pinning this below.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use tokio::net::{TcpSocket, TcpStream};

use crate::interfaces::{InterfaceId, NetInterface};
use crate::{Error, Result};

/// Evidence that a specific connection was pinned to a specific adapter.
///
/// Emitted into diagnostics so multi-link can be verified externally (with
/// `netstat`, Resource Monitor or a packet capture) rather than believed
/// because a counter says so.
#[derive(Debug, Clone, serde::Serialize)]
pub struct BindingProof {
    pub connection_id: u64,
    pub interface_id: InterfaceId,
    pub interface_name: String,
    /// Source address we asked the kernel for.
    pub requested_source: IpAddr,
    /// Source address the kernel actually gave the connected socket.
    pub actual_local: SocketAddr,
    pub dest: SocketAddr,
    /// Interface index passed to `IP_UNICAST_IF`/`IPV6_UNICAST_IF`.
    pub unicast_if_index: u32,
    /// False when the socket option was rejected and only `bind()` is pinning us.
    pub unicast_if_applied: bool,
}

impl BindingProof {
    /// Whether the kernel honoured the requested source address.
    ///
    /// A mismatch means the connection is not on the adapter the scheduler
    /// believes it is, so its bytes must not be credited to that interface.
    pub fn is_honoured(&self) -> bool {
        self.actual_local.ip() == self.requested_source
    }
}

#[cfg(windows)]
mod sys {
    use windows_sys::Win32::Networking::WinSock::{
        setsockopt, IPPROTO_IP, IPPROTO_IPV6, IP_UNICAST_IF, IPV6_UNICAST_IF, SOCKET, SOCKET_ERROR,
        WSAGetLastError,
    };

    // `setsockopt` takes `i32` for level and option name. windows-sys has
    // changed the declared type of these constants between releases (i32 in
    // some, u32 in others), so the casts are written explicitly even where
    // they are currently no-ops: without them a dependency bump becomes a
    // compile error in FFI code rather than a silent recompile.
    #[allow(clippy::unnecessary_cast)]
    mod opt {
        use super::*;
        pub const LEVEL_IP: i32 = IPPROTO_IP as i32;
        pub const LEVEL_IPV6: i32 = IPPROTO_IPV6 as i32;
        pub const NAME_IP_UNICAST_IF: i32 = IP_UNICAST_IF as i32;
        pub const NAME_IPV6_UNICAST_IF: i32 = IPV6_UNICAST_IF as i32;
    }

    /// Pin the socket's outgoing interface for IPv4.
    ///
    /// The index must be supplied in **network byte order** — see the module
    /// docs. Returns the Win32 error code on failure.
    ///
    /// # Safety
    /// `handle` must be a live socket handle owned by the caller.
    pub unsafe fn set_unicast_if_v4(handle: SOCKET, if_index: u32) -> Result<(), i32> {
        // Goes through the same helper the byte-order regression test pins, so
        // the test cannot pass while this path does something different.
        let value: u32 = super::unicast_if_v4_wire_value(if_index);
        let rc = setsockopt(
            handle,
            opt::LEVEL_IP,
            opt::NAME_IP_UNICAST_IF,
            &value as *const u32 as *const u8,
            std::mem::size_of::<u32>() as i32,
        );
        if rc == SOCKET_ERROR {
            Err(WSAGetLastError())
        } else {
            Ok(())
        }
    }

    /// Pin the socket's outgoing interface for IPv6.
    ///
    /// Unlike IPv4 this one takes **host byte order**.
    ///
    /// # Safety
    /// `handle` must be a live socket handle owned by the caller.
    pub unsafe fn set_unicast_if_v6(handle: SOCKET, if_index: u32) -> Result<(), i32> {
        let value: u32 = super::unicast_if_v6_wire_value(if_index);
        let rc = setsockopt(
            handle,
            opt::LEVEL_IPV6,
            opt::NAME_IPV6_UNICAST_IF,
            &value as *const u32 as *const u8,
            std::mem::size_of::<u32>() as i32,
        );
        if rc == SOCKET_ERROR {
            Err(WSAGetLastError())
        } else {
            Ok(())
        }
    }
}

/// Encode the interface index the way `IP_UNICAST_IF` expects for IPv4.
///
/// Extracted so the byte-order contract can be unit tested without a socket.
#[cfg_attr(target_os = "android", allow(dead_code))]
pub(crate) fn unicast_if_v4_wire_value(if_index: u32) -> u32 {
    if_index.to_be()
}

/// Encode the interface index the way `IPV6_UNICAST_IF` expects.
#[cfg_attr(target_os = "android", allow(dead_code))]
pub(crate) fn unicast_if_v6_wire_value(if_index: u32) -> u32 {
    if_index
}

/// Create a TCP socket pinned to `iface`, ready to connect to `dest`.
///
/// The returned socket has both the source address and the egress interface
/// pinned. `connect` is left to the caller so timeouts can be applied around it.
pub fn bound_socket(
    iface: &NetInterface,
    dest: &SocketAddr,
) -> Result<(TcpSocket, IpAddr, bool)> {
    let source = iface.source_for(&dest.ip()).ok_or_else(|| {
        Error::NoUsableInterface(format!(
            "adapter {} has no {} source address",
            iface.name,
            if dest.is_ipv4() { "IPv4" } else { "IPv6" }
        ))
    })?;

    let socket = if dest.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };

    // Pin the egress interface before binding so route selection is already
    // constrained when the address is attached.
    //
    // Loopback destinations are the exception: the packet never leaves the
    // host, so naming an egress adapter is meaningless and, with an index that
    // does not own the route, can make the connect fail outright. Binding the
    // source address still does the real work there.
    let unicast_if_applied = if dest.ip().is_loopback() {
        false
    } else {
        let pinned = apply_unicast_if(&socket, iface, dest.is_ipv4());
        refuse_unpinned(pinned, iface)?;
        pinned
    };

    // Port 0 lets the kernel pick an ephemeral port on that adapter.
    let bind_addr = SocketAddr::new(source, 0);
    socket.bind(bind_addr).map_err(|e| {
        Error::Io(std::io::Error::new(
            e.kind(),
            format!(
                "bind to {} on adapter {} failed: {e}",
                source, iface.name
            ),
        ))
    })?;

    Ok((socket, source, unicast_if_applied))
}

/// A socket Windows would not pin to its adapter is refused (NET-D3b): bound
/// to the adapter's address alone, it stays on that adapter only under
/// Windows' default strong-host model, and with weak-host sending on (some
/// VPN and virtualisation setups turn it on) it could leave by another one —
/// one the user's rules may exclude.
///
/// Linux the more so: it sends by its routing table whatever address the
/// socket has, so only a socket bound to its adapter (`SO_BINDTOIFINDEX`, or
/// `SO_BINDTODEVICE` by name when the kernel refuses the index) stays on it.
/// When the kernel takes neither (before 5.7 both are kept for root) the
/// connection is refused: it is never made unpinned, not even when the
/// routing table happens to send it by the adapter today (I6).
///
/// Not on other systems, where nothing pins (the build there exists for
/// tests).
pub(crate) fn refuse_unpinned(pinned: bool, iface: &NetInterface) -> Result<()> {
    if pinned || !cfg!(any(windows, target_os = "linux", target_os = "android")) {
        return Ok(());
    }
    if cfg!(windows) {
        return Err(Error::NoUsableInterface(format!(
            "Windows would not keep this connection on adapter {}, so it was not made",
            iface.name
        )));
    }
    if cfg!(target_os = "android") {
        return Err(Error::NoUsableInterface(format!(
            "Android would not keep this connection on {}, so it was not made",
            iface.description
        )));
    }
    Err(Error::NoUsableInterface(format!(
        "The system would not keep this connection on adapter {} (binding a connection to an adapter needs Linux 5.7 or later), so it was not made",
        iface.name
    )))
}

/// Attempts at a pinned connect that Windows refuses with WSAEADDRINUSE.
const ADDR_IN_USE_ATTEMPTS: usize = 4;

/// Connect a socket pinned to `iface` (see [`bound_socket`]) to `dest`
/// within `timeout`. Returns the stream, the source address asked for and
/// whether the egress interface was pinned.
///
/// The bind that pinning needs makes Windows choose the ephemeral port
/// before it knows the destination, so on a busy machine it can choose one
/// whose connection to this same destination is still in TIME_WAIT, and the
/// connect fails with WSAEADDRINUSE (os error 10048). A new socket gets
/// another port: that is tried, a few times, within the same timeout.
/// Measured in the N-END-02 endurance run: a watch look failed this way
/// after 24 minutes, with about 2,100 connections in TIME_WAIT.
pub async fn connect_pinned(iface: &NetInterface, dest: SocketAddr, timeout: Duration) -> Result<(TcpStream, IpAddr, bool)> {
    connect_pinned_with(|| bound_socket(iface, &dest), dest, timeout).await
}

async fn connect_pinned_with(
    mut socket: impl FnMut() -> Result<(TcpSocket, IpAddr, bool)>,
    dest: SocketAddr,
    timeout: Duration,
) -> Result<(TcpStream, IpAddr, bool)> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut attempt = 1;
    loop {
        let (s, source, unicast_applied) = socket()?;
        match tokio::time::timeout_at(deadline, s.connect(dest)).await {
            Err(_) => return Err(Error::Timeout(timeout)),
            Ok(Ok(stream)) => return Ok((stream, source, unicast_applied)),
            Ok(Err(e)) if e.kind() == std::io::ErrorKind::AddrInUse && attempt < ADDR_IN_USE_ATTEMPTS => {
                tracing::debug!(attempt, "the port chosen for a connection was still in use for this destination; trying another");
                attempt += 1;
            }
            Ok(Err(e)) => return Err(e.into()),
        }
    }
}

#[cfg(windows)]
fn apply_unicast_if(socket: &TcpSocket, iface: &NetInterface, is_v4: bool) -> bool {
    use std::os::windows::io::AsRawSocket;
    unicast_if_on(socket.as_raw_socket(), iface, is_v4)
}

/// Pin a QUIC endpoint's UDP socket to `iface`'s egress interface, as
/// [`bound_socket`] pins a TCP socket. Applied after the source-address
/// bind: a UDP socket chooses its route per datagram, so nothing has been
/// routed yet. Returns whether Windows took it.
#[cfg(windows)]
pub fn pin_udp_socket(socket: &std::net::UdpSocket, iface: &NetInterface, is_v4: bool) -> bool {
    use std::os::windows::io::AsRawSocket;
    unicast_if_on(socket.as_raw_socket(), iface, is_v4)
}

/// Linux: the UDP socket bound to its adapter, as a TCP socket is.
#[cfg(target_os = "linux")]
pub fn pin_udp_socket(socket: &std::net::UdpSocket, iface: &NetInterface, is_v4: bool) -> bool {
    use std::os::unix::io::AsRawFd;
    bind_to_adapter(socket.as_raw_fd(), iface, is_v4)
}

/// Android: the UDP socket marked for its network (`crate::android::pin`).
#[cfg(target_os = "android")]
pub fn pin_udp_socket(socket: &std::net::UdpSocket, iface: &NetInterface, _is_v4: bool) -> bool {
    use std::os::unix::io::AsRawFd;
    crate::android::pin(socket.as_raw_fd(), iface.id.if_index)
}

#[cfg(target_os = "android")]
fn apply_unicast_if(socket: &TcpSocket, iface: &NetInterface, _is_v4: bool) -> bool {
    use std::os::unix::io::AsRawFd;
    crate::android::pin(socket.as_raw_fd(), iface.id.if_index)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
pub fn pin_udp_socket(_socket: &std::net::UdpSocket, _iface: &NetInterface, _is_v4: bool) -> bool {
    false
}

#[cfg(all(test, any(windows, target_os = "linux")))]
thread_local! {
    /// Tests only: Windows refuses `IP_UNICAST_IF` on this thread.
    static REFUSE_UNICAST_IF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(all(test, target_os = "linux"))]
thread_local! {
    /// Tests only: the kernel refuses `SO_BINDTOIFINDEX` on this thread (as
    /// one older than 5.7 does), so the bind by name is what is left.
    static REFUSE_BY_INDEX: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(windows)]
fn unicast_if_on(raw: std::os::windows::io::RawSocket, iface: &NetInterface, is_v4: bool) -> bool {
    use windows_sys::Win32::Networking::WinSock::SOCKET;

    #[cfg(test)]
    if REFUSE_UNICAST_IF.with(std::cell::Cell::get) {
        return false;
    }

    let handle = raw as SOCKET;
    // IPv4 and IPv6 have separate index spaces on Windows.
    let index = if is_v4 {
        iface.id.if_index
    } else {
        iface.ipv6_if_index
    };
    if index == 0 {
        tracing::warn!(
            adapter = %iface.name,
            "no interface index for this family; the connection is not made"
        );
        return false;
    }

    let res = unsafe {
        if is_v4 {
            sys::set_unicast_if_v4(handle, index)
        } else {
            sys::set_unicast_if_v6(handle, index)
        }
    };

    match res {
        Ok(()) => true,
        Err(code) => {
            // The connection is refused (`refuse_unpinned`): the source
            // address alone keeps it on its adapter only under the strong
            // host model.
            tracing::warn!(
                adapter = %iface.name,
                if_index = index,
                wsa_error = code,
                "IP_UNICAST_IF rejected; the connection is not made"
            );
            false
        }
    }
}

#[cfg(target_os = "linux")]
fn apply_unicast_if(socket: &TcpSocket, iface: &NetInterface, is_v4: bool) -> bool {
    use std::os::unix::io::AsRawFd;
    bind_to_adapter(socket.as_raw_fd(), iface, is_v4)
}

/// Bind a socket to `iface` by the kernel's index for it
/// (`SO_BINDTOIFINDEX`): everything it sends leaves by that adapter, by a
/// route of that adapter's, whatever the routing table prefers; and only
/// what arrives on it is received. The index, not the name: the index is the
/// adapter's identity, and a name can be given to another device.
///
/// Since Linux 5.7 any process may bind a socket that is not bound yet;
/// before, only root (`CAP_NET_RAW`), and the kernel says no (`EPERM`).
///
/// When the index is refused, the adapter's name is tried
/// (`SO_BINDTODEVICE`), and only while that name still belongs to the same
/// index, so a name given to another device since the list was read is never
/// bound to. `false` when neither took: the caller refuses the connection
/// ([`refuse_unpinned`]).
#[cfg(target_os = "linux")]
fn bind_to_adapter(fd: std::os::unix::io::RawFd, iface: &NetInterface, is_v4: bool) -> bool {
    #[cfg(test)]
    if REFUSE_UNICAST_IF.with(std::cell::Cell::get) {
        return false;
    }
    let index = if is_v4 { iface.id.if_index } else { iface.ipv6_if_index };
    let Ok(value) = libc::c_int::try_from(index) else { return false };
    if value == 0 {
        tracing::warn!(adapter = %iface.name, "no interface index for this adapter; the connection is not made");
        return false;
    }
    #[cfg(test)]
    let by_index_refused = REFUSE_BY_INDEX.with(std::cell::Cell::get);
    #[cfg(not(test))]
    let by_index_refused = false;
    let rc = if by_index_refused {
        -1
    } else {
        // SAFETY: a live descriptor owned by the caller, and an int of the size given.
        unsafe { libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_BINDTOIFINDEX, (&value as *const libc::c_int).cast(), std::mem::size_of::<libc::c_int>() as libc::socklen_t) }
    };
    if rc == 0 {
        return true;
    }
    let by_index = if by_index_refused { std::io::Error::from_raw_os_error(libc::EPERM) } else { std::io::Error::last_os_error() };
    match bind_to_device_named(fd, &iface.name, index) {
        Ok(()) => {
            tracing::debug!(adapter = %iface.name, if_index = index, error = %by_index, "the kernel would not bind the socket by the adapter's index; bound it by name");
            true
        }
        Err(by_name) => {
            tracing::warn!(adapter = %iface.name, if_index = index, by_index = %by_index, by_name = %by_name, "the kernel would not bind the socket to its adapter; the connection is not made");
            false
        }
    }
}

/// `SO_BINDTODEVICE` with `name`, when `name` is still the device of `index`.
#[cfg(target_os = "linux")]
fn bind_to_device_named(fd: std::os::unix::io::RawFd, name: &str, index: u32) -> std::io::Result<()> {
    let Ok(c) = std::ffi::CString::new(name) else {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "the adapter's name holds a NUL byte"));
    };
    // IFNAMSIZ is 16 with the NUL: a longer name is no kernel device name.
    if c.as_bytes_with_nul().len() > libc::IFNAMSIZ {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "the adapter's name is longer than a device name can be"));
    }
    // SAFETY: a NUL-terminated name; 0 is the answer for none.
    if unsafe { libc::if_nametoindex(c.as_ptr()) } != index {
        return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "the adapter's name no longer belongs to its index"));
    }
    let bytes = c.as_bytes_with_nul();
    // SAFETY: a live descriptor owned by the caller, and a buffer of the length given.
    let rc = unsafe { libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_BINDTODEVICE, bytes.as_ptr().cast(), bytes.len() as libc::socklen_t) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
fn apply_unicast_if(_socket: &TcpSocket, _iface: &NetInterface, _is_v4: bool) -> bool {
    false
}

/// Confirm a connected socket really sits on the adapter we asked for.
///
/// Called after `connect` returns. If the kernel handed us a different local
/// address than we bound, the connection is disowned rather than used, because
/// crediting its bytes to the wrong interface would corrupt every scheduling
/// decision downstream and make the UI lie about bonding.
pub fn verify_binding(
    connection_id: u64,
    iface: &NetInterface,
    requested_source: IpAddr,
    unicast_if_applied: bool,
    actual_local: SocketAddr,
    dest: SocketAddr,
) -> Result<BindingProof> {
    let proof = BindingProof {
        connection_id,
        interface_id: iface.id,
        interface_name: iface.name.clone(),
        requested_source,
        actual_local,
        dest,
        unicast_if_index: if dest.is_ipv4() {
            iface.id.if_index
        } else {
            iface.ipv6_if_index
        },
        unicast_if_applied,
    };

    if !proof.is_honoured() {
        // The addresses are diagnostics (`VOLTGET_LOG=debug`, beside each
        // "connection bound"); the error is logged and shown, so it names
        // the adapter only.
        tracing::debug!(
            connection_id,
            adapter = %iface.name,
            requested = %requested_source,
            actual = %actual_local,
            "connection not on the source address asked for"
        );
        return Err(Error::InterfaceLost(format!(
            "adapter {}: the connection is not on the address asked for — refusing to \
             attribute it to {}",
            iface.name, iface.name
        )));
    }
    Ok(proof)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interfaces::{InterfaceKind, MeteredHint, OperState};

    /// Dual-stack adapter. The IPv6 index is deliberately *different* from the
    /// IPv4 one: Windows keeps separate index spaces, and using `IfIndex` where
    /// `Ipv6IfIndex` is required selects the wrong adapter or none at all.
    fn dual_stack_iface(if_index: u32, ipv6_if_index: u32, v4: &str, v6: &str) -> NetInterface {
        NetInterface {
            id: InterfaceId::new(if_index),
            ipv6_if_index,
            name: "TestNIC6".into(),
            description: "Test dual stack".into(),
            kind: InterfaceKind::Ethernet,
            oper_state: OperState::Up,
            ipv4: vec![v4.parse().unwrap()],
            ipv6: vec![v6.parse().unwrap()],
            has_gateway: true,
            link_speed_bps: Some(1_000_000_000),
            mtu: Some(1500),
            metered_hint: MeteredHint::Unmetered,
        }
    }

    /// NET-D3b: a connection Windows will not pin to its adapter is refused.
    /// Before, it went on with the source address bound alone, which keeps it
    /// on its adapter only under Windows' default strong-host model: with
    /// weak-host sending on (some VPN and virtualisation setups turn it on),
    /// it could leave by another adapter, one the user's rules exclude.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_connection_its_adapter_cannot_be_pinned_to_is_refused() {
        let iface = test_iface(1, "127.0.0.1");
        let away: SocketAddr = "192.0.2.10:443".parse().unwrap();
        REFUSE_UNICAST_IF.with(|r| r.set(true));
        let tcp = bound_socket(&iface, &away).map(|(_, source, pinned)| (source, pinned));
        let udp = crate::net::quic::bound_udp_socket(&iface, &away).map(|(_, source, pinned)| (source, pinned));
        // A loopback destination is never pinned (the packet never leaves
        // this machine): it is made as before.
        let home = bound_socket(&iface, &"127.0.0.1:9".parse().unwrap()).map(|(_, source, pinned)| (source, pinned));
        REFUSE_UNICAST_IF.with(|r| r.set(false));
        assert!(matches!(tcp, Err(Error::NoUsableInterface(_))), "a TCP socket went on unpinned: {tcp:?}");
        assert!(matches!(udp, Err(Error::NoUsableInterface(_))), "a QUIC socket went on unpinned: {udp:?}");
        assert!(home.is_ok(), "{home:?}");
    }

    /// I6, the Linux twin: a socket the kernel will not bind to its adapter,
    /// neither by index nor by name, is refused, TCP and QUIC alike, even
    /// when the routing table would send it by that adapter anyway (here the
    /// destination is this machine's own address on the adapter). Never
    /// made unpinned.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn on_linux_a_connection_its_adapter_cannot_be_pinned_to_is_refused() {
        let iface = test_iface(1, "127.0.0.1");
        let away: SocketAddr = "192.0.2.10:443".parse().unwrap();
        REFUSE_UNICAST_IF.with(|r| r.set(true));
        let tcp = bound_socket(&iface, &away).map(|(_, source, pinned)| (source, pinned));
        let udp = crate::net::quic::bound_udp_socket(&iface, &away).map(|(_, source, pinned)| (source, pinned));
        let home = bound_socket(&iface, &"127.0.0.1:9".parse().unwrap()).map(|(_, source, pinned)| (source, pinned));
        REFUSE_UNICAST_IF.with(|r| r.set(false));
        assert!(matches!(tcp, Err(Error::NoUsableInterface(_))), "a TCP socket went on unpinned: {tcp:?}");
        assert!(matches!(udp, Err(Error::NoUsableInterface(_))), "a QUIC socket went on unpinned: {udp:?}");
        assert!(home.is_ok(), "a loopback destination is never pinned: {home:?}");
    }

    /// I6: when the kernel refuses the index, the adapter is bound by its
    /// name, and only while the name is still that index's; a name that
    /// belongs to no device (or another index) leaves the connection refused.
    #[cfg(target_os = "linux")]
    #[test]
    fn on_linux_a_refused_index_falls_back_to_the_name_of_the_same_device() {
        let lo_index = {
            let c = std::ffi::CString::new("lo").unwrap();
            // SAFETY: a NUL-terminated name.
            unsafe { libc::if_nametoindex(c.as_ptr()) }
        };
        assert_ne!(lo_index, 0, "every Linux system has a loopback device");
        let lo = NetInterface { name: "lo".into(), ..test_iface(lo_index, "127.0.0.1") };
        let elsewhere = NetInterface { name: "vg-no-such0".into(), ..test_iface(lo_index, "127.0.0.1") };
        let other_index = NetInterface { name: "lo".into(), ..test_iface(lo_index + 1000, "127.0.0.1") };
        let away: SocketAddr = "192.0.2.10:443".parse().unwrap();
        REFUSE_BY_INDEX.with(|r| r.set(true));
        let by_name = bound_socket(&lo, &away).map(|(_, _, pinned)| pinned);
        let no_device = bound_socket(&elsewhere, &away).map(|(_, _, pinned)| pinned);
        let renamed = bound_socket(&other_index, &away).map(|(_, _, pinned)| pinned);
        REFUSE_BY_INDEX.with(|r| r.set(false));
        assert!(matches!(by_name, Ok(true)), "bound by name: {by_name:?}");
        assert!(matches!(no_device, Err(Error::NoUsableInterface(_))), "{no_device:?}");
        assert!(matches!(renamed, Err(Error::NoUsableInterface(_))), "{renamed:?}");
    }

    fn test_iface(if_index: u32, ip: &str) -> NetInterface {
        NetInterface {
            id: InterfaceId::new(if_index),
            ipv6_if_index: if_index,
            name: "TestNIC".into(),
            description: "Test".into(),
            kind: InterfaceKind::Ethernet,
            oper_state: OperState::Up,
            ipv4: vec![ip.parse().unwrap()],
            ipv6: vec![],
            has_gateway: true,
            link_speed_bps: Some(1_000_000_000),
            mtu: Some(1500),
            metered_hint: MeteredHint::Unmetered,
        }
    }

    /// Regression test for the documented byte-order trap.
    ///
    /// Getting this backwards does not error — it selects a bogus interface
    /// index, traffic silently falls back to the default route, and multi-link
    /// degrades to one link while still reporting success.
    #[test]
    fn ipv4_unicast_if_is_network_byte_order() {
        // Interface index 3 (this machine's Ethernet) must go on the wire as
        // 0x03000000 on a little-endian host, not 0x00000003.
        assert_eq!(unicast_if_v4_wire_value(3), 3u32.to_be());
        #[cfg(target_endian = "little")]
        {
            assert_eq!(unicast_if_v4_wire_value(3), 0x0300_0000);
            assert_ne!(
                unicast_if_v4_wire_value(3),
                3,
                "host byte order here would select a nonexistent interface"
            );
            assert_eq!(unicast_if_v4_wire_value(12), 0x0C00_0000);
        }
    }

    /// A connection whose source port and destination are still in
    /// TIME_WAIT: the connect is refused with WSAEADDRINUSE, as Windows does
    /// when it picks such a port for a pinned socket.
    #[cfg(windows)]
    async fn a_port_in_time_wait() -> (tokio::net::TcpListener, u16) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let s = TcpSocket::new_v4().unwrap();
        s.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = s.local_addr().unwrap().port();
        let mut client = s.connect(listener.local_addr().unwrap()).await.unwrap();
        let (mut server, _) = listener.accept().await.unwrap();
        // The client closes first, so its side of the connection waits.
        client.shutdown().await.unwrap();
        let mut buf = [0u8; 1];
        assert_eq!(server.read(&mut buf).await.unwrap(), 0);
        drop(server);
        assert_eq!(client.read(&mut buf).await.unwrap(), 0);
        drop(client);
        (listener, port)
    }

    #[cfg(windows)]
    fn on_port(port: u16) -> Result<(TcpSocket, IpAddr, bool)> {
        let s = TcpSocket::new_v4()?;
        s.bind(SocketAddr::new([127, 0, 0, 1].into(), port))?;
        Ok((s, [127, 0, 0, 1].into(), false))
    }

    // Windows' own behaviour (it binds a port still in TIME_WAIT and refuses
    // the connect); Linux refuses the bind itself, which these cannot stage.
    #[cfg(windows)]
    #[tokio::test]
    async fn a_connect_refused_because_its_port_is_in_time_wait_is_tried_again_on_another() {
        let (listener, port) = a_port_in_time_wait().await;
        let dest = listener.local_addr().unwrap();
        // The failure itself, as the endurance run met it.
        let err = on_port(port).unwrap().0.connect(dest).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AddrInUse, "{err}");
        // The first socket gets that port, the next one any other.
        let mut made = 0;
        let (stream, _, _) = connect_pinned_with(
            || {
                made += 1;
                on_port(if made == 1 { port } else { 0 })
            },
            dest,
            Duration::from_secs(5),
        )
        .await
        .expect("a second socket connects");
        assert_eq!(made, 2);
        assert_ne!(stream.local_addr().unwrap().port(), port);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_port_that_stays_in_use_is_given_up_on() {
        let (listener, port) = a_port_in_time_wait().await;
        let mut made = 0;
        let err = connect_pinned_with(
            || {
                made += 1;
                on_port(port)
            },
            listener.local_addr().unwrap(),
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert_eq!(made, ADDR_IN_USE_ATTEMPTS, "a bounded number of tries");
        assert!(matches!(&err, Error::Io(e) if e.kind() == std::io::ErrorKind::AddrInUse), "{err:?}");
    }

    #[test]
    fn ipv6_unicast_if_is_host_byte_order() {
        assert_eq!(unicast_if_v6_wire_value(12), 12);
    }

    #[test]
    fn binding_proof_detects_wrong_local_address() {
        let iface = test_iface(3, "192.168.0.28");
        let err = verify_binding(
            1,
            &iface,
            "192.168.0.28".parse().unwrap(),
            true,
            // Kernel put us on a different adapter.
            "10.0.0.7:51000".parse().unwrap(),
            "93.184.216.34:443".parse().unwrap(),
        )
        .unwrap_err();
        assert!(matches!(err, Error::InterfaceLost(_)));
        // The error is logged and shown: the adapter, not its addresses.
        let text = err.to_string();
        assert!(!text.contains("192.168.") && !text.contains("10.0.0.7"), "{text}");
    }

    #[test]
    fn binding_proof_accepts_matching_local_address() {
        let iface = test_iface(3, "192.168.0.28");
        let proof = verify_binding(
            1,
            &iface,
            "192.168.0.28".parse().unwrap(),
            true,
            "192.168.0.28:51000".parse().unwrap(),
            "93.184.216.34:443".parse().unwrap(),
        )
        .unwrap();
        assert!(proof.is_honoured());
        assert_eq!(proof.unicast_if_index, 3);
    }

    #[test]
    fn refuses_adapter_without_matching_address_family() {
        let iface = test_iface(3, "192.168.0.28"); // no IPv6
        let dest: SocketAddr = "[2606:4700:4700::1111]:443".parse().unwrap();
        let err = bound_socket(&iface, &dest).unwrap_err();
        assert!(matches!(err, Error::NoUsableInterface(_)));
    }

    #[test]
    fn ipv6_uses_the_ipv6_index_space_not_the_ipv4_one() {
        // Windows reports IfIndex and Ipv6IfIndex separately and they routinely
        // differ. Passing the IPv4 index to IPV6_UNICAST_IF names a different
        // adapter, so the socket quietly leaves via the default route.
        let iface = dual_stack_iface(3, 17, "192.168.0.28", "2001:db8::5");
        let v6_dest: SocketAddr = "[2606:4700:4700::1111]:443".parse().unwrap();
        let v4_dest: SocketAddr = "1.1.1.1:443".parse().unwrap();

        let proof6 = verify_binding(
            1,
            &iface,
            "2001:db8::5".parse().unwrap(),
            true,
            "[2001:db8::5]:51000".parse().unwrap(),
            v6_dest,
        )
        .unwrap();
        assert_eq!(proof6.unicast_if_index, 17, "IPv6 must use Ipv6IfIndex");

        let proof4 = verify_binding(
            2,
            &iface,
            "192.168.0.28".parse().unwrap(),
            true,
            "192.168.0.28:51001".parse().unwrap(),
            v4_dest,
        )
        .unwrap();
        assert_eq!(proof4.unicast_if_index, 3, "IPv4 must use IfIndex");
    }

    #[test]
    fn source_selection_is_per_address_family() {
        let iface = dual_stack_iface(3, 17, "192.168.0.28", "2001:db8::5");
        assert_eq!(
            iface.source_for(&"1.1.1.1".parse().unwrap()),
            Some("192.168.0.28".parse().unwrap())
        );
        assert_eq!(
            iface.source_for(&"2606:4700:4700::1111".parse().unwrap()),
            Some("2001:db8::5".parse().unwrap())
        );
    }

    /// An adapter with no IPv6 address must refuse an IPv6 destination outright.
    ///
    /// Silently falling back to ordinary routing here would produce a connection
    /// on whatever adapter the route table preferred, while the scheduler still
    /// credited its bytes to this one.
    #[test]
    fn ipv4_only_adapter_refuses_ipv6_rather_than_falling_back() {
        let iface = test_iface(3, "192.168.0.28");
        let dest: SocketAddr = "[2606:4700:4700::1111]:443".parse().unwrap();
        match bound_socket(&iface, &dest) {
            Err(Error::NoUsableInterface(msg)) => {
                assert!(msg.contains("IPv6"), "error should name the family: {msg}");
            }
            Err(other) => panic!("wrong error: {other:?}"),
            Ok(_) => panic!("must not bind an IPv6 destination without an IPv6 source"),
        }
    }

    /// Real IPv6 socket path, when this machine has IPv6 at all.
    #[cfg(windows)]
    #[test]
    fn binds_a_real_ipv6_socket_when_available() {
        let ifaces = crate::interfaces::enumerate().unwrap();
        let Some(iface) = ifaces
            .iter()
            .find(|i| i.is_usable() && i.primary_ipv6().is_some())
        else {
            // Recorded as a skip, not a pass: IPv6 binding is unverified on any
            // host without an IPv6 address.
            eprintln!(
                "SKIP: no usable adapter has an IPv6 address;                  IPV6_UNICAST_IF remains unit-tested only on this machine"
            );
            return;
        };
        let dest: SocketAddr = "[2606:4700:4700::1111]:443".parse().unwrap();
        let (socket, source, unicast_applied) =
            bound_socket(iface, &dest).expect("binding a real IPv6 adapter must succeed");
        let local = socket.local_addr().expect("bound socket has a local addr");
        assert_eq!(local.ip(), source);
        assert!(local.is_ipv6());
        assert!(
            unicast_applied,
            "IPV6_UNICAST_IF was rejected on adapter {}",
            iface.name
        );
    }

    /// Exercises the real socket path: create, set IP_UNICAST_IF, bind.
    #[cfg(windows)]
    #[test]
    fn binds_a_real_socket_to_a_real_adapter() {
        let ifaces = crate::interfaces::enumerate().unwrap();
        let Some(iface) = ifaces.iter().find(|i| i.is_usable() && i.primary_ipv4().is_some())
        else {
            eprintln!("no usable IPv4 adapter on this machine; skipping");
            return;
        };
        let dest: SocketAddr = "1.1.1.1:443".parse().unwrap();
        let (socket, source, unicast_applied) =
            bound_socket(iface, &dest).expect("binding a real adapter must succeed");

        // The socket must report the source address we asked for, before any
        // connect happens.
        let local = socket.local_addr().expect("bound socket has a local addr");
        assert_eq!(
            local.ip(),
            source,
            "kernel did not honour the requested source address"
        );
        assert_eq!(source, IpAddr::V4(iface.primary_ipv4().unwrap()));
        // IP_UNICAST_IF is supported on every Windows we target; if this ever
        // regresses we want to know rather than silently lose the guarantee.
        assert!(
            unicast_applied,
            "IP_UNICAST_IF was rejected on adapter {}",
            iface.name
        );
    }
}
