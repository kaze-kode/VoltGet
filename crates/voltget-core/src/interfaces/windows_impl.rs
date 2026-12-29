// SPDX-License-Identifier: AGPL-3.0-only
//! Windows adapter enumeration via `GetAdaptersAddresses`.
//!
//! We ask for gateways explicitly (`GAA_FLAG_INCLUDE_GATEWAYS`) because "has a
//! default gateway" is the single most reliable signal that an adapter can
//! actually reach the internet. A disconnected Wi-Fi card still reports an
//! APIPA address and an `Up`-ish status on some drivers; it never reports a
//! gateway.

use std::collections::HashMap;
use std::net::{Ipv4Addr, Ipv6Addr};

use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_NO_DATA, NO_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GetAdaptersAddresses, GetIfTable2, GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_SKIP_ANYCAST,
    GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, IP_ADAPTER_ADDRESSES_LH, MIB_IF_ROW2, MIB_IF_TABLE2,
};
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6};

use super::classify::{classify, combine_metered, metered_hint, with_ras, AdapterTraits, IF_TYPE_PPP};
use super::{ipv6_sources, AddressState, InterfaceId, Ipv6Candidate, NetInterface, OperState};
use crate::{Error, Result};

// IF_OPER_STATUS values (Win32 NDIS).
const IF_OPER_STATUS_UP: i32 = 1;
const IF_OPER_STATUS_DOWN: i32 = 2;
const IF_OPER_STATUS_TESTING: i32 = 3;
const IF_OPER_STATUS_UNKNOWN: i32 = 4;
const IF_OPER_STATUS_DORMANT: i32 = 5;
const IF_OPER_STATUS_NOT_PRESENT: i32 = 6;
const IF_OPER_STATUS_LOWER_LAYER_DOWN: i32 = 7;

fn oper_state(raw: i32) -> OperState {
    match raw {
        IF_OPER_STATUS_UP => OperState::Up,
        IF_OPER_STATUS_DOWN => OperState::Down,
        IF_OPER_STATUS_TESTING => OperState::Testing,
        IF_OPER_STATUS_UNKNOWN => OperState::Unknown,
        IF_OPER_STATUS_DORMANT => OperState::Dormant,
        IF_OPER_STATUS_NOT_PRESENT => OperState::NotPresent,
        IF_OPER_STATUS_LOWER_LAYER_DOWN => OperState::LowerLayerDown,
        _ => OperState::Unknown,
    }
}

/// Read a NUL-terminated wide string into a `String`.
///
/// # Safety
/// `ptr` must be null or point to a NUL-terminated UTF-16 sequence that stays
/// valid for the duration of the call.
unsafe fn pstr_to_string(ptr: *const u8) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    const MAX: usize = 256;
    while len < MAX && *ptr.add(len) != 0 {
        len += 1;
    }
    String::from_utf8_lossy(std::slice::from_raw_parts(ptr, len)).into_owned()
}

/// `{3F2504E0-4F89-11D3-9A0C-0305E82C3301}` and `3f2504e0-…` are one adapter.
fn adapter_key(guid: &str) -> String {
    guid.trim_matches(|c| c == '{' || c == '}').to_ascii_lowercase()
}

/// Windows' connection cost for each adapter that has a connection profile,
/// keyed by [`adapter_key`]: `true` when using it costs money — a fixed or
/// variable cost, roaming, or over its data limit.
///
/// This is the same answer Windows Update and OneDrive use to hold back on
/// metered links, and it covers what the adapter type cannot show: Wi-Fi the
/// user marked metered, and phone hotspots that announce themselves as such.
/// Any failure — the WinRT service unavailable, a profile without an adapter —
/// just leaves that adapter to the type-based guess.
fn connection_cost_by_adapter() -> HashMap<String, bool> {
    use windows::Networking::Connectivity::{NetworkCostType, NetworkInformation};
    let mut out = HashMap::new();
    let Ok(profiles) = NetworkInformation::GetConnectionProfiles() else {
        return out;
    };
    for profile in &profiles {
        let (Ok(adapter), Ok(cost)) = (profile.NetworkAdapter(), profile.GetConnectionCost()) else {
            continue;
        };
        let Ok(id) = adapter.NetworkAdapterId() else {
            continue;
        };
        let metered = matches!(
            cost.NetworkCostType(),
            Ok(NetworkCostType::Fixed | NetworkCostType::Variable)
        ) || cost.Roaming().unwrap_or(false)
            || cost.OverDataLimit().unwrap_or(false);
        // One adapter can carry several profiles; any metered one decides.
        *out.entry(adapter_key(&format!("{id:?}"))).or_insert(false) |= metered;
    }
    out
}

unsafe fn wide_to_string(ptr: *const u16) -> String {
    if ptr.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    // Bound the walk: a corrupt pointer must not spin forever.
    const MAX: usize = 4096;
    while len < MAX && *ptr.add(len) != 0 {
        len += 1;
    }
    let slice = std::slice::from_raw_parts(ptr, len);
    String::from_utf16_lossy(slice)
}

/// Decode a `SOCKADDR` into an IP address, if it is IPv4 or IPv6.
///
/// # Safety
/// `sa` must be null or point to a valid `SOCKADDR` of at least `len` bytes.
unsafe fn sockaddr_to_ip(sa: *const windows_sys::Win32::Networking::WinSock::SOCKADDR, len: i32) -> Option<std::net::IpAddr> {
    if sa.is_null() {
        return None;
    }
    let family = (*sa).sa_family;
    if family == AF_INET {
        if (len as usize) < std::mem::size_of::<SOCKADDR_IN>() {
            return None;
        }
        let sin = sa as *const SOCKADDR_IN;
        // S_addr is stored in network byte order.
        let raw = (*sin).sin_addr.S_un.S_addr;
        let octets = raw.to_ne_bytes();
        Some(std::net::IpAddr::V4(Ipv4Addr::new(
            octets[0], octets[1], octets[2], octets[3],
        )))
    } else if family == AF_INET6 {
        if (len as usize) < std::mem::size_of::<SOCKADDR_IN6>() {
            return None;
        }
        let sin6 = sa as *const SOCKADDR_IN6;
        let bytes = (*sin6).sin6_addr.u.Byte;
        Some(std::net::IpAddr::V6(Ipv6Addr::from(bytes)))
    } else {
        None
    }
}

/// True for addresses that exist but cannot route anywhere useful.
fn is_unroutable_v4(a: &Ipv4Addr) -> bool {
    // 169.254/16 is APIPA: assigned when DHCP failed. Present on every
    // disconnected adapter on Windows.
    a.is_link_local() || a.is_loopback() || a.is_unspecified() || a.is_broadcast()
}

// NL_DAD_STATE and NL_SUFFIX_ORIGIN values (nldef.h).
const NLDS_TENTATIVE: i32 = 1;
const NLDS_DUPLICATE: i32 = 2;
const NLDS_DEPRECATED: i32 = 3;
const NLDS_PREFERRED: i32 = 4;
const NLSO_RANDOM: i32 = 5;

fn dad_state(raw: i32) -> AddressState {
    match raw {
        NLDS_PREFERRED => AddressState::Preferred,
        NLDS_DEPRECATED => AddressState::Deprecated,
        NLDS_TENTATIVE => AddressState::Tentative,
        NLDS_DUPLICATE => AddressState::Duplicate,
        _ => AddressState::Invalid,
    }
}

/// The addresses of each family an adapter may use, from its default
/// gateways per family (ENG-049): an address family with no gateway of its
/// own reaches nothing off the link. When the adapter has no gateway at all
/// it is unusable anyway, and its addresses are kept as they are, to show.
fn per_family(ipv4: Vec<Ipv4Addr>, v6: &[Ipv6Candidate], gw_v4: bool, gw_v6: bool) -> (Vec<Ipv4Addr>, Vec<Ipv6Addr>) {
    if !gw_v4 && !gw_v6 {
        return (ipv4, ipv6_sources(v6, true));
    }
    (if gw_v4 { ipv4 } else { Vec::new() }, ipv6_sources(v6, gw_v6))
}

fn is_unroutable_v6(a: &Ipv6Addr) -> bool {
    // fe80::/10 link-local needs a scope id to be usable and never reaches the
    // public internet; ::1 and :: are not source addresses for downloads.
    a.is_loopback() || a.is_unspecified() || (a.segments()[0] & 0xffc0) == 0xfe80
}

/// The DNS servers Windows has for adapter `if_index`, in its order.
/// Unspecified addresses and the `fec0:0:0:ffff::1-3` placeholders Windows
/// lists when it knows of no IPv6 server are left out.
pub fn dns_servers(if_index: u32) -> Vec<std::net::IpAddr> {
    let flags: u32 = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST;
    let mut size: u32 = 16 * 1024;
    let mut buf: Vec<u64> = Vec::new();
    for _ in 0..5 {
        buf.clear();
        buf.resize((size as usize).div_ceil(8).max(1), 0);
        // SAFETY: an 8-byte-aligned buffer of `size` bytes, as `enumerate`.
        let ret = unsafe { GetAdaptersAddresses(AF_UNSPEC as u32, flags, std::ptr::null(), buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH, &mut size) };
        match ret {
            NO_ERROR => break,
            ERROR_BUFFER_OVERFLOW => continue,
            _ => return Vec::new(),
        }
    }
    let mut out = Vec::new();
    let mut cur = buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH;
    let mut guard = 0;
    while !cur.is_null() && guard < 512 {
        guard += 1;
        // SAFETY: the list GetAdaptersAddresses wrote into `buf`, alive here.
        let a = unsafe { &*cur };
        if unsafe { a.Anonymous1.Anonymous.IfIndex } == if_index {
            let mut d = a.FirstDnsServerAddress;
            let mut dguard = 0;
            while !d.is_null() && dguard < 16 {
                dguard += 1;
                // SAFETY: an element of the same list.
                let s = unsafe { &*d };
                if let Some(ip) = unsafe { sockaddr_to_ip(s.Address.lpSockaddr, s.Address.iSockaddrLength) } {
                    let placeholder = matches!(ip, std::net::IpAddr::V6(v6) if v6.segments()[..7] == [0xfec0, 0, 0, 0xffff, 0, 0, 0]);
                    if !ip.is_unspecified() && !placeholder && !out.contains(&ip) {
                        out.push(ip);
                    }
                }
                d = s.Next;
            }
            break;
        }
        cur = a.Next;
    }
    out
}

// InterfaceAndOperStatusFlags bits (MIB_IF_ROW2, netioapi.h).
const IF_FLAG_HARDWARE_INTERFACE: u8 = 0x01;
const IF_FLAG_CONNECTOR_PRESENT: u8 = 0x04;

fn traits_from_flags(if_type: u32, physical_medium: i32, flags: u8) -> AdapterTraits {
    AdapterTraits {
        if_type,
        physical_medium: physical_medium as u32,
        hardware: flags & IF_FLAG_HARDWARE_INTERFACE != 0,
        connector_present: flags & IF_FLAG_CONNECTOR_PRESENT != 0,
    }
}

/// Every row of the interface table (`GetIfTable2`): `(if_index,
/// description, traits)`. Empty when the table cannot be read; the adapters
/// are then judged by their kind alone.
fn interface_table() -> Vec<(u32, String, AdapterTraits)> {
    let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    // SAFETY: an out-parameter; on success the table is ours to free.
    if unsafe { GetIfTable2(&mut table) } != NO_ERROR || table.is_null() {
        return Vec::new();
    }
    let mut out = Vec::new();
    // SAFETY: `NumEntries` rows follow the header, alive until FreeMibTable.
    unsafe {
        let n = ((*table).NumEntries as usize).min(4096);
        let rows = std::ptr::addr_of!((*table).Table) as *const MIB_IF_ROW2;
        for i in 0..n {
            let r = &*rows.add(i);
            let description = wide_to_string(r.Description.as_ptr());
            out.push((r.InterfaceIndex, description, traits_from_flags(r.Type, r.PhysicalMediumType, r.InterfaceAndOperStatusFlags._bitfield)));
        }
        FreeMibTable(table as *const core::ffi::c_void);
    }
    out
}

pub fn enumerate() -> Result<Vec<NetInterface>> {
    super::remember_traits(interface_table());
    let flags: u32 = GAA_FLAG_SKIP_ANYCAST
        | GAA_FLAG_SKIP_MULTICAST
        | GAA_FLAG_SKIP_DNS_SERVER
        | GAA_FLAG_INCLUDE_GATEWAYS;

    // Allocate as u64 so the buffer is 8-byte aligned; IP_ADAPTER_ADDRESSES_LH
    // contains a u64 union member and would be misaligned in a plain Vec<u8>.
    let mut size: u32 = 16 * 1024;
    let mut buf: Vec<u64> = Vec::new();

    // GetAdaptersAddresses can legitimately need a bigger buffer between calls
    // (an adapter appears). Bound the retries so a pathological machine cannot
    // spin here.
    for _ in 0..5 {
        buf.clear();
        buf.resize((size as usize).div_ceil(8).max(1), 0);
        let ret = unsafe {
            GetAdaptersAddresses(
                AF_UNSPEC as u32,
                flags,
                std::ptr::null(),
                buf.as_mut_ptr() as *mut IP_ADAPTER_ADDRESSES_LH,
                &mut size,
            )
        };
        match ret {
            NO_ERROR => {
                let cost = connection_cost_by_adapter();
                return Ok(unsafe { walk(buf.as_ptr() as *const IP_ADAPTER_ADDRESSES_LH, &cost) });
            }
            ERROR_NO_DATA => return Ok(Vec::new()),
            ERROR_BUFFER_OVERFLOW => {
                // `size` now holds the required length; loop and retry.
                continue;
            }
            code => {
                return Err(Error::Other(format!(
                    "GetAdaptersAddresses failed with Win32 error {code}"
                )))
            }
        }
    }
    Err(Error::Other(
        "GetAdaptersAddresses kept asking for a larger buffer".into(),
    ))
}

/// Walk the adapter linked list into owned Rust values.
///
/// # Safety
/// `head` must be the start of a valid `IP_ADAPTER_ADDRESSES_LH` list produced
/// by a successful `GetAdaptersAddresses` call, backed by a live buffer.
unsafe fn walk(head: *const IP_ADAPTER_ADDRESSES_LH, cost: &HashMap<String, bool>) -> Vec<NetInterface> {
    let mut out = Vec::new();
    let mut cur = head;
    // The RAS connections behind PPP adapters, asked only if there is one.
    let ras = std::cell::OnceCell::new();
    // Bound the walk defensively; a malformed list must not hang enumeration.
    let mut guard = 0;
    while !cur.is_null() && guard < 512 {
        guard += 1;
        let a = &*cur;

        let if_index = a.Anonymous1.Anonymous.IfIndex;
        // Index 0 is not a real adapter.
        if if_index == 0 {
            cur = a.Next;
            continue;
        }

        let name = wide_to_string(a.FriendlyName);
        let description = wide_to_string(a.Description);
        let if_type = a.IfType;

        // Unicast addresses.
        let mut ipv4 = Vec::new();
        let mut v6 = Vec::new();
        let mut ua = a.FirstUnicastAddress;
        let mut uguard = 0;
        while !ua.is_null() && uguard < 256 {
            uguard += 1;
            let u = &*ua;
            if let Some(ip) = sockaddr_to_ip(u.Address.lpSockaddr, u.Address.iSockaddrLength) {
                match ip {
                    std::net::IpAddr::V4(v4) if !is_unroutable_v4(&v4) => ipv4.push(v4),
                    std::net::IpAddr::V6(addr) if !is_unroutable_v6(&addr) => v6.push(Ipv6Candidate {
                        addr,
                        state: dad_state(u.DadState),
                        temporary: u.SuffixOrigin == NLSO_RANDOM,
                    }),
                    _ => {}
                }
            }
            ua = u.Next;
        }

        // Gateways — the signal that this adapter can leave the local subnet,
        // per address family.
        let (mut gw_v4, mut gw_v6) = (false, false);
        let mut ga = a.FirstGatewayAddress;
        let mut gguard = 0;
        while !ga.is_null() && gguard < 64 {
            gguard += 1;
            let g = &*ga;
            match sockaddr_to_ip(g.Address.lpSockaddr, g.Address.iSockaddrLength) {
                Some(std::net::IpAddr::V4(_)) => gw_v4 = true,
                Some(std::net::IpAddr::V6(_)) => gw_v6 = true,
                None => {}
            }
            ga = g.Next;
        }
        let has_gateway = gw_v4 || gw_v6;
        let (ipv4, ipv6) = per_family(ipv4, &v6, gw_v4, gw_v6);

        // A PPP adapter is a PPPoE line or a VPN; its RAS connection says
        // which (ENG-024). Asked once, and only when there is one.
        let ras_type = (if_type == IF_TYPE_PPP)
            .then(|| ras.get_or_init(super::ras::device_types).get(&a.Luid.Value).cloned())
            .flatten();
        let kind = with_ras(classify(if_type, &description, &name), if_type, ras_type.as_deref());
        let metered = combine_metered(
            metered_hint(kind, &description),
            cost.get(&adapter_key(&pstr_to_string(a.AdapterName))).copied(),
        );

        // TransmitLinkSpeed is u64::MAX on adapters that do not report a speed.
        let link_speed_bps = match a.TransmitLinkSpeed {
            0 | u64::MAX => None,
            v => Some(v),
        };

        out.push(NetInterface {
            id: InterfaceId::new(if_index),
            ipv6_if_index: a.Ipv6IfIndex,
            name,
            description,
            kind,
            oper_state: oper_state(a.OperStatus),
            ipv4,
            ipv6,
            has_gateway,
            link_speed_bps,
            mtu: if a.Mtu == 0 || a.Mtu == u32::MAX {
                None
            } else {
                Some(a.Mtu)
            },
            metered_hint: metered,
        });

        cur = a.Next;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apipa_is_unroutable() {
        assert!(is_unroutable_v4(&"169.254.232.161".parse().unwrap()));
        assert!(is_unroutable_v4(&"127.0.0.1".parse().unwrap()));
        assert!(!is_unroutable_v4(&"192.168.0.28".parse().unwrap()));
        assert!(!is_unroutable_v4(&"10.0.0.5".parse().unwrap()));
    }

    #[test]
    fn a_family_without_a_gateway_of_its_own_is_not_used() {
        let v4: Vec<Ipv4Addr> = vec!["192.168.1.20".parse().unwrap()];
        let v6 = [Ipv6Candidate { addr: "2001:db8::20".parse().unwrap(), state: AddressState::Preferred, temporary: false }];
        let (a, b) = per_family(v4.clone(), &v6, true, false);
        assert_eq!((a.len(), b.len()), (1, 0), "an IPv4 gateway only: no IPv6 source");
        let (a, b) = per_family(v4.clone(), &v6, false, true);
        assert_eq!((a.len(), b.len()), (0, 1), "an IPv6 gateway only: no IPv4 source");
        let (a, b) = per_family(v4.clone(), &v6, true, true);
        assert_eq!((a.len(), b.len()), (1, 1));
        let (a, b) = per_family(v4, &v6, false, false);
        assert_eq!((a.len(), b.len()), (1, 1), "no gateway at all: unusable anyway, addresses kept to show");
        assert_eq!(dad_state(NLDS_PREFERRED), AddressState::Preferred);
        assert_eq!(dad_state(0), AddressState::Invalid);
    }

    #[test]
    fn v6_link_local_is_unroutable() {
        assert!(is_unroutable_v6(&"fe80::1".parse().unwrap()));
        assert!(is_unroutable_v6(&"::1".parse().unwrap()));
        assert!(!is_unroutable_v6(&"2606:4700:4700::1111".parse().unwrap()));
    }

    #[test]
    fn enumerate_returns_this_machines_adapters() {
        // Integration-ish: exercises the real FFI path. We assert structure
        // rather than specific adapters so it holds on any machine.
        let ifaces = enumerate().expect("enumeration must succeed on Windows");
        assert!(!ifaces.is_empty(), "expected at least one adapter");
        for i in &ifaces {
            assert_ne!(i.id.if_index, 0, "adapter with index 0 must be filtered");
            // Every usable adapter must carry a bindable source address.
            if i.is_usable() {
                assert!(
                    i.primary_ipv4().is_some() || i.primary_ipv6().is_some(),
                    "usable adapter {} has no source address",
                    i.name
                );
            }
        }
    }

    #[test]
    fn the_interface_table_flags_are_read_by_bit() {
        // HardwareInterface is bit 0, FilterInterface bit 1, ConnectorPresent bit 2.
        let t = traits_from_flags(6, 14, 0b101);
        assert!(t.hardware && t.connector_present);
        let filter_only = traits_from_flags(6, 14, 0b010);
        assert!(!filter_only.hardware && !filter_only.connector_present);
        assert_eq!(traits_from_flags(6, 10, 0).physical_medium, 10);
    }

    #[test]
    fn every_listed_adapter_finds_its_interface_table_row() {
        // Read-only: GetIfTable2 and GetAdaptersAddresses agree on the
        // adapters, so each listed adapter is judged by its own row.
        assert!(!interface_table().is_empty(), "GetIfTable2 returned no rows");
        for i in enumerate().expect("enumeration must succeed on Windows") {
            let t = i.traits();
            assert!(t.is_some(), "no interface-table row for {} ({})", i.name, i.description);
            // Evidence of this machine's answer (--show-output).
            println!("if#{} {:?} {:?} usable={} offered={} default={} {:?}", i.id.if_index, i.name, i.kind, i.is_usable(), i.multiwan_eligible(), i.eligible_by_default(), t);
        }
    }

    #[test]
    fn an_adapter_name_and_a_winrt_guid_are_the_same_key() {
        // GetAdaptersAddresses says `{GUID}` in upper case; windows-rs formats
        // a GUID bare. Both must land on one key or no cost is ever found.
        assert_eq!(
            adapter_key("{1FA8795E-40D7-4B95-AFB4-79EE3F90A351}"),
            adapter_key("1FA8795E-40D7-4B95-AFB4-79EE3F90A351")
        );
    }

    #[test]
    fn windows_connection_cost_is_read_without_failing() {
        // Whatever the machine: the call returns (possibly empty) rather than
        // panicking, and every key is in the normalised form.
        for key in connection_cost_by_adapter().keys() {
            assert!(!key.contains('{') && key == &key.to_ascii_lowercase(), "{key}");
        }
    }
}
