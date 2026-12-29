// SPDX-License-Identifier: AGPL-3.0-only
import type { MessageKey } from '../i18n'
import type { CoreInterface } from '../tauri/contract'

/**
 * The adapters an ordinary user chooses among for Multi-WAN: genuine Wi-Fi,
 * Ethernet and Cellular (mobile broadband), each one separately, connected
 * and able to reach the internet. Listing a cellular adapter does not use
 * it: the metered-network policy still decides that.
 *
 * The type is the Core's (`kind`): Windows' own IANA ifType (6 Ethernet,
 * 71 Wi-Fi — USB adapters included — 243/244 mobile broadband), corrected by the Core where a driver
 * presents itself as Ethernet without being one (Bluetooth PAN, Hyper-V and
 * container switches, VPN TAP adapters are `virtual` or `vpn`). Loopback,
 * tunnels, WAN Miniports and pseudo-interfaces never appear, nor an adapter
 * that cannot reach the internet, nor one the Core does not offer for
 * Multi-WAN (`multiwan_eligible`: no hardware behind it, as the Wi-Fi Direct
 * and Hosted Network virtual adapters that report Wi-Fi's type, or a Bluetooth
 * medium). Nothing here reads an adapter's name.
 *
 * An adapter outside that set stays listed while a saved choice names it
 * (`keep`), so a setting in force is never hidden or changed by the filter.
 * This is presentation only: what the Core may use is its own policy.
 */
export const SELECTABLE_KINDS: readonly string[] = ['wifi', 'ethernet', 'mobile']

export function isSelectableAdapter(i: CoreInterface): boolean {
  return i.usable && i.multiwan_eligible && SELECTABLE_KINDS.includes(i.kind)
}

/**
 * The type to name beside an adapter the list does not offer but shows
 * (`keep`): its own, or "virtual" for one of a genuine type the Core does not
 * offer (a Wi-Fi Direct adapter is not "Wi-Fi" here).
 */
export function adapterKindKey(i: CoreInterface): MessageKey {
  if (SELECTABLE_KINDS.includes(i.kind) && !i.multiwan_eligible) return 'netx.kind.virtual'
  return ADAPTER_KIND[i.kind] ?? 'netx.kind.other'
}

export function selectableAdapters(list: readonly CoreInterface[], keep: (i: CoreInterface) => boolean = () => false): CoreInterface[] {
  return list.filter((i) => isSelectableAdapter(i) || keep(i))
}

/** A connected VPN tunnel (the Core's `vpn`: WireGuard, OpenVPN/TAP, a corporate client, a RAS VPN). */
export function isVpnAdapter(i: CoreInterface): boolean {
  return i.usable && i.kind === 'vpn'
}

/**
 * Connected VPNs are listed apart from the adapters, under their own "VPN"
 * heading, with why Multi-WAN does not bond them (GUI-092): each runs over
 * one of the adapters, so bonding it would count one line twice and add no
 * speed. Each can be excluded like an adapter, and chosen for one download by
 * hand; none is ever used by default. Other virtual adapters (switches,
 * Bluetooth, tunnels) stay out of the list; never one already listed.
 */
export function vpnAdapters(list: readonly CoreInterface[], listed: readonly CoreInterface[]): CoreInterface[] {
  return list.filter((i) => isVpnAdapter(i) && !listed.some((l) => l.id === i.id))
}

/** The adapter types the Core reports, as the interface names them. */
export const ADAPTER_KIND: Record<string, MessageKey> = {
  ethernet: 'netx.kind.ethernet',
  wifi: 'netx.kind.wifi',
  mobile: 'netx.kind.mobile',
  vpn: 'netx.kind.vpn',
  virtual: 'netx.kind.virtual',
  tunnel: 'netx.kind.tunnel',
  loopback: 'netx.kind.loopback'
}
