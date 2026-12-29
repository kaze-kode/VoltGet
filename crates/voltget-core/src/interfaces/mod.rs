// SPDX-License-Identifier: AGPL-3.0-only
//! Network interface discovery, classification and selection.
//!
//! This module is the ground truth for "which adapters can VoltGet actually send
//! bytes through". Everything downstream — the connection pools, the scheduler's
//! weighting, the telemetry the UI shows — keys off the [`InterfaceId`] values
//! produced here.
//!
//! Two properties matter more than anything else:
//!
//! 1. An [`InterfaceId`] must identify a *real* adapter we can bind a socket to,
//!    not a label the UI made up. The `if_index` is what the kernel uses.
//! 2. Adapters that cannot reach the internet (no gateway, link-local only,
//!    down, loopback) must never end up in a bonding set, because a worker
//!    assigned to one would stall forever holding a range hostage.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use serde::{Deserialize, Serialize};

#[cfg_attr(target_os = "android", allow(dead_code))]
mod classify;
#[cfg(windows)]
mod windows_impl;
#[cfg(windows)]
mod ras;

#[cfg(target_os = "linux")]
mod linux_impl;

#[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
mod fallback_impl;

pub use classify::{is_multiwan_eligible, AdapterTraits, InterfaceKind, MeteredHint};

/// The interface table's word on each adapter seen so far, keyed by
/// `if_index` and kept with the adapter's description, so a row is only ever
/// applied to the adapter it was read for (an index Windows gives to another
/// adapter, or a test's made-up adapter, finds none). Filled by [`enumerate`];
/// rows are replaced, never removed, as adapters are seen again.
static TRAITS: std::sync::OnceLock<std::sync::RwLock<std::collections::HashMap<u32, (String, AdapterTraits)>>> = std::sync::OnceLock::new();

fn traits_table() -> &'static std::sync::RwLock<std::collections::HashMap<u32, (String, AdapterTraits)>> {
    TRAITS.get_or_init(Default::default)
}

/// Remember the interface table's rows: `(if_index, description, traits)`.
#[cfg_attr(target_os = "android", allow(dead_code))]
pub(crate) fn remember_traits(rows: impl IntoIterator<Item = (u32, String, AdapterTraits)>) {
    let mut table = traits_table().write().unwrap_or_else(|e| e.into_inner());
    for (index, description, traits) in rows {
        table.insert(index, (description, traits));
    }
}

/// Stable handle for an adapter.
///
/// The kernel interface index is the identity — names are for humans and can
/// collide or be renamed. IPv4 and IPv6 have *separate* index spaces on Windows,
/// which is why both are carried.
///
/// `lane` names a *mirror lane* of a download: the adapter, downloading from
/// one of the download's verified mirrors (see `session::Mirror`). Lane 0 is
/// the adapter itself, downloading from the download's own address, and is
/// the only lane an adapter has outside a download. A socket is always bound
/// by `if_index`; the lane never reaches the network.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct InterfaceId {
    /// `IfIndex` from `GetAdaptersAddresses` (IPv4 index space).
    pub if_index: u32,
    /// Which of the download's sources this link downloads from; 0: its own
    /// address.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub lane: u16,
}

fn is_zero(v: &u16) -> bool {
    *v == 0
}

impl InterfaceId {
    pub const fn new(if_index: u32) -> Self {
        Self { if_index, lane: 0 }
    }

    /// This adapter, downloading from mirror `lane` (1 and up).
    pub const fn with_lane(self, lane: u16) -> Self {
        Self { if_index: self.if_index, lane }
    }

    /// The adapter this link runs on, as the rest of the app names it.
    pub const fn adapter(self) -> Self {
        Self::new(self.if_index)
    }

    /// A mirror lane, not the adapter's own link.
    pub const fn is_mirror(self) -> bool {
        self.lane != 0
    }
}

impl std::fmt::Display for InterfaceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.lane == 0 {
            write!(f, "if#{}", self.if_index)
        } else {
            write!(f, "if#{}/m{}", self.if_index, self.lane)
        }
    }
}

/// Operational state as reported by the OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OperState {
    Up,
    Down,
    Testing,
    Unknown,
    Dormant,
    NotPresent,
    LowerLayerDown,
}

impl OperState {
    pub fn is_up(self) -> bool {
        matches!(self, OperState::Up)
    }
}

/// A discovered adapter with everything the engine needs to decide whether and
/// how to use it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetInterface {
    pub id: InterfaceId,
    /// IPv6 interface index; differs from `id.if_index` on Windows.
    pub ipv6_if_index: u32,
    /// Adapter friendly name, e.g. "Wi-Fi" or "Ethernet".
    pub name: String,
    /// Hardware description, e.g. "Intel(R) Wireless-AC 9260 160MHz".
    pub description: String,
    pub kind: InterfaceKind,
    pub oper_state: OperState,
    /// Usable unicast IPv4 addresses (link-local 169.254/16 excluded).
    pub ipv4: Vec<Ipv4Addr>,
    /// Usable unicast IPv6 addresses (link-local fe80::/10 excluded), best
    /// source first ([`ipv6_sources`]).
    pub ipv6: Vec<Ipv6Addr>,
    /// True when the adapter has at least one default gateway configured.
    pub has_gateway: bool,
    /// Reported transmit link speed in bits/sec, when the driver provides it.
    pub link_speed_bps: Option<u64>,
    pub mtu: Option<u32>,
    /// Best-effort guess at whether this link costs the user money.
    pub metered_hint: MeteredHint,
}

impl NetInterface {
    /// Whether this adapter is plausibly able to carry a download.
    ///
    /// Deliberately conservative: a false positive here means the scheduler
    /// hands real work to a dead link and the user waits for a timeout, which is
    /// a far worse experience than simply not using a marginal adapter.
    pub fn is_usable(&self) -> bool {
        if !self.oper_state.is_up() {
            return false;
        }
        if matches!(self.kind, InterfaceKind::Loopback) {
            return false;
        }
        if self.ipv4.is_empty() && self.ipv6.is_empty() {
            return false;
        }
        // An adapter with addresses but no default gateway cannot reach an
        // origin on the internet. This is what filters out APIPA-only adapters
        // (a disconnected Wi-Fi card still reports 169.254.x.x).
        self.has_gateway
    }

    /// The interface table's row for this adapter, when there is one.
    pub fn traits(&self) -> Option<AdapterTraits> {
        let table = traits_table().read().unwrap_or_else(|e| e.into_inner());
        table.get(&self.id.if_index).filter(|(d, _)| *d == self.description).map(|(_, t)| *t)
    }

    /// Whether this is a link of its own a user can bond for Multi-WAN
    /// ([`is_multiwan_eligible`]): what Options › Networks offers. A VPN is
    /// not; it is listed apart there, for choosing by hand.
    pub fn multiwan_eligible(&self) -> bool {
        is_multiwan_eligible(self.kind, &self.description, &self.name, self.traits().as_ref())
    }

    /// Preferred IPv4 source address for binding.
    pub fn primary_ipv4(&self) -> Option<Ipv4Addr> {
        self.ipv4.first().copied()
    }

    /// Preferred IPv6 source address for binding.
    pub fn primary_ipv6(&self) -> Option<Ipv6Addr> {
        self.ipv6.first().copied()
    }

    /// Source address to bind for a connection to `dest`.
    ///
    /// For IPv6, an address of the destination's kind (ENG-049): a global
    /// destination is reached from a global address, and a unique-local one
    /// (`fc00::/7`, inside a site) from a unique-local one, when the adapter
    /// has one. `ipv6` is already best first ([`ipv6_sources`]).
    pub fn source_for(&self, dest: &IpAddr) -> Option<IpAddr> {
        match dest {
            IpAddr::V4(_) => self.primary_ipv4().map(IpAddr::V4),
            IpAddr::V6(d) => {
                let local = is_unique_local(d);
                self.ipv6.iter().find(|a| is_unique_local(a) == local).or(self.ipv6.first()).copied().map(IpAddr::V6)
            }
        }
    }

    /// Whether a bonding set should include this adapter *by default*.
    ///
    /// Virtual and VPN adapters are excluded by default — they usually ride on
    /// top of a physical adapter, so bonding them with their own underlying NIC
    /// double-counts one pipe and adds no bandwidth. The user can still select
    /// them explicitly; this only controls the default. Nor does the default
    /// take an adapter that is not a Wi-Fi, Ethernet or cellular link of its
    /// own ([`Self::multiwan_eligible`]): Options › Networks does not show
    /// those (a VPN is shown apart, for choosing by hand), so nothing the user
    /// cannot see there is used without their knowing.
    pub fn eligible_by_default(&self) -> bool {
        if !self.is_usable() || !self.multiwan_eligible() {
            return false;
        }
        match self.kind {
            InterfaceKind::Ethernet | InterfaceKind::WiFi | InterfaceKind::Mobile => true,
            InterfaceKind::Vpn
            | InterfaceKind::Virtual
            | InterfaceKind::Tunnel
            | InterfaceKind::Loopback
            | InterfaceKind::Other => false,
        }
    }
}

/// What the OS says about one IPv6 unicast address of an adapter, for
/// choosing the source of a connection (ENG-049).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ipv6Candidate {
    pub addr: Ipv6Addr,
    pub state: AddressState,
    /// A temporary (privacy) address, RFC 8981.
    pub temporary: bool,
}

/// Duplicate-address-detection state of an address (RFC 4862).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressState {
    /// In use, and the address new connections should use.
    Preferred,
    /// Still valid for connections already open; its preferred lifetime is
    /// over, so new ones should come from another (RFC 4862 5.5.4).
    Deprecated,
    /// Not yet proven unique on the link: nothing may be sent from it.
    Tentative,
    /// Another host on the link has it.
    Duplicate,
    Invalid,
}

/// Unique local addresses, `fc00::/7` (RFC 4193): they reach a site, not
/// the internet.
pub fn is_unique_local(a: &Ipv6Addr) -> bool {
    (a.segments()[0] & 0xfe00) == 0xfc00
}

/// An adapter's IPv6 source addresses, best first: the subset of RFC 6724
/// section 5 a download needs.
///
/// * Tentative, duplicate and invalid addresses are never used: Windows will
///   not send from them, so a connection bound to one fails.
/// * Preferred before deprecated (rule 3).
/// * Global before unique-local, for a global destination (rules 2 and 6);
///   [`NetInterface::source_for`] picks by the destination's kind.
/// * A temporary address before a public one (rule 7, Windows' default too).
///
/// With no IPv6 default gateway on the adapter nothing off its link can be
/// reached over IPv6, and a connection bound to one of these addresses would
/// wait out its timeout: there are none, and its IPv4 addresses carry the
/// download (`has_v6_gateway`, a gateway tracked per family).
pub fn ipv6_sources(candidates: &[Ipv6Candidate], has_v6_gateway: bool) -> Vec<Ipv6Addr> {
    if !has_v6_gateway {
        return Vec::new();
    }
    let mut usable: Vec<&Ipv6Candidate> = candidates
        .iter()
        .filter(|c| matches!(c.state, AddressState::Preferred | AddressState::Deprecated))
        .collect();
    // Stable: the OS's order breaks ties.
    usable.sort_by_key(|c| (c.state == AddressState::Deprecated, is_unique_local(&c.addr), !c.temporary));
    let mut out: Vec<Ipv6Addr> = Vec::new();
    for c in usable {
        if !out.contains(&c.addr) {
            out.push(c.addr);
        }
    }
    out
}

/// Snapshot of every adapter the OS reported, plus the time it was taken.
#[derive(Debug, Clone)]
pub struct InterfaceSnapshot {
    pub interfaces: Vec<NetInterface>,
    pub taken_at: std::time::Instant,
}

impl InterfaceSnapshot {
    pub fn get(&self, id: InterfaceId) -> Option<&NetInterface> {
        self.interfaces.iter().find(|i| i.id == id)
    }

    pub fn usable(&self) -> impl Iterator<Item = &NetInterface> {
        self.interfaces.iter().filter(|i| i.is_usable())
    }
}

/// Enumerate the machine's network adapters.
///
/// This hits the OS every call; callers that poll should cache via
/// [`InterfaceManager`].
pub fn enumerate() -> crate::Result<Vec<NetInterface>> {
    #[cfg(windows)]
    {
        windows_impl::enumerate()
    }
    #[cfg(target_os = "linux")]
    {
        linux_impl::enumerate()
    }
    // Android: what ConnectivityManager told the app (`crate::android`).
    #[cfg(target_os = "android")]
    {
        Ok(crate::android::interfaces())
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
    {
        fallback_impl::enumerate()
    }
}

/// The DNS servers Windows has for adapter `if_index`, in its order: what
/// [`crate::net::dns`] asks when the system resolver fails (ENG-023). Empty
/// when it has none, or is gone.
pub fn dns_servers(if_index: u32) -> Vec<IpAddr> {
    #[cfg(windows)]
    {
        windows_impl::dns_servers(if_index)
    }
    #[cfg(target_os = "linux")]
    {
        linux_impl::dns_servers(if_index)
    }
    #[cfg(target_os = "android")]
    {
        crate::android::dns_servers(if_index)
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
    {
        let _ = if_index;
        Vec::new()
    }
}

/// Whether Windows says this machine has any network at all.
///
/// `false` only when Windows reports no connectivity whatsoever
/// (`NetworkConnectivityLevelHintNone`): nothing downloaded can succeed, so
/// retrying would only spend attempts. Local-only access is still a network
/// — a download from a NAS works without the Internet — and an unknown or
/// hidden answer is taken as available rather than as a reason to stop.
pub fn network_available() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::NetworkManagement::IpHelper::GetNetworkConnectivityHint;
        use windows_sys::Win32::Networking::WinSock::{NetworkConnectivityLevelHintNone, NL_NETWORK_CONNECTIVITY_HINT};
        // SAFETY: a plain out-parameter struct; the call has no other
        // preconditions (Windows 10 2004 and later).
        let mut hint: NL_NETWORK_CONNECTIVITY_HINT = unsafe { std::mem::zeroed() };
        let rc = unsafe { GetNetworkConnectivityHint(&mut hint) };
        rc != 0 || hint.ConnectivityLevel != NetworkConnectivityLevelHintNone
    }
    // Linux: no adapter but loopback is up with an address.
    #[cfg(target_os = "linux")]
    {
        linux_impl::network_available()
    }
    #[cfg(target_os = "android")]
    {
        crate::android::network_available()
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
    {
        true
    }
}

/// The adapters Windows itself would send Internet traffic through: its
/// best route to a public IPv4 address (in the `if_index` space) and to a
/// public IPv6 address (in the `ipv6_if_index` space). `None` where there is
/// no such route.
///
/// For traffic VoltGet cannot bind to an adapter itself — the torrent
/// engine's sockets follow Windows' routing (`docs/TORRENT.md`) — this is
/// the adapter it will in fact use. Nothing is sent: the routing table is
/// only asked.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DefaultRoutes {
    pub v4: Option<u32>,
    pub v6: Option<u32>,
}

impl DefaultRoutes {
    /// The VPN (or other tunnel) of `listed` that IPv4 traffic leaves by now,
    /// the way every download can take; `None` when it leaves by a network
    /// card. An IPv6-only way out (Teredo, 6to4, IP-HTTPS) is not a VPN for
    /// IPv4 traffic.
    ///
    /// A tunnel often has no gateway of its own, and may have no address of
    /// its own either: the route is the proof that it is the way out. A
    /// connection over one without an address is refused
    /// ([`crate::net::bind::bound_socket`]) rather than sent past it.
    pub fn tunnel<'a>(&self, listed: &'a [NetInterface]) -> Option<&'a NetInterface> {
        listed.iter().find(|i| self.v4 == Some(i.id.if_index) && !i.eligible_by_default() && i.oper_state.is_up() && !matches!(i.kind, InterfaceKind::Loopback))
    }

    /// Whether `listed` cannot say what IPv4's way out is: an adapter that is
    /// not in it, or not up or without an address there. A list some seconds
    /// old does not know a VPN that has just connected.
    pub fn unknown_to(&self, listed: &[NetInterface]) -> bool {
        self.v4.is_some_and(|v4| !listed.iter().any(|i| i.id.if_index == v4 && i.oper_state.is_up() && !i.ipv4.is_empty()))
    }
}

pub fn default_routes() -> DefaultRoutes {
    #[cfg(windows)]
    {
        use windows_sys::Win32::NetworkManagement::IpHelper::GetBestInterfaceEx;
        use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6, SOCKADDR, SOCKADDR_IN, SOCKADDR_IN6};
        // Well-known public resolvers' addresses, only as destinations for
        // the routing question; nothing is sent to them.
        let best = |addr: *const SOCKADDR| {
            let mut index = 0u32;
            // SAFETY: `addr` points at a fully initialised SOCKADDR_IN or
            // SOCKADDR_IN6 that outlives the call; `index` is an out-param.
            let rc = unsafe { GetBestInterfaceEx(addr, &mut index) };
            (rc == 0 && index != 0).then_some(index)
        };
        // SAFETY: plain-old-data socket address structs, zero is valid.
        let mut v4: SOCKADDR_IN = unsafe { std::mem::zeroed() };
        v4.sin_family = AF_INET;
        v4.sin_addr.S_un.S_addr = u32::from_ne_bytes([1, 1, 1, 1]);
        let mut v6: SOCKADDR_IN6 = unsafe { std::mem::zeroed() };
        v6.sin6_family = AF_INET6;
        v6.sin6_addr.u.Byte = "2606:4700:4700::1111".parse::<Ipv6Addr>().expect("a valid address").octets();
        DefaultRoutes {
            v4: best(&v4 as *const SOCKADDR_IN as *const SOCKADDR),
            v6: best(&v6 as *const SOCKADDR_IN6 as *const SOCKADDR),
        }
    }
    // Linux: the kernel's own answer, with every table and rule it has.
    #[cfg(target_os = "linux")]
    {
        linux_impl::default_routes()
    }
    #[cfg(target_os = "android")]
    {
        crate::android::default_routes()
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
    {
        DefaultRoutes::default()
    }
}

/// Caching front end over [`enumerate`] with change detection.
///
/// The adapter list goes stale constantly in real use (Wi-Fi drops, a phone is
/// tethered, a VPN comes up). Workers must not act on a minutes-old list, but
/// re-enumerating per connection is wasteful, so this refreshes on a TTL and
/// reports whether the usable set actually changed.
pub struct InterfaceManager {
    snapshot: parking_lot_shim::RwLock<InterfaceSnapshot>,
    ttl: std::time::Duration,
}

/// Tiny shim so the core does not take a `parking_lot` dependency for one lock.
mod parking_lot_shim {
    pub use std::sync::RwLock;
}

impl InterfaceManager {
    pub fn new(ttl: std::time::Duration) -> crate::Result<Self> {
        let interfaces = enumerate()?;
        Ok(Self {
            snapshot: std::sync::RwLock::new(InterfaceSnapshot {
                interfaces,
                taken_at: std::time::Instant::now(),
            }),
            ttl,
        })
    }

    /// Current snapshot, refreshing first if it is older than the TTL.
    pub fn snapshot(&self) -> InterfaceSnapshot {
        // Android says when a network changes, and its list is already in memory. An old list kept here would be read
        // at exactly the moment it became wrong.
        if !cfg!(target_os = "android") {
            let guard = self.snapshot.read().expect("interface lock poisoned");
            if guard.taken_at.elapsed() < self.ttl {
                return guard.clone();
            }
        }
        self.refresh()
    }

    /// Force a re-enumeration.
    ///
    /// On failure the previous snapshot is kept — a transient OS error must not
    /// make every adapter vanish and abort in-flight downloads.
    pub fn refresh(&self) -> InterfaceSnapshot {
        match enumerate() {
            Ok(interfaces) => {
                let snap = InterfaceSnapshot {
                    interfaces,
                    taken_at: std::time::Instant::now(),
                };
                *self.snapshot.write().expect("interface lock poisoned") = snap.clone();
                snap
            }
            Err(e) => {
                tracing::warn!(error = %e, "interface enumeration failed; keeping previous snapshot");
                self.snapshot.read().expect("interface lock poisoned").clone()
            }
        }
    }
}

#[cfg(test)]
mod route_tests {
    #[test]
    #[cfg(windows)]
    fn the_default_route_is_a_listed_adapter_when_there_is_one() {
        let routes = super::default_routes();
        let listed = super::enumerate().unwrap();
        if let Some(v4) = routes.v4 {
            assert!(listed.iter().any(|i| i.id.if_index == v4), "route if#{v4} is not an adapter Windows lists");
        }
        if let Some(v6) = routes.v6 {
            assert!(listed.iter().any(|i| i.ipv6_if_index == v6), "IPv6 route if#{v6} is not an adapter Windows lists");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(addr: &str, state: AddressState, temporary: bool) -> Ipv6Candidate {
        Ipv6Candidate { addr: addr.parse().unwrap(), state, temporary }
    }

    #[test]
    fn ipv6_sources_are_ordered_and_unusable_ones_dropped() {
        use AddressState::*;
        let set = [
            cand("2001:db8::dead", Tentative, false),
            cand("2001:db8::aaaa", Deprecated, true),
            cand("fd00::1", Preferred, false),
            cand("2001:db8::1", Preferred, false),
            cand("2001:db8::7e3", Preferred, true),
            cand("2001:db8::bad", Duplicate, false),
            cand("2001:db8::1", Preferred, false),
        ];
        let got: Vec<String> = ipv6_sources(&set, true).iter().map(|a| a.to_string()).collect();
        assert_eq!(got, ["2001:db8::7e3", "2001:db8::1", "fd00::1", "2001:db8::aaaa"]);
        assert!(ipv6_sources(&set, false).is_empty(), "no IPv6 gateway: no IPv6 source");
        assert!(ipv6_sources(&[cand("2001:db8::9", Tentative, false)], true).is_empty());
    }

    #[test]
    fn the_source_matches_the_destinations_kind() {
        let mut i = NetInterface {
            id: InterfaceId::new(7),
            ipv6_if_index: 7,
            name: "Ethernet".into(),
            description: "test".into(),
            kind: InterfaceKind::Ethernet,
            oper_state: OperState::Up,
            ipv4: vec![],
            ipv6: vec!["fd12:3456::5".parse().unwrap(), "2001:db8::5".parse().unwrap()],
            has_gateway: true,
            link_speed_bps: None,
            mtu: None,
            metered_hint: MeteredHint::Unmetered,
        };
        let global: IpAddr = "2606:4700:4700::1111".parse().unwrap();
        let site: IpAddr = "fd12:3456::99".parse().unwrap();
        assert_eq!(i.source_for(&global), Some("2001:db8::5".parse().unwrap()), "a global destination from a global address");
        assert_eq!(i.source_for(&site), Some("fd12:3456::5".parse().unwrap()), "a site destination from a site address");
        i.ipv6 = vec!["fd12:3456::5".parse().unwrap()];
        assert_eq!(i.source_for(&global), Some("fd12:3456::5".parse().unwrap()), "the only address there is");
        i.ipv6.clear();
        assert_eq!(i.source_for(&global), None);
    }

    fn iface(kind: InterfaceKind, up: bool, gw: bool, v4: &[&str]) -> NetInterface {
        NetInterface {
            id: InterfaceId::new(1),
            ipv6_if_index: 1,
            name: "test".into(),
            description: "test".into(),
            kind,
            oper_state: if up { OperState::Up } else { OperState::Down },
            ipv4: v4.iter().map(|s| s.parse().unwrap()).collect(),
            ipv6: vec![],
            has_gateway: gw,
            link_speed_bps: None,
            mtu: None,
            metered_hint: MeteredHint::Unknown,
        }
    }

    #[test]
    fn down_adapter_is_not_usable() {
        assert!(!iface(InterfaceKind::Ethernet, false, true, &["192.168.0.5"]).is_usable());
    }

    #[test]
    fn gatewayless_adapter_is_not_usable() {
        // This is the disconnected-Wi-Fi-with-APIPA case seen in the wild.
        assert!(!iface(InterfaceKind::WiFi, true, false, &["169.254.1.1"]).is_usable());
    }

    #[test]
    fn addressless_adapter_is_not_usable() {
        assert!(!iface(InterfaceKind::Ethernet, true, true, &[]).is_usable());
    }

    #[test]
    fn loopback_is_never_usable() {
        assert!(!iface(InterfaceKind::Loopback, true, true, &["127.0.0.1"]).is_usable());
    }

    #[test]
    fn healthy_ethernet_is_usable_and_default_eligible() {
        let i = iface(InterfaceKind::Ethernet, true, true, &["192.168.0.28"]);
        assert!(i.is_usable());
        assert!(i.eligible_by_default());
    }

    #[test]
    fn vpn_is_usable_but_not_default_eligible() {
        // Usable if the user picks it, but bonding a VPN with its own underlying
        // NIC would double-count one physical pipe.
        let i = iface(InterfaceKind::Vpn, true, true, &["10.8.0.2"]);
        assert!(i.is_usable());
        assert!(!i.eligible_by_default());
    }

    /// A connected, routed adapter as Windows would list it, with its
    /// interface-table row remembered (`traits`, when there is one). Indexes
    /// from 4_000_000 are no real adapter's.
    fn listed(index: u32, if_type: u32, desc: &str, name: &str, ras: Option<&str>, traits: Option<(u32, bool, bool)>) -> NetInterface {
        let kind = classify::with_ras(classify::classify(if_type, desc, name), if_type, ras);
        if let Some((physical_medium, hardware, connector_present)) = traits {
            remember_traits([(index, desc.to_string(), AdapterTraits { if_type, physical_medium, hardware, connector_present })]);
        }
        NetInterface { id: InterfaceId::new(index), name: name.into(), description: desc.into(), kind, ..iface(kind, true, true, &["192.168.50.2"]) }
    }

    #[test]
    fn multiwan_offers_real_links_and_the_default_set_takes_nothing_else() {
        // (ifType, description, friendly name, RAS device type, (NDIS physical
        // medium, HardwareInterface, ConnectorPresent)) as Windows reports them.
        let real = [
            (71, "Intel(R) Wi-Fi 6 AX201 160MHz", "Wi-Fi", None, (9, true, true)),
            (6, "Realtek PCIe GbE Family Controller", "Ethernet", None, (14, true, true)),
            (6, "ASIX AX88179 USB 3.0 to Gigabit Ethernet Adapter", "Ethernet 2", None, (14, true, true)),
            (6, "Realtek USB GbE Family Controller", "Ethernet 3", None, (14, true, true)),
            (6, "Remote NDIS based Internet Sharing Device", "Ethernet 4", None, (0, true, true)),
            (6, "Apple Mobile Device Ethernet", "Ethernet 5", None, (0, true, true)),
            (243, "Qualcomm Snapdragon X55 5G", "Cellular", None, (8, true, true)),
            (23, "Broadband Connection", "Broadband Connection", Some("PPPoE"), (0, false, false)),
        ];
        // VPN tunnels: listed under their own heading, chosen by hand only
        // (never bonded by default: each runs over another link).
        let vpns = [
            (53, "WireGuard Tunnel", "wg0", None, (0, false, false)),
            (6, "TAP-Windows Adapter V9", "Ethernet 7", None, (0, false, false)),
            (6, "Cisco AnyConnect Secure Mobility Client Virtual Miniport Adapter for Windows x64", "Ethernet 9", None, (14, false, false)),
            (23, "Office", "Office", Some("vpn"), (0, false, false)),
        ];
        let not_links = [
            (6, "Bluetooth Device (Personal Area Network)", "Bluetooth Network Connection", None, (10, false, false)),
            (71, "Microsoft Wi-Fi Direct Virtual Adapter", "Local Area Connection* 1", None, (9, false, false)),
            (71, "Microsoft Hosted Network Virtual Adapter", "Local Area Connection* 12", None, (9, false, false)),
            (6, "Hyper-V Virtual Ethernet Adapter", "vEthernet (Default Switch)", None, (14, false, false)),
            (6, "VMware Virtual Ethernet Adapter for VMnet8", "VMware Network Adapter VMnet8", None, (14, false, false)),
            (6, "VirtualBox Host-Only Ethernet Adapter", "Ethernet 6", None, (14, false, false)),
            (131, "Teredo Tunneling Pseudo-Interface", "Teredo Tunneling Pseudo-Interface", None, (0, false, false)),
            (24, "Software Loopback Interface 1", "Loopback Pseudo-Interface 1", None, (0, false, false)),
            // A virtual adapter no description marker knows: the table's word decides.
            (6, "Microsoft Kernel Debug Network Adapter", "Ethernet (Kernel Debugger)", None, (14, false, false)),
            // A Bluetooth adapter the table names by its medium alone.
            (6, "Generic PAN Device", "Ethernet 8", None, (10, true, true)),
        ];
        for (n, (t, desc, name, ras, tr)) in real.into_iter().enumerate() {
            let i = listed(4_000_000 + n as u32, t, desc, name, ras, Some(tr));
            assert!(i.multiwan_eligible(), "{desc} must be offered");
            assert!(i.eligible_by_default(), "{desc} must be in the default set");
        }
        for (n, (t, desc, name, ras, tr)) in vpns.into_iter().enumerate() {
            let i = listed(4_000_050 + n as u32, t, desc, name, ras, Some(tr));
            assert_eq!(i.kind, InterfaceKind::Vpn, "{desc} is a VPN");
            assert!(i.is_usable(), "{desc}: the engine's to use when chosen");
            assert!(!i.multiwan_eligible(), "{desc} is never bonded by default");
            assert!(!i.eligible_by_default(), "{desc} must not be in the default set");
        }
        for (n, (t, desc, name, ras, tr)) in not_links.into_iter().enumerate() {
            let i = listed(4_000_100 + n as u32, t, desc, name, ras, Some(tr));
            assert_ne!(i.kind, InterfaceKind::Vpn, "{desc} is not listed as a VPN");
            assert!(!i.multiwan_eligible(), "{desc} must not be offered");
            assert!(!i.eligible_by_default(), "{desc} must not be in the default set");
            assert!(i.is_usable() || i.kind == InterfaceKind::Loopback, "{desc}: still the engine's to use when chosen");
        }
    }

    #[test]
    fn without_the_interface_table_the_kind_alone_decides() {
        // No row (the table could not be read): an adapter is never dropped
        // only because metadata is missing.
        let wifi_direct = listed(4_000_200, 71, "Microsoft Wi-Fi Direct Virtual Adapter", "Local Area Connection* 1", None, None);
        assert!(wifi_direct.traits().is_none());
        assert!(wifi_direct.multiwan_eligible() && wifi_direct.eligible_by_default());
        let nic = listed(4_000_201, 6, "Realtek PCIe GbE Family Controller", "Ethernet", None, None);
        assert!(nic.multiwan_eligible() && nic.eligible_by_default());
        // A row read for another adapter at the same index is not this one's.
        remember_traits([(4_000_202, "Some Other Adapter".to_string(), AdapterTraits { if_type: 6, physical_medium: 10, hardware: false, connector_present: false })]);
        let renumbered = listed(4_000_202, 6, "Realtek PCIe GbE Family Controller", "Ethernet", None, None);
        assert!(renumbered.traits().is_none() && renumbered.eligible_by_default());
        // Kinds outside Wi-Fi/Ethernet/cellular stay out, as before.
        assert!(!listed(4_000_203, 6, "Hyper-V Virtual Ethernet Adapter", "vEthernet", None, None).eligible_by_default());
    }

    #[test]
    fn source_for_matches_address_family() {
        let i = iface(InterfaceKind::Ethernet, true, true, &["192.168.0.28"]);
        let v4_dest: IpAddr = "1.1.1.1".parse().unwrap();
        let v6_dest: IpAddr = "2606:4700:4700::1111".parse().unwrap();
        assert_eq!(
            i.source_for(&v4_dest),
            Some("192.168.0.28".parse().unwrap())
        );
        // No IPv6 address configured, so no IPv6 source.
        assert_eq!(i.source_for(&v6_dest), None);
    }
}
