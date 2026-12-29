// SPDX-License-Identifier: AGPL-3.0-only
//! What Android tells the engine, and how a connection is kept on one network.
//!
//! Windows and Linux let a program read its adapters, routes and name servers
//! itself. Android does not: `/proc/net` and netlink's address dump are closed
//! to apps, and the routing table in the kernel says little, because Android
//! routes each socket by the *network* it is marked for, not by one table.
//! The system's own word is `ConnectivityManager`, which only the Java side
//! can ask. So the app's process registers what it was told here
//! ([`set_networks`]), and the rest of the engine asks this module where it
//! asks `getifaddrs` or `/proc` elsewhere. Nothing is guessed: until the app
//! has registered a network there is none.
//!
//! **Keeping a connection on its network.** `android_setsocknetwork` marks a
//! socket for one `Network`. It is Android's supported equivalent of
//! `SO_BINDTODEVICE`, which the kernel keeps from apps. The call fails for a
//! network that has gone (`ENONET`) and for one the app may not use while a
//! VPN is up (`EPERM`); the connection is then not made, as on every system
//! (`net::bind::refuse_unpinned`). VoltGet never asks to go around a VPN.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::RwLock;

use serde::Deserialize;

use crate::interfaces::{DefaultRoutes, InterfaceId, InterfaceKind, MeteredHint, NetInterface, OperState};

/// One `android.net.Network`, as `ConnectivityManager` describes it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Network {
    /// `Network.getNetworkHandle()`.
    pub handle: i64,
    /// The kernel's index of its interface (`if_nametoindex`).
    pub if_index: u32,
    /// Its interface (`wlan0`, `rmnet_data1`, `tun0`).
    pub interface: String,
    pub transport: Transport,
    pub addresses: Vec<IpAddr>,
    pub dns: Vec<IpAddr>,
    /// `NET_CAPABILITY_INTERNET`, and not behind a sign-in page.
    pub internet: bool,
    /// The system counts its traffic against the user's data.
    pub metered: bool,
    /// The network the app's ordinary traffic takes now.
    pub is_default: bool,
    #[serde(default)]
    pub mtu: Option<u32>,
    /// The system's estimate of its downstream rate.
    #[serde(default)]
    pub downstream_kbps: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Transport {
    Wifi,
    Cellular,
    Ethernet,
    /// Whatever it runs over: a VPN is never a link of its own.
    Vpn,
    Other,
}

static NETWORKS: RwLock<Vec<Network>> = RwLock::new(Vec::new());

/// The index of an interface Java was not told about; 0 if there is none.
fn index_of(name: &str) -> u32 {
    #[cfg(target_os = "android")]
    if let Ok(name) = std::ffi::CString::new(name) {
        // SAFETY: `name` is a C string that lives through the call, which only reads it.
        return unsafe { libc::if_nametoindex(name.as_ptr()) };
    }
    let _ = name;
    0
}

/// Replace what is known about the device's networks. Called by the app
/// whenever `ConnectivityManager` reports a change.
pub fn set_networks(mut list: Vec<Network>) {
    for n in list.iter_mut().filter(|n| n.if_index == 0) {
        n.if_index = index_of(&n.interface);
    }
    // An interface without an index cannot be told from another.
    list.retain(|n| n.if_index != 0 && n.handle != 0);
    *NETWORKS.write().unwrap_or_else(|e| e.into_inner()) = list;
}

fn networks() -> Vec<Network> {
    NETWORKS.read().unwrap_or_else(|e| e.into_inner()).clone()
}

fn is_link_local(a: &IpAddr) -> bool {
    match a {
        IpAddr::V4(v) => v.is_link_local(),
        IpAddr::V6(v) => (v.segments()[0] & 0xffc0) == 0xfe80,
    }
}

impl Network {
    fn kind(&self) -> InterfaceKind {
        match self.transport {
            Transport::Wifi => InterfaceKind::WiFi,
            Transport::Cellular => InterfaceKind::Mobile,
            Transport::Ethernet => InterfaceKind::Ethernet,
            Transport::Vpn => InterfaceKind::Vpn,
            Transport::Other => InterfaceKind::Other,
        }
    }

    fn label(&self) -> &'static str {
        match self.transport {
            Transport::Wifi => "Wi-Fi",
            Transport::Cellular => "Mobile data",
            Transport::Ethernet => "Ethernet",
            Transport::Vpn => "VPN",
            Transport::Other => "Network",
        }
    }

    fn as_interface(&self) -> NetInterface {
        let usable = || self.addresses.iter().filter(|a| !is_link_local(a) && !a.is_loopback());
        NetInterface {
            id: InterfaceId::new(self.if_index),
            ipv6_if_index: self.if_index,
            name: self.interface.clone(),
            description: self.label().to_string(),
            kind: self.kind(),
            oper_state: OperState::Up,
            ipv4: usable().filter_map(|a| if let IpAddr::V4(v) = a { Some(*v) } else { None }).collect::<Vec<Ipv4Addr>>(),
            ipv6: usable().filter_map(|a| if let IpAddr::V6(v) = a { Some(*v) } else { None }).collect::<Vec<Ipv6Addr>>(),
            // Android gives every network a default route of its own; what
            // matters is whether the Internet is behind it.
            has_gateway: self.internet,
            link_speed_bps: self.downstream_kbps.map(|k| k.saturating_mul(1000)),
            mtu: self.mtu,
            metered_hint: if self.metered { MeteredHint::LikelyMetered } else { MeteredHint::Unmetered },
        }
    }
}

/// The networks as the engine's adapters. While a VPN is the app's default
/// network it is the only one: what lies under it is not the app's to use.
pub fn interfaces() -> Vec<NetInterface> {
    let all = networks();
    let vpn = all.iter().any(|n| n.is_default && n.transport == Transport::Vpn);
    all.iter().filter(|n| !vpn || n.transport == Transport::Vpn).map(Network::as_interface).collect()
}

pub fn dns_servers(if_index: u32) -> Vec<IpAddr> {
    networks().into_iter().find(|n| n.if_index == if_index).map(|n| n.dns).unwrap_or_default()
}

pub fn network_available() -> bool {
    !networks().is_empty()
}

pub fn default_routes() -> DefaultRoutes {
    let all = networks();
    let Some(d) = all.iter().find(|n| n.is_default) else { return DefaultRoutes::default() };
    let has = |v4: bool| d.addresses.iter().any(|a| a.is_ipv4() == v4 && !is_link_local(a));
    DefaultRoutes { v4: has(true).then_some(d.if_index), v6: has(false).then_some(d.if_index) }
}

/// Mark `fd` for the network of `if_index`, so it can leave by no other.
#[cfg(target_os = "android")]
pub(crate) fn pin(fd: std::os::unix::io::RawFd, if_index: u32) -> bool {
    #[link(name = "android")]
    extern "C" {
        // <android/multinetwork.h>, API 23.
        fn android_setsocknetwork(network: u64, fd: libc::c_int) -> libc::c_int;
    }
    let Some(handle) = networks().iter().find(|n| n.if_index == if_index).map(|n| n.handle) else {
        tracing::warn!(if_index, "this network is not there any more; the connection is not made");
        return false;
    };
    // SAFETY: a live descriptor owned by the caller, and a plain integer.
    if unsafe { android_setsocknetwork(handle as u64, fd) } == 0 {
        return true;
    }
    tracing::warn!(if_index, error = %std::io::Error::last_os_error(), "Android would not keep the socket on this network; the connection is not made");
    false
}

/// The certificate authorities of the system, where Android keeps them: the
/// updatable Conscrypt module (Android 14 and later), else the system image.
/// Those the user added are not here, which is Android's own rule for apps
/// (`networkSecurityConfig`); one the user switched off is refused by the
/// platform verifier, which always has its say too (`net::certs`).
#[cfg(target_os = "android")]
pub(crate) fn system_roots() -> Vec<rustls::pki_types::CertificateDer<'static>> {
    use rustls::pki_types::pem::PemObject;
    for dir in ["/apex/com.android.conscrypt/cacerts", "/system/etc/security/cacerts"] {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        let roots: Vec<_> = entries
            .flatten()
            .filter_map(|e| std::fs::read(e.path()).ok())
            // Each file is one certificate in PEM, then its text form.
            .filter_map(|b| rustls::pki_types::CertificateDer::from_pem_slice(&b).ok())
            .collect();
        if !roots.is_empty() {
            return roots;
        }
    }
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn net(if_index: u32, transport: Transport, is_default: bool, metered: bool) -> Network {
        Network {
            handle: i64::from(if_index) << 32 | 0xcafe,
            if_index,
            interface: format!("if{if_index}"),
            transport,
            addresses: vec!["192.168.1.7".parse().unwrap(), "fe80::1".parse().unwrap(), "2001:db8::7".parse().unwrap()],
            dns: vec!["192.168.1.1".parse().unwrap()],
            internet: true,
            metered,
            is_default,
            mtu: Some(1500),
            downstream_kbps: Some(60_000),
        }
    }

    /// One test, because the list is the process's.
    #[test]
    fn the_engine_sees_what_android_says_and_nothing_under_a_vpn() {
        set_networks(Vec::new());
        assert!(!network_available(), "nothing registered is no network");
        assert_eq!(default_routes(), DefaultRoutes::default());

        set_networks(vec![net(20, Transport::Wifi, true, false), net(21, Transport::Cellular, false, true), net(0, Transport::Other, false, false)]);
        let list = interfaces();
        assert_eq!(list.len(), 2, "one without an index is left out");
        assert!(list.iter().all(|i| i.is_usable() && i.eligible_by_default()), "{list:?}");
        assert_eq!(list[0].ipv6, vec!["2001:db8::7".parse::<Ipv6Addr>().unwrap()], "no link-local source");
        assert_eq!(list[1].metered_hint, MeteredHint::LikelyMetered);
        assert_eq!(list[0].link_speed_bps, Some(60_000_000));
        assert_eq!(default_routes(), DefaultRoutes { v4: Some(20), v6: Some(20) });
        assert_eq!(dns_servers(21).len(), 1);
        assert!(dns_servers(99).is_empty());

        // Wi-Fi the user's plan counts is metered whatever it is.
        set_networks(vec![net(20, Transport::Wifi, true, true)]);
        assert_eq!(interfaces()[0].metered_hint, MeteredHint::LikelyMetered);

        // A VPN up: only the VPN, and it is the way out.
        set_networks(vec![net(20, Transport::Wifi, false, false), net(30, Transport::Vpn, true, false)]);
        let list = interfaces();
        assert_eq!(list.len(), 1);
        assert_eq!((list[0].kind, list[0].id.if_index), (InterfaceKind::Vpn, 30));
        assert_eq!(default_routes().v4, Some(30));

        // Behind a sign-in page: there, and not usable.
        set_networks(vec![Network { internet: false, ..net(20, Transport::Wifi, true, false) }]);
        assert!(!interfaces()[0].is_usable());

        // Found on a device: the kept list was read right after each change, and so was always one change behind.
        #[cfg(target_os = "android")]
        {
            let kept = crate::interfaces::InterfaceManager::new(std::time::Duration::from_secs(3600)).unwrap();
            set_networks(vec![net(21, Transport::Cellular, true, true)]);
            let now = kept.snapshot().interfaces;
            assert_eq!(now.iter().map(|i| i.id.if_index).collect::<Vec<_>>(), [21], "the network that is there now");
        }
        set_networks(Vec::new());
    }

    #[test]
    fn the_app_s_json_is_read() {
        let json = r#"[{"handle":432902426637,"ifIndex":12,"interface":"wlan0","transport":"wifi","addresses":["10.0.2.16","fec0::1"],"dns":["10.0.2.3"],"internet":true,"metered":false,"isDefault":true}]"#;
        let list: Vec<Network> = serde_json::from_str(json).unwrap();
        assert_eq!(list[0].transport, Transport::Wifi);
        assert_eq!((list[0].handle, list[0].mtu), (432902426637, None));
    }
}
