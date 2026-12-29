// SPDX-License-Identifier: AGPL-3.0-only
//! Adapter classification.
//!
//! Windows reports an IANA `ifType` for every adapter, which gets us most of the
//! way, but it does not distinguish a VPN tunnel from a Hyper-V switch from a
//! Docker bridge — all of which show up as "virtual" or "tunnel" and all of
//! which we want to treat differently in the default bonding set. The remaining
//! signal is the driver description string, so we pattern-match it.
//!
//! The description heuristics are intentionally *advisory*. They pick a sensible
//! default; the user can always select an adapter explicitly. We never silently
//! refuse an adapter the user chose.

use serde::{Deserialize, Serialize};

/// What kind of link this is, for policy purposes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum InterfaceKind {
    Ethernet,
    WiFi,
    /// Cellular / mobile broadband (WWAN).
    Mobile,
    /// A VPN client adapter (WireGuard, OpenVPN, corporate client, ...).
    Vpn,
    /// Hypervisor / container / other host-only virtual switch.
    Virtual,
    /// Generic tunnel (Teredo, 6to4, IP-in-IP).
    Tunnel,
    Loopback,
    Other,
}

impl InterfaceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            InterfaceKind::Ethernet => "ethernet",
            InterfaceKind::WiFi => "wifi",
            InterfaceKind::Mobile => "mobile",
            InterfaceKind::Vpn => "vpn",
            InterfaceKind::Virtual => "virtual",
            InterfaceKind::Tunnel => "tunnel",
            InterfaceKind::Loopback => "loopback",
            InterfaceKind::Other => "other",
        }
    }
}

/// Best-effort answer to "does using this link cost the user money?".
///
/// Two sources, combined by [`combine_metered`]: the link type and adapter
/// description ([`metered_hint`]), and Windows' own connection cost — which
/// knows about Wi-Fi the user marked as metered and about Wi-Fi hotspots a
/// phone announces as metered, neither of which the adapter type reveals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MeteredHint {
    /// Believed unmetered (wired, home Wi-Fi).
    Unmetered,
    /// Believed metered — cellular or a tethered phone.
    LikelyMetered,
    /// Not determined.
    Unknown,
}

/// Substrings that identify a VPN client adapter.
const VPN_MARKERS: &[&str] = &[
    "wireguard",
    "openvpn",
    "tap-windows",
    "tap adapter",
    "nordlynx",
    "expressvpn",
    "protonvpn",
    "mullvad",
    "surfshark",
    "cyberghost",
    "private internet access",
    "pia ",
    "cisco anyconnect",
    "anyconnect",
    "globalprotect",
    "fortinet",
    "forticlient",
    "pulse secure",
    "juniper network connect",
    "sonicwall",
    "checkpoint",
    "zscaler",
    "tailscale",
    "zerotier",
    "softether",
    "hamachi",
    "radmin vpn",
    "sophos",
    "ivanti",
    "netextender",
    "wan miniport",
];

/// Substrings that identify a hypervisor / container virtual switch.
const VIRTUAL_MARKERS: &[&str] = &[
    "hyper-v",
    "vethernet",
    "virtualbox",
    "vmware",
    "vmnet",
    "docker",
    "wsl",
    "npcap loopback",
    "microsoft km-test",
    "virtio",
    "parallels",
    "qemu",
    "bluetooth",
];

/// Classify an adapter from its IANA `ifType` and driver description.
///
/// `if_type` values are the IANA ifType registry numbers that
/// `GetAdaptersAddresses` reports.
pub fn classify(if_type: u32, description: &str, friendly_name: &str) -> InterfaceKind {
    let desc = description.to_ascii_lowercase();
    let name = friendly_name.to_ascii_lowercase();
    let haystack = format!("{desc} {name}");

    // Loopback is unambiguous and must win before any string matching, since
    // "Npcap Loopback Adapter" would otherwise land in VIRTUAL_MARKERS.
    if if_type == IF_TYPE_SOFTWARE_LOOPBACK {
        return InterfaceKind::Loopback;
    }

    // A VPN can present itself as ethernet (TAP), ppp, or tunnel, so the
    // description check has to come before the type check.
    if VPN_MARKERS.iter().any(|m| haystack.contains(m)) {
        return InterfaceKind::Vpn;
    }
    if VIRTUAL_MARKERS.iter().any(|m| haystack.contains(m)) {
        return InterfaceKind::Virtual;
    }

    match if_type {
        IF_TYPE_ETHERNET_CSMACD => InterfaceKind::Ethernet,
        IF_TYPE_IEEE80211 => InterfaceKind::WiFi,
        IF_TYPE_WWANPP | IF_TYPE_WWANPP2 => InterfaceKind::Mobile,
        IF_TYPE_TUNNEL => InterfaceKind::Tunnel,
        IF_TYPE_PPP => InterfaceKind::Vpn,
        IF_TYPE_PROP_VIRTUAL => InterfaceKind::Virtual,
        _ => InterfaceKind::Other,
    }
}

/// The kind of a PPP adapter once its RAS connection's device type is
/// known (ENG-024). Windows gives a PPPoE broadband line and a VPN the same
/// adapter type, and the VPN's own name is often all `classify` has; the
/// device type is what separates them. PPPoE is a wired WAN link, bonded by
/// default like Ethernet. Everything else of type PPP stays what `classify`
/// said (a VPN, excluded by default): a VPN must never be taken for a WAN,
/// which would send traffic around it. `ras_device_type` is RAS's own word
/// (`RASDT_PPPoE` is "PPPoE"), any case.
pub fn with_ras(kind: InterfaceKind, if_type: u32, ras_device_type: Option<&str>) -> InterfaceKind {
    match ras_device_type {
        Some(t) if if_type == IF_TYPE_PPP && t.eq_ignore_ascii_case("pppoe") => InterfaceKind::Ethernet,
        _ => kind,
    }
}

/// What Windows' interface table (`GetIfTable2`, `MIB_IF_ROW2`) says about an
/// adapter beyond what `GetAdaptersAddresses` reports: whether a physical
/// device is behind it, and its physical medium.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdapterTraits {
    /// IANA ifType, as the interface table reports it.
    pub if_type: u32,
    /// `NDIS_PHYSICAL_MEDIUM` (`NdisPhysicalMediumBluetooth` is 10).
    pub physical_medium: u32,
    /// `InterfaceAndOperStatusFlags.HardwareInterface`.
    pub hardware: bool,
    /// `InterfaceAndOperStatusFlags.ConnectorPresent`.
    pub connector_present: bool,
}

/// Description markers of adapters that are never a link of their own to
/// offer for Multi-WAN, whatever their type says: the Wi-Fi Direct and Hosted
/// Network virtual adapters ride on the Wi-Fi card (ifType 71), and Bluetooth
/// PAN presents as Ethernet (ifType 6). A supplement to the interface table.
const NOT_MULTIWAN_MARKERS: &[&str] = &["wi-fi direct", "wifi direct", "hosted network", "bluetooth", "personal area network"];

/// Whether an adapter is a link of its own a user can bond for Multi-WAN:
/// Wi-Fi, Ethernet (USB Ethernet included), cellular (WWAN, and a USB modem or
/// tethered phone presenting as Ethernet/RNDIS) and a PPPoE line. Bluetooth
/// PAN, hypervisor and container switches, VPN/TAP/TUN adapters, loopback,
/// the Wi-Fi Direct and Hosted Network virtual adapters, Teredo/6to4/ISATAP
/// and other pseudo-adapters are not.
///
/// `traits` is the interface table's row for the adapter. Without one (the
/// table could not be read, or has no row for it) the answer is the kind's
/// alone: a link is never dropped only because metadata is missing.
pub fn is_multiwan_eligible(kind: InterfaceKind, description: &str, friendly_name: &str, traits: Option<&AdapterTraits>) -> bool {
    if !matches!(kind, InterfaceKind::Ethernet | InterfaceKind::WiFi | InterfaceKind::Mobile) {
        return false;
    }
    let Some(t) = traits else {
        return true;
    };
    if t.physical_medium == NDIS_PHYSICAL_MEDIUM_BLUETOOTH {
        return false;
    }
    let haystack = format!("{} {}", description.to_ascii_lowercase(), friendly_name.to_ascii_lowercase());
    if NOT_MULTIWAN_MARKERS.iter().any(|m| haystack.contains(m)) {
        return false;
    }
    // A PPPoE line is a WAN link with no hardware of its own (`with_ras`).
    if t.if_type == IF_TYPE_PPP {
        return kind == InterfaceKind::Ethernet;
    }
    matches!(t.if_type, IF_TYPE_ETHERNET_CSMACD | IF_TYPE_IEEE80211 | IF_TYPE_WWANPP | IF_TYPE_WWANPP2)
        && (t.hardware || t.connector_present)
}

/// Default metered guess for a link kind.
pub fn metered_hint(kind: InterfaceKind, description: &str) -> MeteredHint {
    let desc = description.to_ascii_lowercase();
    // A tethered phone usually enumerates as an RNDIS/NCM *ethernet* adapter,
    // so type alone would wrongly call it unmetered.
    const TETHER_MARKERS: &[&str] = &["rndis", "ncm ", "usb tethering", "mobile broadband"];
    if TETHER_MARKERS.iter().any(|m| desc.contains(m)) {
        return MeteredHint::LikelyMetered;
    }
    match kind {
        InterfaceKind::Mobile => MeteredHint::LikelyMetered,
        InterfaceKind::Ethernet | InterfaceKind::WiFi => MeteredHint::Unmetered,
        _ => MeteredHint::Unknown,
    }
}

/// Combine the type-based guess with Windows' connection cost, when Windows
/// has one for the adapter (`Some(true)`: fixed or variable cost, roaming, or
/// over its data limit).
///
/// Either source saying "metered" wins. Windows reports a USB-tethered phone
/// as an ordinary unrestricted Ethernet link, and the phone's data plan is
/// still what pays for it; a Wi-Fi network the user marked metered looks like
/// any other Wi-Fi adapter. Erring towards "metered" costs at most a question.
pub fn combine_metered(guess: MeteredHint, windows_says_metered: Option<bool>) -> MeteredHint {
    match (guess, windows_says_metered) {
        (_, Some(true)) | (MeteredHint::LikelyMetered, _) => MeteredHint::LikelyMetered,
        (_, Some(false)) => MeteredHint::Unmetered,
        (guess, None) => guess,
    }
}

// IANA ifType values as reported by GetAdaptersAddresses.
pub(crate) const IF_TYPE_ETHERNET_CSMACD: u32 = 6;
pub(crate) const IF_TYPE_PPP: u32 = 23;
pub(crate) const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;
pub(crate) const IF_TYPE_PROP_VIRTUAL: u32 = 53;
pub(crate) const IF_TYPE_IEEE80211: u32 = 71;
pub(crate) const IF_TYPE_TUNNEL: u32 = 131;
pub(crate) const IF_TYPE_WWANPP: u32 = 243;
pub(crate) const IF_TYPE_WWANPP2: u32 = 244;
// NDIS_PHYSICAL_MEDIUM (ntddndis.h).
pub(crate) const NDIS_PHYSICAL_MEDIUM_BLUETOOTH: u32 = 10;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pppoe_line_is_a_wan_link_and_every_other_ppp_stays_a_vpn() {
        // What Windows reports: a PPP adapter named after the connection.
        let base = classify(IF_TYPE_PPP, "Broadband Connection", "Broadband Connection");
        assert_eq!(base, InterfaceKind::Vpn, "without RAS's word a PPP adapter is taken for a VPN");
        assert_eq!(with_ras(base, IF_TYPE_PPP, Some("PPPoE")), InterfaceKind::Ethernet);
        assert_eq!(with_ras(base, IF_TYPE_PPP, Some("pppoe")), InterfaceKind::Ethernet);
        let miniport = classify(IF_TYPE_PPP, "WAN Miniport (PPPOE)", "Broadband");
        assert_eq!(with_ras(miniport, IF_TYPE_PPP, Some("PPPoE")), InterfaceKind::Ethernet);
        // A VPN stays a VPN whatever it is called.
        for (desc, ras) in [("Office", Some("vpn")), ("WAN Miniport (SSTP)", Some("vpn")), ("Office", None), ("Dial-up", Some("modem"))] {
            assert_eq!(with_ras(classify(IF_TYPE_PPP, desc, desc), IF_TYPE_PPP, ras), InterfaceKind::Vpn, "{desc} {ras:?}");
        }
        // Only an adapter of type PPP can be a PPPoE line.
        assert_eq!(with_ras(InterfaceKind::Vpn, 6, Some("PPPoE")), InterfaceKind::Vpn);
        assert_eq!(with_ras(InterfaceKind::Virtual, 6, Some("PPPoE")), InterfaceKind::Virtual);
    }

    #[test]
    fn real_adapters_from_this_machine() {
        // Exact strings reported by GetAdaptersAddresses on the dev machine.
        assert_eq!(
            classify(6, "Realtek Gaming GbE Family Controller", "Ethernet"),
            InterfaceKind::Ethernet
        );
        assert_eq!(
            classify(71, "Intel(R) Wireless-AC 9260 160MHz", "Wi-Fi"),
            InterfaceKind::WiFi
        );
        assert_eq!(
            classify(
                6,
                "Bluetooth Device (Personal Area Network)",
                "Bluetooth Network Connection"
            ),
            InterfaceKind::Virtual
        );
    }

    #[test]
    fn loopback_wins_over_description_markers() {
        // "Npcap Loopback Adapter" is in VIRTUAL_MARKERS; type must win.
        assert_eq!(
            classify(24, "Npcap Loopback Adapter", "Loopback"),
            InterfaceKind::Loopback
        );
    }

    #[test]
    fn vpn_presenting_as_ethernet_is_detected() {
        // TAP adapters report ifType 6 — type alone would call this Ethernet
        // and wrongly put it in the default bonding set.
        assert_eq!(
            classify(6, "TAP-Windows Adapter V9", "Ethernet 2"),
            InterfaceKind::Vpn
        );
        assert_eq!(
            classify(6, "WireGuard Tunnel", "wg0"),
            InterfaceKind::Vpn
        );
    }

    #[test]
    fn hypervisor_switch_is_virtual() {
        assert_eq!(
            classify(6, "Hyper-V Virtual Ethernet Adapter", "vEthernet (Default Switch)"),
            InterfaceKind::Virtual
        );
        assert_eq!(
            classify(6, "VirtualBox Host-Only Ethernet Adapter", "VirtualBox"),
            InterfaceKind::Virtual
        );
    }

    #[test]
    fn cellular_is_mobile_and_metered() {
        assert_eq!(classify(243, "Mobile Broadband Adapter", "Cellular"), InterfaceKind::Mobile);
        assert_eq!(
            metered_hint(InterfaceKind::Mobile, "Mobile Broadband Adapter"),
            MeteredHint::LikelyMetered
        );
    }

    #[test]
    fn tethered_phone_over_ethernet_is_flagged_metered() {
        // The kind is Ethernet, but the user is paying per megabyte.
        let kind = classify(6, "Samsung Mobile USB RNDIS Network Adapter", "Ethernet 3");
        assert_eq!(kind, InterfaceKind::Ethernet);
        assert_eq!(
            metered_hint(kind, "Samsung Mobile USB RNDIS Network Adapter"),
            MeteredHint::LikelyMetered
        );
    }

    #[test]
    fn plain_ethernet_is_unmetered() {
        assert_eq!(
            metered_hint(InterfaceKind::Ethernet, "Realtek Gaming GbE Family Controller"),
            MeteredHint::Unmetered
        );
    }

    #[test]
    fn windows_cost_and_the_type_guess_combine_towards_metered() {
        use MeteredHint::*;
        // Wi-Fi the user marked metered, or a phone's hotspot: only Windows knows.
        assert_eq!(combine_metered(metered_hint(InterfaceKind::WiFi, "Intel Wi-Fi 6"), Some(true)), LikelyMetered);
        // A USB tether Windows calls unrestricted is still the phone's data.
        assert_eq!(combine_metered(LikelyMetered, Some(false)), LikelyMetered);
        assert_eq!(combine_metered(Unmetered, Some(false)), Unmetered);
        assert_eq!(combine_metered(Unknown, Some(false)), Unmetered);
        // No answer from Windows leaves the guess alone.
        assert_eq!(combine_metered(Unmetered, None), Unmetered);
        assert_eq!(combine_metered(LikelyMetered, None), LikelyMetered);
    }
}
