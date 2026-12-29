// SPDX-License-Identifier: AGPL-3.0-only
//! Linux adapter enumeration: `getifaddrs` for the adapters and their
//! addresses, `/sys/class/net` for what each device is, and `/proc/net` for
//! the default routes and the state of each IPv6 address. Which way traffic
//! leaves by is asked of the kernel (netlink), see [`default_routes`].
//!
//! Everything read here is the kernel's own word, with no privilege and no
//! other program asked. What only a network service knows is left out: a
//! connection the user marked metered (NetworkManager) and each link's own
//! DNS servers (systemd-resolved).
//!
//! An adapter's kind comes from the device, not from its name alone: a
//! wireless device is Wi-Fi, a WWAN device is cellular, a TUN/TAP, WireGuard
//! or PPP device is a VPN, and an Ethernet-framed device is Ethernet when
//! hardware is behind it (a virtual machine's network card included) or when
//! it is a bridge, bond or VLAN over such hardware: that is the machine's
//! uplink where one is set up. A bridge of containers or virtual machines
//! (`docker0`, `virbr0`) has no hardware under it and is a virtual adapter.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;

use super::classify::{metered_hint, IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211, IF_TYPE_PPP, IF_TYPE_PROP_VIRTUAL, IF_TYPE_SOFTWARE_LOOPBACK, IF_TYPE_TUNNEL, IF_TYPE_WWANPP, NDIS_PHYSICAL_MEDIUM_BLUETOOTH};
use super::{ipv6_sources, AdapterTraits, AddressState, DefaultRoutes, InterfaceId, InterfaceKind, Ipv6Candidate, NetInterface, OperState};
use crate::{Error, Result};

// ARPHRD_* (if_arp.h): the device's link type, `/sys/class/net/<name>/type`.
const ARPHRD_ETHER: u32 = 1;
const ARPHRD_PPP: u32 = 512;
const ARPHRD_TUNNEL: u32 = 768;
const ARPHRD_TUNNEL6: u32 = 769;
const ARPHRD_LOOPBACK: u32 = 772;
const ARPHRD_SIT: u32 = 776;
const ARPHRD_IPGRE: u32 = 778;
const ARPHRD_IP6GRE: u32 = 823;

// IFA_F_* (if_addr.h): an IPv6 address's flags, `/proc/net/if_inet6`.
const IFA_F_TEMPORARY: u32 = 0x01;
const IFA_F_DADFAILED: u32 = 0x08;
const IFA_F_DEPRECATED: u32 = 0x20;
const IFA_F_TENTATIVE: u32 = 0x40;

// RTF_* (route.h).
const RTF_UP: u32 = 0x0001;
const RTF_REJECT: u32 = 0x0200;

/// Where the question which way traffic leaves by points: an ordinary public
/// address per family, of a network files are served from. Nothing is sent
/// to them. Not a public name server's: a VPN set to carry only the name
/// lookups has a route for just that address.
const ASKED_V4: Ipv4Addr = Ipv4Addr::new(151, 101, 0, 1);
const ASKED_V6: Ipv6Addr = Ipv6Addr::new(0x2a04, 0x4e42, 0, 0, 0, 0, 0, 1);

// A netlink message about a route: `struct nlmsghdr`, then `struct rtmsg`,
// then attributes, each a `struct rtattr` and its value.
const NLMSGHDR: usize = 16;
const RTMSG: usize = 12;
const RTATTR: usize = 4;

/// Loopback's index in every network namespace (`LOOPBACK_IFINDEX`).
const LOOPBACK_INDEX: u32 = 1;

/// IANA ifType "other".
const IF_TYPE_OTHER: u32 = 1;

/// What `/sys/class/net/<name>` says about a device.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Facts {
    pub arp_type: u32,
    /// `operstate`: "up", "down", "unknown", "dormant", ...
    pub operstate: String,
    /// `DEVTYPE` of `uevent`: "wlan", "wwan", "bridge", "wireguard", ...
    pub devtype: String,
    /// The driver bound to the device behind it, when there is one.
    pub driver: String,
    /// A device (PCI, USB, virtio, ...) is behind it.
    pub has_device: bool,
    pub wireless: bool,
    /// A TUN/TAP device.
    pub tun: bool,
    /// The device behind it is on USB.
    pub usb: bool,
    /// A bridge, bond or VLAN with a hardware device under it.
    pub physical_lower: bool,
    pub speed_mbps: Option<u64>,
    pub mtu: Option<u32>,
}

fn read_trimmed(path: &Path) -> Option<String> {
    std::fs::read_to_string(path).ok().map(|s| s.trim().to_string())
}

fn read_facts(sys: &Path, name: &str) -> Facts {
    let dir = sys.join(name);
    let device = dir.join("device");
    let has_device = device.exists();
    let devtype = read_trimmed(&dir.join("uevent"))
        .and_then(|u| u.lines().find_map(|l| l.strip_prefix("DEVTYPE=").map(str::to_string)))
        .unwrap_or_default();
    let driver = std::fs::read_link(device.join("driver")).ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())).unwrap_or_default();
    let usb = std::fs::canonicalize(&device).is_ok_and(|p| p.components().any(|c| c.as_os_str().to_string_lossy().starts_with("usb")));
    // `lower_<name>` links name the devices a bridge, bond or VLAN sits on.
    let physical_lower = std::fs::read_dir(&dir).is_ok_and(|entries| {
        entries.flatten().any(|e| e.file_name().to_string_lossy().strip_prefix("lower_").is_some_and(|lower| sys.join(lower).join("device").exists()))
    });
    Facts {
        arp_type: read_trimmed(&dir.join("type")).and_then(|t| t.parse().ok()).unwrap_or(0),
        operstate: read_trimmed(&dir.join("operstate")).unwrap_or_default(),
        devtype,
        driver,
        has_device,
        wireless: dir.join("wireless").exists() || dir.join("phy80211").exists(),
        tun: dir.join("tun_flags").exists(),
        usb,
        physical_lower,
        // "-1", or an error, where the driver has no speed (Wi-Fi, virtual).
        speed_mbps: read_trimmed(&dir.join("speed")).and_then(|s| s.parse::<i64>().ok()).filter(|s| *s > 0).map(|s| s as u64),
        mtu: read_trimmed(&dir.join("mtu")).and_then(|m| m.parse().ok()),
    }
}

/// Names VPN clients give their devices, for the few that are neither a TUN
/// device nor WireGuard (or whose device type cannot be read).
const VPN_NAME_PREFIXES: &[&str] = &["wg", "tun", "tap", "ppp", "tailscale", "zt", "nordlynx", "proton", "mullvad", "vpn", "ipsec", "gpd", "cscotun"];

/// Drivers of cellular modems that present a network device of their own.
const WWAN_DRIVERS: &[&str] = &["cdc_mbim", "qmi_wwan", "huawei_cdc_ncm", "sierra_net", "hso", "mhi_net", "iosm", "t7xx"];

/// Drivers of a phone sharing its connection over USB.
const TETHER_DRIVERS: &[&str] = &["rndis_host", "ipheth"];

/// The kind of a device, its IANA ifType (as the rest of the engine names
/// link types) and its physical medium (Bluetooth, or 0).
pub(super) fn kind_of(name: &str, f: &Facts) -> (InterfaceKind, u32, u32) {
    let lower = name.to_ascii_lowercase();
    if f.arp_type == ARPHRD_LOOPBACK {
        return (InterfaceKind::Loopback, IF_TYPE_SOFTWARE_LOOPBACK, 0);
    }
    // A VPN first: it can be Ethernet-framed (TAP), PPP or have no link
    // layer at all, and must never be taken for a link of its own.
    if f.arp_type == ARPHRD_PPP {
        return (InterfaceKind::Vpn, IF_TYPE_PPP, 0);
    }
    if f.devtype == "wireguard" || f.tun || VPN_NAME_PREFIXES.iter().any(|p| lower.starts_with(p)) {
        return (InterfaceKind::Vpn, IF_TYPE_PROP_VIRTUAL, 0);
    }
    if matches!(f.arp_type, ARPHRD_TUNNEL | ARPHRD_TUNNEL6 | ARPHRD_SIT | ARPHRD_IPGRE | ARPHRD_IP6GRE) {
        return (InterfaceKind::Tunnel, IF_TYPE_TUNNEL, 0);
    }
    if f.devtype == "bluetooth" || lower.starts_with("bnep") {
        return (InterfaceKind::Virtual, IF_TYPE_ETHERNET_CSMACD, NDIS_PHYSICAL_MEDIUM_BLUETOOTH);
    }
    if f.devtype == "wwan" || lower.starts_with("wwan") || WWAN_DRIVERS.contains(&f.driver.as_str()) {
        return (InterfaceKind::Mobile, IF_TYPE_WWANPP, 0);
    }
    if f.wireless || f.devtype == "wlan" {
        return if f.has_device { (InterfaceKind::WiFi, IF_TYPE_IEEE80211, 0) } else { (InterfaceKind::Virtual, IF_TYPE_PROP_VIRTUAL, 0) };
    }
    if f.arp_type == ARPHRD_ETHER {
        return if f.has_device || f.physical_lower { (InterfaceKind::Ethernet, IF_TYPE_ETHERNET_CSMACD, 0) } else { (InterfaceKind::Virtual, IF_TYPE_PROP_VIRTUAL, 0) };
    }
    (InterfaceKind::Other, IF_TYPE_OTHER, 0)
}

/// A line for the adapter list: what the device is, and its driver. Linux
/// has no hardware description to give without a hardware database.
pub(super) fn describe(kind: InterfaceKind, medium: u32, f: &Facts) -> String {
    let what = match kind {
        _ if medium == NDIS_PHYSICAL_MEDIUM_BLUETOOTH => "Bluetooth network",
        InterfaceKind::Ethernet if TETHER_DRIVERS.contains(&f.driver.as_str()) => "USB tethering",
        InterfaceKind::Ethernet if f.usb => "USB Ethernet",
        InterfaceKind::Ethernet => "Ethernet",
        InterfaceKind::WiFi => "Wi-Fi",
        InterfaceKind::Mobile => "Mobile broadband",
        InterfaceKind::Vpn => "VPN",
        InterfaceKind::Virtual => "Virtual adapter",
        InterfaceKind::Tunnel => "Tunnel",
        InterfaceKind::Loopback => "Loopback",
        InterfaceKind::Other => "Network adapter",
    };
    let detail = if !f.driver.is_empty() { f.driver.as_str() } else { f.devtype.as_str() };
    if detail.is_empty() {
        what.to_string()
    } else {
        format!("{what} ({detail})")
    }
}

/// `operstate`, with the interface flags for a device whose driver does not
/// say (a TUN device and loopback are "unknown" while they carry traffic).
pub(super) fn oper_state(operstate: &str, up_and_running: bool) -> OperState {
    match operstate {
        "up" => OperState::Up,
        "down" => OperState::Down,
        "dormant" => OperState::Dormant,
        "lowerlayerdown" => OperState::LowerLayerDown,
        "notpresent" => OperState::NotPresent,
        "testing" => OperState::Testing,
        _ if up_and_running => OperState::Up,
        _ => OperState::Unknown,
    }
}

/// The question "which way would you send to `to`?" (`RTM_GETROUTE`), as the
/// kernel reads it.
pub(super) fn route_question(to: IpAddr) -> Vec<u8> {
    let (family, address) = match to {
        IpAddr::V4(a) => (libc::AF_INET as u8, a.octets().to_vec()),
        IpAddr::V6(a) => (libc::AF_INET6 as u8, a.octets().to_vec()),
    };
    let mut m = Vec::with_capacity(NLMSGHDR + RTMSG + RTATTR + address.len());
    m.extend_from_slice(&((NLMSGHDR + RTMSG + RTATTR + address.len()) as u32).to_ne_bytes());
    m.extend_from_slice(&libc::RTM_GETROUTE.to_ne_bytes());
    m.extend_from_slice(&(libc::NLM_F_REQUEST as u16).to_ne_bytes());
    m.extend_from_slice(&1u32.to_ne_bytes()); // sequence number
    m.extend_from_slice(&0u32.to_ne_bytes()); // from this socket, to the kernel
    // family, bits of the destination, bits of the source, TOS, table,
    // protocol, scope, type; then the flags. No source, no mark, no adapter:
    // as a socket that is bound to nothing is routed.
    m.extend_from_slice(&[family, (address.len() * 8) as u8, 0, 0, 0, 0, 0, 0]);
    m.extend_from_slice(&0u32.to_ne_bytes());
    m.extend_from_slice(&((RTATTR + address.len()) as u16).to_ne_bytes());
    m.extend_from_slice(&libc::RTA_DST.to_ne_bytes());
    m.extend_from_slice(&address);
    m
}

/// The adapter the kernel's answer names. `None` for anything that is not a
/// way out: an error (no route), a route that refuses ("unreachable",
/// "prohibit", "blackhole"), this computer itself.
pub(super) fn route_answer(m: &[u8]) -> Option<u32> {
    let two = |at: usize| m.get(at..at + 2).map(|b| u16::from_ne_bytes([b[0], b[1]]));
    let four = |at: usize| m.get(at..at + 4).map(|b| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]));
    if two(4)? != libc::RTM_NEWROUTE || *m.get(NLMSGHDR + 7)? != libc::RTN_UNICAST {
        return None;
    }
    let mut at = NLMSGHDR + RTMSG;
    loop {
        let len = usize::from(two(at)?);
        if len < RTATTR {
            return None;
        }
        if two(at + 2)? == libc::RTA_OIF {
            return four(at + RTATTR).filter(|index| *index > LOOPBACK_INDEX);
        }
        at += len.next_multiple_of(4);
    }
}

/// Ask the kernel which adapter it would send to `to` by: with every routing
/// table and rule there is, as it routes a socket of this user's. It reads
/// its tables and answers; nothing leaves the computer, and nothing waits.
fn ask_kernel(to: IpAddr) -> Option<u32> {
    route_answer(&kernel_says(to)?)
}

/// The kernel's own message in answer to [`route_question`]: a route, or an
/// error (no route is one). `None` when it could not be asked.
fn kernel_says(to: IpAddr) -> Option<Vec<u8>> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    let question = route_question(to);
    let mut answer = [0u8; 4096];
    // SAFETY: a new socket of our own.
    let fd = unsafe { libc::socket(libc::AF_NETLINK, libc::SOCK_RAW | libc::SOCK_CLOEXEC, libc::NETLINK_ROUTE) };
    if fd < 0 {
        tracing::debug!(error = %std::io::Error::last_os_error(), "no socket to ask the kernel for its route");
        return None;
    }
    // SAFETY: the descriptor just made, owned by nothing else.
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: a buffer of ours and its length.
    let mut got = unsafe { libc::send(socket.as_raw_fd(), question.as_ptr().cast(), question.len(), 0) };
    if got >= 0 {
        // The kernel answers before `send` returns.
        // SAFETY: a buffer of ours and its length.
        got = unsafe { libc::recv(socket.as_raw_fd(), answer.as_mut_ptr().cast(), answer.len(), libc::MSG_DONTWAIT) };
    }
    if got < 0 {
        tracing::debug!(error = %std::io::Error::last_os_error(), "the kernel did not say which way it routes");
        return None;
    }
    Some(answer[..got as usize].to_vec())
}

/// The devices with an IPv4 default route, each with its lowest metric
/// (`/proc/net/route`: Iface Destination Gateway Flags RefCnt Use Metric Mask ...).
pub(super) fn v4_default_routes(table: &str) -> HashMap<String, u32> {
    let mut out: HashMap<String, u32> = HashMap::new();
    for line in table.lines().skip(1) {
        let c: Vec<&str> = line.split_whitespace().collect();
        if c.len() < 8 || c[1] != "00000000" || c[7] != "00000000" {
            continue;
        }
        let flags = u32::from_str_radix(c[3], 16).unwrap_or(0);
        if flags & RTF_UP == 0 || flags & RTF_REJECT != 0 {
            continue;
        }
        let metric = c[6].parse().unwrap_or(u32::MAX);
        out.entry(c[0].to_string()).and_modify(|m| *m = (*m).min(metric)).or_insert(metric);
    }
    out
}

/// The devices with an IPv6 default route, each with its lowest metric
/// (`/proc/net/ipv6_route`: dest plen src plen nexthop metric refcnt use flags iface).
pub(super) fn v6_default_routes(table: &str) -> HashMap<String, u32> {
    let mut out: HashMap<String, u32> = HashMap::new();
    for line in table.lines() {
        let c: Vec<&str> = line.split_whitespace().collect();
        if c.len() < 10 || c[1] != "00" || c[0].bytes().any(|b| b != b'0') {
            continue;
        }
        let flags = u32::from_str_radix(c[8], 16).unwrap_or(0);
        // The kernel's own "unreachable" default sits on `lo` with RTF_REJECT.
        if flags & RTF_UP == 0 || flags & RTF_REJECT != 0 || c[9] == "lo" {
            continue;
        }
        let metric = u32::from_str_radix(c[5], 16).unwrap_or(u32::MAX);
        out.entry(c[9].to_string()).and_modify(|m| *m = (*m).min(metric)).or_insert(metric);
    }
    out
}

/// Each IPv6 address's state (`/proc/net/if_inet6`: address index plen scope flags name).
pub(super) fn v6_states(table: &str) -> HashMap<(String, Ipv6Addr), (AddressState, bool)> {
    let mut out = HashMap::new();
    for line in table.lines() {
        let c: Vec<&str> = line.split_whitespace().collect();
        if c.len() < 6 || c[0].len() != 32 {
            continue;
        }
        let Ok(bits) = u128::from_str_radix(c[0], 16) else { continue };
        let flags = u32::from_str_radix(c[4], 16).unwrap_or(0);
        let state = if flags & IFA_F_DADFAILED != 0 {
            AddressState::Duplicate
        } else if flags & IFA_F_TENTATIVE != 0 {
            AddressState::Tentative
        } else if flags & IFA_F_DEPRECATED != 0 {
            AddressState::Deprecated
        } else {
            AddressState::Preferred
        };
        out.insert((c[5].to_string(), Ipv6Addr::from(bits)), (state, flags & IFA_F_TEMPORARY != 0));
    }
    out
}

/// The name servers of a `resolv.conf`, in its order.
pub(super) fn nameservers(conf: &str) -> Vec<IpAddr> {
    conf.lines()
        .filter_map(|l| l.trim().strip_prefix("nameserver"))
        .filter_map(|rest| rest.split_whitespace().next())
        .filter_map(|a| a.parse::<IpAddr>().ok())
        .collect()
}

/// One adapter as `getifaddrs` lists it: its flags and its addresses.
#[derive(Default)]
struct Raw {
    flags: u32,
    v4: Vec<Ipv4Addr>,
    v6: Vec<Ipv6Addr>,
}

/// Every adapter and its addresses, in the kernel's order.
fn addresses() -> Result<Vec<(String, Raw)>> {
    let mut head: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: an out-parameter; on success the list is ours to free.
    if unsafe { libc::getifaddrs(&mut head) } != 0 {
        return Err(Error::Other(format!("getifaddrs failed: {}", std::io::Error::last_os_error())));
    }
    let mut out: Vec<(String, Raw)> = Vec::new();
    let mut cur = head;
    // Bounded defensively, as the Windows walk is.
    let mut guard = 0;
    while !cur.is_null() && guard < 16384 {
        guard += 1;
        // SAFETY: a node of the list getifaddrs returned, alive until freeifaddrs.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if ifa.ifa_name.is_null() {
            continue;
        }
        // SAFETY: a NUL-terminated name owned by the list.
        let name = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) }.to_string_lossy().into_owned();
        let at = match out.iter().position(|(n, _)| *n == name) {
            Some(i) => i,
            None => {
                out.push((name, Raw::default()));
                out.len() - 1
            }
        };
        let raw = &mut out[at].1;
        raw.flags |= ifa.ifa_flags;
        if ifa.ifa_addr.is_null() {
            continue;
        }
        // SAFETY: `ifa_addr` points at a socket address of the family its
        // first field names, alive with the list.
        unsafe {
            match i32::from((*ifa.ifa_addr).sa_family) {
                libc::AF_INET => {
                    let a = &*(ifa.ifa_addr as *const libc::sockaddr_in);
                    raw.v4.push(Ipv4Addr::from(u32::from_be(a.sin_addr.s_addr)));
                }
                libc::AF_INET6 => {
                    let a = &*(ifa.ifa_addr as *const libc::sockaddr_in6);
                    raw.v6.push(Ipv6Addr::from(a.sin6_addr.s6_addr));
                }
                _ => {}
            }
        }
    }
    // SAFETY: the list getifaddrs allocated, freed once.
    unsafe { libc::freeifaddrs(head) };
    Ok(out)
}

fn index_of(name: &str) -> u32 {
    let Ok(c) = std::ffi::CString::new(name) else { return 0 };
    // SAFETY: a NUL-terminated name; 0 is the answer for none.
    unsafe { libc::if_nametoindex(c.as_ptr()) }
}

fn is_v6_link_local(a: &Ipv6Addr) -> bool {
    (a.segments()[0] & 0xffc0) == 0xfe80
}

fn is_running(raw: &Raw) -> bool {
    raw.flags & (libc::IFF_UP as u32) != 0 && raw.flags & (libc::IFF_RUNNING as u32) != 0
}

pub fn enumerate() -> Result<Vec<NetInterface>> {
    let sys = Path::new("/sys/class/net");
    let v4_routes = v4_default_routes(&std::fs::read_to_string("/proc/net/route").unwrap_or_default());
    let v6_routes = v6_default_routes(&std::fs::read_to_string("/proc/net/ipv6_route").unwrap_or_default());
    // The table names each card with a way out of its own, a second one too.
    // It does not name most VPNs, whose routes are elsewhere or are not
    // called "default": the one traffic leaves by now has a way out.
    let (v4_out, v6_out) = (ask_kernel(ASKED_V4.into()), ask_kernel(ASKED_V6.into()));
    let states = v6_states(&std::fs::read_to_string("/proc/net/if_inet6").unwrap_or_default());
    let mut out = Vec::new();
    let mut rows = Vec::new();
    for (name, raw) in addresses()? {
        let index = index_of(&name);
        if index == 0 {
            continue; // gone since it was listed
        }
        let facts = read_facts(sys, &name);
        let (kind, if_type, medium) = kind_of(&name, &facts);
        let description = describe(kind, medium, &facts);
        let running = is_running(&raw);
        let candidates: Vec<Ipv6Candidate> = raw
            .v6
            .iter()
            .filter(|a| !is_v6_link_local(a))
            .map(|a| {
                let (state, temporary) = states.get(&(name.clone(), *a)).copied().unwrap_or((AddressState::Preferred, false));
                Ipv6Candidate { addr: *a, state, temporary }
            })
            .collect();
        let has_v4_gateway = v4_routes.contains_key(&name) || v4_out == Some(index);
        let has_v6_gateway = v6_routes.contains_key(&name) || v6_out == Some(index);
        rows.push((index, description.clone(), AdapterTraits { if_type, physical_medium: medium, hardware: facts.has_device || facts.physical_lower, connector_present: facts.has_device }));
        out.push(NetInterface {
            id: InterfaceId::new(index),
            // One index space on Linux.
            ipv6_if_index: index,
            metered_hint: metered_hint(kind, &description),
            name,
            description,
            kind,
            oper_state: oper_state(&facts.operstate, running),
            ipv4: raw.v4.iter().copied().filter(|a| !a.is_link_local()).collect(),
            ipv6: ipv6_sources(&candidates, has_v6_gateway),
            has_gateway: has_v4_gateway || has_v6_gateway,
            link_speed_bps: facts.speed_mbps.map(|m| m.saturating_mul(1_000_000)),
            mtu: facts.mtu,
        });
    }
    super::remember_traits(rows);
    Ok(out)
}

/// The name servers the system is set to ask, without the local stub
/// (`127.0.0.53`): what a lookup falls back to when the system resolver
/// fails. systemd-resolved keeps the real ones in its own file. They are the
/// system's, not `if_index`'s alone: each link's own belong to the network
/// service.
pub fn dns_servers(_if_index: u32) -> Vec<IpAddr> {
    let mut seen = HashSet::new();
    ["/run/systemd/resolve/resolv.conf", "/etc/resolv.conf"]
        .iter()
        .filter_map(|p| std::fs::read_to_string(p).ok())
        .flat_map(|conf| nameservers(&conf))
        .filter(|a| !a.is_loopback() && seen.insert(*a))
        .collect()
}

/// The adapter traffic to the Internet leaves by now, per family, in the
/// kernel's own words (A-01). The main table's default row does not say: a
/// VPN usually leaves that row alone and puts its route in a table of its
/// own (`wg-quick`), or two halves of the Internet beside it (OpenVPN's
/// `def1`), or many smaller routes. Taken for the way out, the row sent
/// downloads by the network card, outside the VPN.
///
/// When the kernel names no way out over IPv4, a tunnel may be it all the
/// same ([`instead_of_an_answer`]): what cannot be answered is never taken
/// for "no VPN" where a card could be used, and a download fails rather than
/// leaving by the card. For IPv6 nothing is taken in place of an answer:
/// most computers have no way out over it.
pub fn default_routes() -> DefaultRoutes {
    let v6 = ask_kernel(ASKED_V6.into());
    DefaultRoutes { v4: ask_kernel(ASKED_V4.into()).or_else(|| tunnel_instead(v6)), v6 }
}

/// The tunnel taken for the way out when the kernel names none over IPv4,
/// `v6` being the one it names over IPv6. Said in the log once, not every
/// time it is asked.
fn tunnel_instead(v6: Option<u32>) -> Option<u32> {
    static SAID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let sys = Path::new("/sys/class/net");
    // The rows a card is found by (`enumerate`).
    let by_card = !v4_default_routes(&std::fs::read_to_string("/proc/net/route").unwrap_or_default()).is_empty();
    let (names, up): (Vec<String>, Vec<(u32, InterfaceKind, bool)>) = addresses()
        .ok()?
        .into_iter()
        .filter(|(_, raw)| is_running(raw))
        .map(|(name, raw)| {
            let device = (index_of(&name), kind_of(&name, &read_facts(sys, &name)).0, raw.v4.iter().any(|a| !a.is_link_local() && !a.is_loopback()));
            (name, device)
        })
        .unzip();
    let index = instead_of_an_answer(v6, by_card, &up);
    if SAID.swap(index.unwrap_or(0), std::sync::atomic::Ordering::Relaxed) != index.unwrap_or(0) {
        if let Some((name, (_, kind, _))) = names.iter().zip(&up).find(|(_, (i, _, _))| Some(*i) == index) {
            tracing::warn!(adapter = %name, kind = kind.as_str(), "the kernel names no way out over IPv4; the tunnel is taken for it, never a network card");
        }
    }
    index
}

/// Which of the adapters that are `up` (each with its kind, and whether it
/// has an IPv4 address) is the way out, when the kernel names none over IPv4:
///
/// * the tunnel it names over IPv6 (`v6`): a VPN that carries IPv6 only, on a
///   network without IPv4. A card named there is no answer for IPv4: a VPN
///   may have closed that, with the card's own route still in the table;
/// * else a tunnel with an IPv4 address, but only while a card has a default
///   route of its own (`by_card`), so that one could be taken instead.
///   Without such a route nothing leaves by a card over IPv4, and a tunnel
///   that is up carries something else (Tailscale, one office's network):
///   taken for the way out, it made downloads fail on a network that was only
///   away, or that has IPv6 only.
pub(super) fn instead_of_an_answer(v6: Option<u32>, by_card: bool, up: &[(u32, InterfaceKind, bool)]) -> Option<u32> {
    first_tunnel(up.iter().filter(|(index, _, _)| Some(*index) == v6).map(|(index, kind, _)| (*index, *kind)))
        .or_else(|| first_tunnel(up.iter().filter(|(_, _, ipv4)| by_card && *ipv4).map(|(index, kind, _)| (*index, *kind))))
}

/// The first tunnel of these. A device of a kind that is not known may be
/// one; a virtual adapter (containers, virtual machines) is not.
pub(super) fn first_tunnel(up: impl Iterator<Item = (u32, InterfaceKind)>) -> Option<u32> {
    up.filter(|(index, kind)| *index != 0 && matches!(kind, InterfaceKind::Vpn | InterfaceKind::Tunnel | InterfaceKind::Other)).map(|(index, _)| index).min()
}

/// Whether any adapter but loopback is up with an address: with none,
/// nothing downloaded can succeed.
pub fn network_available() -> bool {
    match addresses() {
        Ok(list) => list.iter().any(|(_, raw)| {
            raw.flags & (libc::IFF_LOOPBACK as u32) == 0 && raw.flags & (libc::IFF_UP as u32) != 0 && raw.flags & (libc::IFF_RUNNING as u32) != 0 && (!raw.v4.is_empty() || !raw.v6.is_empty())
        }),
        // Not known is not "none".
        Err(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(arp_type: u32) -> Facts {
        Facts { arp_type, operstate: "up".into(), ..Facts::default() }
    }

    #[test]
    fn a_device_is_named_by_what_it_is() {
        let nic = Facts { has_device: true, driver: "e1000e".into(), ..facts(ARPHRD_ETHER) };
        assert_eq!(kind_of("enp3s0", &nic).0, InterfaceKind::Ethernet);
        assert_eq!(describe(InterfaceKind::Ethernet, 0, &nic), "Ethernet (e1000e)");
        // a virtual machine's network card is its Ethernet
        let virtio = Facts { has_device: true, driver: "virtio_net".into(), ..facts(ARPHRD_ETHER) };
        assert_eq!(kind_of("ens3", &virtio).0, InterfaceKind::Ethernet);
        let wifi = Facts { has_device: true, wireless: true, driver: "iwlwifi".into(), devtype: "wlan".into(), ..facts(ARPHRD_ETHER) };
        assert_eq!(kind_of("wlp2s0", &wifi), (InterfaceKind::WiFi, IF_TYPE_IEEE80211, 0));
        let modem = Facts { has_device: true, usb: true, driver: "cdc_mbim".into(), devtype: "wwan".into(), ..facts(ARPHRD_ETHER) };
        assert_eq!(kind_of("wwan0", &modem).0, InterfaceKind::Mobile);
        assert_eq!(kind_of("lo", &facts(ARPHRD_LOOPBACK)).0, InterfaceKind::Loopback);
        assert_eq!(kind_of("sit0", &facts(ARPHRD_SIT)).0, InterfaceKind::Tunnel);
    }

    #[test]
    fn a_vpn_is_never_a_link_of_its_own() {
        assert_eq!(kind_of("wg0", &Facts { devtype: "wireguard".into(), ..facts(65534) }).0, InterfaceKind::Vpn);
        assert_eq!(kind_of("tun0", &Facts { tun: true, ..facts(65534) }).0, InterfaceKind::Vpn);
        // a TAP device is Ethernet-framed, and still a VPN's (or a virtual machine's)
        assert_eq!(kind_of("vnet3", &Facts { tun: true, ..facts(ARPHRD_ETHER) }).0, InterfaceKind::Vpn);
        assert_eq!(kind_of("ppp0", &facts(ARPHRD_PPP)), (InterfaceKind::Vpn, IF_TYPE_PPP, 0));
        assert_eq!(kind_of("tailscale0", &facts(65534)).0, InterfaceKind::Vpn);
        for name in ["wg0", "tun0", "ppp0", "tailscale0"] {
            let f = Facts { tun: name == "tun0", ..facts(65534) };
            let (kind, if_type, medium) = kind_of(name, &f);
            let traits = AdapterTraits { if_type, physical_medium: medium, hardware: false, connector_present: false };
            assert!(!super::super::is_multiwan_eligible(kind, &describe(kind, medium, &f), name, Some(&traits)), "{name}");
        }
    }

    #[test]
    fn a_bridge_is_the_uplink_only_over_hardware() {
        let uplink = Facts { devtype: "bridge".into(), physical_lower: true, ..facts(ARPHRD_ETHER) };
        let (kind, if_type, medium) = kind_of("br0", &uplink);
        assert_eq!(kind, InterfaceKind::Ethernet);
        let traits = AdapterTraits { if_type, physical_medium: medium, hardware: true, connector_present: false };
        assert!(super::super::is_multiwan_eligible(kind, &describe(kind, medium, &uplink), "br0", Some(&traits)));
        assert_eq!(describe(kind, medium, &uplink), "Ethernet (bridge)");
        // containers' and virtual machines' own bridges, and their ends
        let docker = Facts { devtype: "bridge".into(), ..facts(ARPHRD_ETHER) };
        assert_eq!(kind_of("docker0", &docker).0, InterfaceKind::Virtual);
        assert_eq!(kind_of("veth1a2b3c", &facts(ARPHRD_ETHER)).0, InterfaceKind::Virtual);
    }

    #[test]
    fn bluetooth_and_a_tethered_phone() {
        let pan = Facts { devtype: "bluetooth".into(), ..facts(ARPHRD_ETHER) };
        let (kind, if_type, medium) = kind_of("bnep0", &pan);
        assert_eq!((kind, medium), (InterfaceKind::Virtual, NDIS_PHYSICAL_MEDIUM_BLUETOOTH));
        assert_eq!(describe(kind, medium, &pan), "Bluetooth network (bluetooth)");
        let _ = if_type;
        // a phone sharing its connection over USB is Ethernet, and likely metered
        let phone = Facts { has_device: true, usb: true, driver: "rndis_host".into(), ..facts(ARPHRD_ETHER) };
        let (kind, _, medium) = kind_of("usb0", &phone);
        assert_eq!(kind, InterfaceKind::Ethernet);
        let description = describe(kind, medium, &phone);
        assert_eq!(description, "USB tethering (rndis_host)");
        assert_eq!(metered_hint(kind, &description), super::super::MeteredHint::LikelyMetered);
        let dock = Facts { has_device: true, usb: true, driver: "r8152".into(), ..facts(ARPHRD_ETHER) };
        assert_eq!(describe(InterfaceKind::Ethernet, 0, &dock), "USB Ethernet (r8152)");
        assert_eq!(metered_hint(InterfaceKind::Ethernet, "USB Ethernet (r8152)"), super::super::MeteredHint::Unmetered);
    }

    #[test]
    fn a_driver_that_does_not_say_is_judged_by_its_flags() {
        assert_eq!(oper_state("up", false), OperState::Up);
        assert_eq!(oper_state("down", true), OperState::Down);
        assert_eq!(oper_state("unknown", true), OperState::Up);
        assert_eq!(oper_state("unknown", false), OperState::Unknown);
        assert_eq!(oper_state("lowerlayerdown", true), OperState::LowerLayerDown);
        assert_eq!(oper_state("", true), OperState::Up);
    }

    #[test]
    fn default_routes_are_read_per_family_with_their_metric() {
        let v4 = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
                  enp0s2\t00000000\t0202000A\t0003\t0\t0\t100\t00000000\t0\t0\t0\n\
                  wlp2s0\t00000000\t0101A8C0\t0003\t0\t0\t600\t00000000\t0\t0\t0\n\
                  enp0s2\t00000000\t0202000A\t0003\t0\t0\t20100\t00000000\t0\t0\t0\n\
                  enp0s2\t0002000A\t00000000\t0001\t0\t0\t100\t00FFFFFF\t0\t0\t0\n\
                  wg0\t00000000\t00000000\t0001\t0\t0\t50\t00000080\t0\t0\t0\n\
                  dead0\t00000000\t00000000\t0000\t0\t0\t1\t00000000\t0\t0\t0\n";
        let routes = v4_default_routes(v4);
        assert_eq!(routes.len(), 2, "{routes:?}");
        assert_eq!(routes["enp0s2"], 100);
        assert_eq!(routes["wlp2s0"], 600);
        let v6 = "00000000000000000000000000000000 00 00000000000000000000000000000000 00 fe800000000000000000000000000002 00000064 00000001 00000000 00000003 enp0s2\n\
                  00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 ffffffff 00000001 00000000 00200200 lo\n\
                  fec00000000000000000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000064 00000001 00000000 00000001 enp0s2\n";
        let routes = v6_default_routes(v6);
        assert_eq!(routes.len(), 1, "{routes:?}");
        assert_eq!(routes["enp0s2"], 100);
        assert!(v4_default_routes("").is_empty() && v6_default_routes("garbage here\n").is_empty());
    }

    /// An answer as the kernel writes it: the table, the address asked for,
    /// then the adapter, a source and a metric.
    fn answer(kind: u16, route_type: u8, attributes: &[(u16, &[u8])]) -> Vec<u8> {
        let mut body = vec![libc::AF_INET as u8, 32, 0, 0, 254, 0, 0, route_type, 0, 2, 0, 0];
        for (name, value) in attributes {
            body.extend_from_slice(&((RTATTR + value.len()) as u16).to_ne_bytes());
            body.extend_from_slice(&name.to_ne_bytes());
            body.extend_from_slice(value);
            body.resize(body.len().next_multiple_of(4), 0);
        }
        let mut m = ((NLMSGHDR + body.len()) as u32).to_ne_bytes().to_vec();
        m.extend_from_slice(&kind.to_ne_bytes());
        m.extend_from_slice(&[0, 0, 1, 0, 0, 0, 7, 0, 0, 0]);
        m.extend_from_slice(&body);
        m
    }

    /// A-01: the way out is the adapter the kernel names, wherever the route
    /// that sends traffic there is kept.
    #[test]
    fn the_way_out_is_the_adapter_the_kernel_names() {
        let table = 51820u32.to_ne_bytes();
        let wg = 7u32.to_ne_bytes();
        let full: &[(u16, &[u8])] = &[(libc::RTA_TABLE, &table), (libc::RTA_DST, &[151, 101, 0, 1]), (libc::RTA_OIF, &wg), (libc::RTA_PREFSRC, &[10, 9, 0, 2])];
        assert_eq!(route_answer(&answer(libc::RTM_NEWROUTE, libc::RTN_UNICAST, full)), Some(7));
        // An attribute whose length is not a multiple of four is padded.
        let odd: &[(u16, &[u8])] = &[(libc::RTA_TABLE, &[1, 2, 3]), (libc::RTA_OIF, &wg)];
        assert_eq!(route_answer(&answer(libc::RTM_NEWROUTE, libc::RTN_UNICAST, odd)), Some(7));
    }

    #[test]
    fn what_is_no_way_out_names_no_adapter() {
        let (lo, card) = (1u32.to_ne_bytes(), 2u32.to_ne_bytes());
        let (by_lo, by_card): ([(u16, &[u8]); 1], [(u16, &[u8]); 1]) = ([(libc::RTA_OIF, &lo)], [(libc::RTA_OIF, &card)]);
        // "unreachable", "prohibit", "blackhole", and this computer itself
        for refused in [libc::RTN_UNREACHABLE, libc::RTN_PROHIBIT, libc::RTN_BLACKHOLE, libc::RTN_LOCAL] {
            assert_eq!(route_answer(&answer(libc::RTM_NEWROUTE, refused, &by_card)), None, "{refused}");
        }
        assert_eq!(route_answer(&answer(libc::RTM_NEWROUTE, libc::RTN_UNICAST, &by_lo)), None);
        assert_eq!(route_answer(&answer(libc::RTM_NEWROUTE, libc::RTN_UNICAST, &[])), None);
        // ENETUNREACH, as a message of its own
        assert_eq!(route_answer(&answer(libc::NLMSG_ERROR as u16, libc::RTN_UNICAST, &by_card)), None);
        // cut short anywhere, or an attribute of no length: no answer, no panic
        let whole = answer(libc::RTM_NEWROUTE, libc::RTN_UNICAST, &by_card);
        assert_eq!(route_answer(&whole), Some(2));
        for n in 0..whole.len() {
            assert_eq!(route_answer(&whole[..n]), None, "{n} bytes");
        }
        let mut endless = whole;
        endless[NLMSGHDR + RTMSG..NLMSGHDR + RTMSG + 4].fill(0);
        assert_eq!(route_answer(&endless), None);
    }

    /// A-01: with no answer, a tunnel that is up is the way out; a card, or
    /// the bridge of a container, never is.
    #[test]
    fn without_an_answer_a_tunnel_is_taken_and_never_a_card() {
        use InterfaceKind::*;
        assert_eq!(first_tunnel([(2, Ethernet), (3, WiFi), (9, Vpn), (6, Tunnel)].into_iter()), Some(6));
        assert_eq!(first_tunnel([(2, Ethernet), (5, Other)].into_iter()), Some(5), "of a kind nobody knows");
        assert_eq!(first_tunnel([(2, Ethernet), (3, WiFi), (4, Mobile), (5, Virtual), (1, Loopback)].into_iter()), None);
        assert_eq!(first_tunnel([(0, Vpn)].into_iter()), None, "gone since it was listed");
    }

    /// A-01: a tunnel is only taken for the way out where a card could
    /// wrongly be: while the table has a default row of its own. Without one
    /// there is no way out over IPv4, and an idle tunnel (Tailscale, a
    /// WireGuard for an office network) is not one.
    #[test]
    fn an_idle_tunnel_is_not_the_way_out_of_a_network_without_ipv4() {
        use InterfaceKind::*;
        // Wi-Fi is lost: the download waits for a network, as without a VPN.
        assert_eq!(instead_of_an_answer(None, false, &[(3, WiFi, false), (7, Vpn, true)]), None);
        // A network with IPv6 only: downloads go by the card, over IPv6.
        assert_eq!(instead_of_an_answer(Some(3), false, &[(3, WiFi, false), (7, Vpn, true)]), None);
        // A VPN that closes the Internet in its own table, the card's row
        // still in the main one: the tunnel, whatever IPv6 says of the card.
        for v6 in [None, Some(3)] {
            assert_eq!(instead_of_an_answer(v6, true, &[(3, WiFi, true), (7, Vpn, true)]), Some(7), "{v6:?}");
        }
        assert_eq!(instead_of_an_answer(None, true, &[(3, WiFi, true), (5, Virtual, true)]), None, "a container's bridge");
    }

    /// A-01: a VPN that carries only IPv6, on a network without IPv4. The
    /// kernel names it for IPv6; it is the way out, before any guess.
    #[test]
    fn a_vpn_over_ipv6_only_is_the_way_out_where_there_is_no_ipv4() {
        use InterfaceKind::*;
        let up = [(3, WiFi, false), (7, Vpn, true), (9, Vpn, false)];
        assert_eq!(instead_of_an_answer(Some(9), false, &up), Some(9));
        assert_eq!(instead_of_an_answer(Some(9), true, &up), Some(9), "not the idle one");
        assert_eq!(instead_of_an_answer(Some(4), false, &up), None, "gone since it was named");
    }

    /// The kernel this runs on understands the question: an address of this
    /// computer is answered with a route that stays here, and the way out,
    /// where there is one, is an adapter with its name.
    #[test]
    fn this_machines_kernel_answers() {
        // In its own words, so that "no way out" is an answer that was read
        // and not a question that failed.
        let kind = |m: &[u8]| (u16::from_ne_bytes([m[4], m[5]]), m[NLMSGHDR + 7]);
        let here = kernel_says(Ipv4Addr::LOCALHOST.into()).expect("an answer");
        assert_eq!(kind(&here), (libc::RTM_NEWROUTE, libc::RTN_LOCAL), "{here:?}");
        if std::fs::read_to_string("/proc/net/if_inet6").is_ok_and(|t| t.lines().any(|l| l.ends_with(" lo"))) {
            let here = kernel_says(Ipv6Addr::LOCALHOST.into()).expect("an answer");
            assert_eq!(kind(&here), (libc::RTM_NEWROUTE, libc::RTN_LOCAL), "{here:?}");
        }
        for to in [IpAddr::from(ASKED_V4), IpAddr::from(ASKED_V6)] {
            let said = kernel_says(to).expect("an answer, if only that there is no route");
            assert_eq!(route_answer(&said).is_some(), kind(&said) == (libc::RTM_NEWROUTE, libc::RTN_UNICAST), "{said:?}");
        }
        assert_eq!(ask_kernel(Ipv4Addr::LOCALHOST.into()), None);
        assert_eq!(ask_kernel(Ipv6Addr::LOCALHOST.into()), None);
        for index in [ask_kernel(ASKED_V4.into()), ask_kernel(ASKED_V6.into())].into_iter().flatten() {
            assert!(addresses().unwrap().iter().any(|(name, _)| index_of(name) == index), "{index}");
        }
    }

    #[test]
    fn an_ipv6_address_carries_its_state() {
        let table = "fec0000000000000505400fffe123456 02 40 40 00 enp0s2\n\
                     20010db8000000000000000000000001 02 40 00 01 enp0s2\n\
                     20010db8000000000000000000000002 02 40 00 20 enp0s2\n\
                     20010db8000000000000000000000003 02 40 00 40 enp0s2\n\
                     20010db8000000000000000000000004 02 40 00 08 enp0s2\n";
        let s = v6_states(table);
        let at = |a: &str| s[&("enp0s2".to_string(), a.parse::<Ipv6Addr>().unwrap())];
        assert_eq!(at("fec0::5054:ff:fe12:3456"), (AddressState::Preferred, false));
        assert_eq!(at("2001:db8::1"), (AddressState::Preferred, true));
        assert_eq!(at("2001:db8::2"), (AddressState::Deprecated, false));
        assert_eq!(at("2001:db8::3"), (AddressState::Tentative, false));
        assert_eq!(at("2001:db8::4"), (AddressState::Duplicate, false));
    }

    #[test]
    fn name_servers_are_read_in_order() {
        let conf = "# made by a network service\nnameserver 127.0.0.53\nnameserver 192.0.2.1\n  nameserver 2001:db8::53  \nnameserver fe80::1%eth0\noptions edns0\nsearch lan\n";
        assert_eq!(nameservers(conf), vec!["127.0.0.53".parse::<IpAddr>().unwrap(), "192.0.2.1".parse().unwrap(), "2001:db8::53".parse().unwrap()]);
    }

    /// The machine the tests run on: loopback is there, up, and not usable
    /// for a download; every adapter has the kernel's index.
    #[test]
    fn this_machines_adapters_are_listed() {
        let all = enumerate().unwrap();
        let lo = all.iter().find(|i| i.kind == InterfaceKind::Loopback).expect("a loopback adapter");
        assert!(lo.oper_state.is_up());
        assert!(lo.ipv4.contains(&Ipv4Addr::LOCALHOST));
        assert!(!lo.is_usable() && !lo.eligible_by_default());
        for i in &all {
            assert_eq!(index_of(&i.name), i.id.if_index, "{}", i.name);
            assert_eq!(i.ipv6_if_index, i.id.if_index);
            assert!(!i.description.is_empty());
            assert!(i.ipv4.iter().all(|a| !a.is_link_local()));
        }
        // the adapter taken for the way out is one of them
        if let Some(index) = default_routes().v4 {
            assert!(all.iter().any(|i| i.id.if_index == index), "{index}");
        }
        // and the one the kernel itself names has a gateway; a tunnel that is
        // up where the kernel names none need not
        if let Some(index) = ask_kernel(ASKED_V4.into()) {
            let via = all.iter().find(|i| i.id.if_index == index).expect("the default route's adapter is listed");
            assert!(via.has_gateway && !via.ipv4.is_empty(), "{via:?}");
            assert!(network_available());
        }
    }
}
