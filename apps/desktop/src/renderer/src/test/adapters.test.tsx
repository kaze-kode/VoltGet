// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Multi-WAN controls: the per-link inspector and a download's adapter policy
 * in Properties › Network, and the global "use this adapter" switch in
 * Options › Connections. Each reaches the Core with its own command.
 */
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { PROPERTY_TABS, type TabProps } from '../windows/PropertiesWindow'
// The adapters are on Options › Networks (audit §19.3).
import { NetworksPanel as ConnectionsPanel } from '../windows/OptionsPanels'
import { QuotasPanel } from '../windows/QuotasPanel'
import { NetworkWindow } from '../windows/NetworkWindow'
import { useI18n } from '../i18n'
import { EMPTY_VIEW } from '../tauri/store'
import type { CoreDetails, CoreInterface } from '../tauri/contract'

const nic = (id: number, name: string, metered = 'unmetered'): CoreInterface => ({
  id,
  name,
  description: name,
  kind: 'ethernet',
  is_up: true,
  usable: true,
  eligible_by_default: true,
  multiwan_eligible: true,
  ipv4: [`192.168.${id}.2`],
  ipv6: [],
  unusable_reason: null,
  metered,
  link_speed_bps: null
})

const interfaces = [nic(11, 'Ethernet'), nic(12, 'Wi-Fi'), nic(13, 'Phone', 'likely_metered')]

const running = item({
  id: 7,
  name: 'big.iso',
  state: 'downloading',
  sources: [
    { interfaceId: 11, name: 'Ethernet', localIp: '192.168.11.2', speed: 4_000_000, bytes: 50_000_000, connections: 8, state: 'healthy', target: 12, errors: 1, failovers: 0, rejoins: 0 },
    { interfaceId: 12, name: 'Wi-Fi', localIp: '192.168.12.2', speed: 0, bytes: 9_000_000, connections: 0, state: 'excluded', target: 0, errors: 0, failovers: 1, rejoins: 1 }
  ]
})

function details(policy: CoreDetails['interface_policy']): CoreDetails {
  return { summary: {} as CoreDetails['summary'], per_interface: [], multi_link_active: true, multi_link_reason: null, interface_policy: policy } as unknown as CoreDetails
}

function NetworkTab({ d, det }: { d: typeof running; det: CoreDetails }): JSX.Element {
  const { t } = useI18n()
  const tab = PROPERTY_TABS.find((x) => x.id === 'network')!
  const props: TabProps = { d, details: det, view: view([d], { interfaces }), samples: [], events: [], t, locale: 'en' }
  return <>{tab.render(props)}</>
}

describe('Properties › Network: the link inspector', () => {
  it('shows each link’s state, address, connections against target, errors and failovers', async () => {
    await renderWith(<NetworkTab d={running} det={details({ allowed: [], exclude_metered: false })} />, { view: view([running], { interfaces }) })
    expect(await screen.findByText('Healthy')).toBeTruthy()
    expect(screen.getByText('Excluded')).toBeTruthy()
    expect(screen.getByText('192.168.11.2')).toBeTruthy()
    expect(screen.getByText('8 / 12')).toBeTruthy()
    expect(screen.getByText('1 / 1')).toBeTruthy()
  })
})

describe('Properties › Network: adapters for this download', () => {
  it('pins to one adapter and excludes another with one Core command', async () => {
    await renderWith(<NetworkTab d={running} det={details({ allowed: [], exclude_metered: false })} />, { view: view([running], { interfaces }) })
    const apply = screen.getByRole('button', { name: 'Apply' }) as HTMLButtonElement
    expect(apply.disabled).toBe(true)
    fireEvent.change(screen.getByLabelText('Adapters for this download'), { target: { value: '11' } })
    fireEvent.click(screen.getByRole('checkbox', { name: /Phone/ }))
    fireEvent.click(apply)
    await waitFor(() => expect(ipc.called('set_download_interfaces')).toHaveLength(1))
    expect(ipc.called('set_download_interfaces')[0]).toEqual({ id: 7, policy: { allowed: [], exclude_metered: false, excluded: [13], pinned: 11 } })
    expect(await screen.findByText('Adapters updated')).toBeTruthy()
  })

  it('shows the saved pin and exclusions, and the pinned adapter cannot also be excluded', async () => {
    await renderWith(<NetworkTab d={running} det={details({ allowed: [], exclude_metered: false, excluded: [13], pinned: 12 })} />, { view: view([running], { interfaces }) })
    expect((screen.getByLabelText('Adapters for this download') as HTMLSelectElement).value).toBe('12')
    expect((screen.getByRole('checkbox', { name: /Phone/ }) as HTMLInputElement).checked).toBe(true)
    expect((screen.getByRole('checkbox', { name: /Wi-Fi/ }) as HTMLInputElement).disabled).toBe(true)
    // Back to automatic.
    fireEvent.change(screen.getByLabelText('Adapters for this download'), { target: { value: 'auto' } })
    fireEvent.click(screen.getByRole('button', { name: 'Apply' }))
    await waitFor(() => expect(ipc.called('set_download_interfaces')[0]).toEqual({ id: 7, policy: { allowed: [], exclude_metered: false, excluded: [13], pinned: null } }))
  })
})

// ── Owner Final Refinement §3: Wi-Fi, Ethernet and Cellular ─────────────────
// Adapters as the Core reports them: `kind` is Windows' IANA ifType, corrected
// by the Core (Bluetooth PAN reports ifType 6 but is `virtual`).
const nicOf = (id: number, name: string, kind: string, over: Partial<CoreInterface> = {}): CoreInterface => ({
  ...nic(id, name),
  description: `${name} adapter`,
  kind,
  eligible_by_default: ['ethernet', 'wifi', 'mobile'].includes(kind),
  multiwan_eligible: ['ethernet', 'wifi', 'mobile'].includes(kind),
  ...over
})
const down = { is_up: false, usable: false, eligible_by_default: false, ipv4: [], unusable_reason: 'down' }
const wifi = nicOf(21, 'Wi-Fi', 'wifi')
const ethernet = nicOf(22, 'Ethernet', 'ethernet')
const usbWifi = nicOf(23, 'Wi-Fi 2', 'wifi', { description: 'TP-Link Wireless USB Adapter' })
const usbEthernet = nicOf(24, 'Ethernet 3', 'ethernet', { description: 'Realtek USB GbE Family Controller' })
const cellular = nicOf(25, 'Cellular', 'mobile', { description: 'Generic Mobile Broadband Adapter', metered: 'likely_metered' })
const cellular2 = nicOf(26, 'Cellular 2', 'mobile', { description: 'Qualcomm Snapdragon X55 5G', metered: 'likely_metered' })
// What Windows lists beside them; the PC this was written on has each of these.
const noise = [
  nicOf(31, 'Bluetooth Network Connection', 'virtual', { description: 'Bluetooth Device (Personal Area Network)' }),
  nicOf(32, 'Loopback Pseudo-Interface 1', 'loopback', { usable: false }),
  nicOf(33, 'vEthernet (Default Switch)', 'virtual', { description: 'Hyper-V Virtual Ethernet Adapter' }),
  nicOf(34, 'NordLynx', 'vpn'),
  nicOf(35, 'Teredo Tunneling Pseudo-Interface', 'tunnel'),
  nicOf(36, 'Local Area Connection* 8', 'other', { description: 'WAN Miniport (IP)' }),
  // Windows reports Wi-Fi Direct as ifType 71 (Wi-Fi); it never has a gateway, so it is not usable.
  nicOf(37, 'Local Area Connection* 1', 'wifi', { ...down, multiwan_eligible: false, description: 'Microsoft Wi-Fi Direct Virtual Adapter' })
]
const connections = (interfaces: CoreInterface[], excluded: number[] = []) =>
  view([], { interfaces, settings: { ...EMPTY_VIEW.settings, acceleration: 'automatic' as const, default_interfaces: { allowed: [], exclude_metered: false, excluded } } })
const named = (boxes: HTMLElement[]): string[] => boxes.map((c) => c.getAttribute('aria-label')!.replace(/^Use (.*) for downloads$/, '$1'))
/** The adapters offered for Multi-WAN; connected VPNs are listed apart (`vpnListed`). */
const listed = (): string[] => named(screen.queryAllByRole('checkbox', { name: /^Use .* for downloads$/ }).filter((c) => !c.closest('.adapter-group')))
const vpnListed = (): string[] => named(screen.queryAllByRole('checkbox', { name: /^Use .* for downloads$/ }).filter((c) => !!c.closest('.adapter-group')))

describe('Multi-WAN selection shows genuine Wi-Fi, Ethernet and Cellular adapters only', () => {
  it('Wi-Fi only, Ethernet only, Cellular only, and together — by the Core’s adapter type, never by name', async () => {
    for (const [one, name] of [[wifi, 'Wi-Fi'], [ethernet, 'Ethernet'], [cellular, 'Cellular']] as const) {
      const r = await renderWith(<ConnectionsPanel />, { view: connections([one, ...noise]) })
      expect(listed()).toEqual([name])
      r.unmount()
    }
    // A name that says Ethernet is not what decides: the Hyper-V switch is "vEthernet", the type is virtual.
    await renderWith(<ConnectionsPanel />, { view: connections([...noise, ethernet, wifi, cellular]) })
    expect(listed()).toEqual(['Ethernet', 'Wi-Fi', 'Cellular'])
  })

  it('every genuine adapter separately — two of a type, USB Wi-Fi and USB Ethernet included — and none of Bluetooth, loopback, virtual switches, VPNs, tunnels, WAN Miniports or Wi-Fi Direct', async () => {
    await renderWith(<ConnectionsPanel />, { view: connections([...noise, wifi, usbWifi, ethernet, usbEthernet, cellular, cellular2]) })
    expect(listed()).toEqual(['Wi-Fi', 'Wi-Fi 2', 'Ethernet', 'Ethernet 3', 'Cellular', 'Cellular 2'])
    for (const n of noise.filter((x) => x.kind !== 'vpn')) expect(screen.queryByText(n.name), n.name).toBeNull()
  })

  it('connected VPNs are listed under their own heading, the reason Multi-WAN does not bond them beside their boxes, and can be excluded like an adapter', async () => {
    await renderWith(<ConnectionsPanel />, { view: connections([...noise, wifi, nicOf(38, 'Office VPN', 'vpn', { usable: false })]) })
    expect(listed()).toEqual(['Wi-Fi'])
    expect(vpnListed()).toEqual(['NordLynx'])
    const group = screen.getByRole('group', { name: 'VPN' })
    const box = within(group).getByRole('checkbox', { name: 'Use NordLynx for downloads' }) as HTMLInputElement
    expect(box.checked).toBe(true)
    // The reason is in the group and describes each of its boxes: ticked means
    // a download may choose it, not that it is bonded.
    const note = within(group).getByText('Not used for Multi-WAN: it runs over another connection, so it adds no speed.')
    expect(box.getAttribute('aria-describedby')).toBe(note.id)
    expect(group.textContent).not.toMatch(/VPN-only|kill switch/i)
    // Not connected: not shown.
    expect(screen.queryByText('Office VPN')).toBeNull()
    // A VPN is not an adapter in use: Wi-Fi is still the last one, and stays ticked.
    expect((screen.getByRole('checkbox', { name: 'Use Wi-Fi for downloads' }) as HTMLInputElement).disabled).toBe(true)
    expect(ipc.called('set_interface_policy')).toHaveLength(0)
    fireEvent.click(box)
    await waitFor(() => expect(ipc.called('set_interface_policy')).toHaveLength(1))
    expect(ipc.called('set_interface_policy')[0]).toEqual({ policy: { allowed: [], exclude_metered: false, excluded: [34], pinned: null } })
  })

  it('a cellular adapter is shown as metered and listing it changes nothing: no command, the metered policy as it was', async () => {
    const settings = { ...EMPTY_VIEW.settings, acceleration: 'automatic' as const, metered_networks: 'ask' as const, default_interfaces: { allowed: [], exclude_metered: false, excluded: [] } }
    await renderWith(<ConnectionsPanel />, { view: view([], { interfaces: [wifi, cellular], settings }) })
    expect(screen.getByRole('checkbox', { name: 'Use Cellular for downloads' }).closest('label')!.textContent).toBe('Cellular · metered')
    expect((screen.getByLabelText('Metered networks') as HTMLSelectElement).value).toBe('ask')
    expect(ipc.called('set_interface_policy')).toHaveLength(0)
    expect(ipc.called('set_metered_networks')).toHaveLength(0)
  })

  it('a disconnected adapter is not offered, of any type; with none connected the list says so truthfully', async () => {
    const a = await renderWith(<ConnectionsPanel />, { view: connections([nicOf(41, 'Ethernet', 'ethernet', down), nicOf(42, 'Cellular', 'mobile', down), wifi]) })
    expect(listed()).toEqual(['Wi-Fi'])
    a.unmount()
    await renderWith(<ConnectionsPanel />, { view: connections([nicOf(41, 'Ethernet', 'ethernet', down), nicOf(42, 'Cellular', 'mobile', down), ...noise]) })
    expect(listed()).toEqual([])
    expect(screen.getByText('No network connection is available.')).toBeTruthy()
  })

  it('an adapter of a genuine type the Core does not offer is not listed, even connected; a saved “never use” on one shows it as virtual', async () => {
    // What the Core reports from Windows' interface table: no hardware behind
    // the Wi-Fi Direct and Hosted Network adapters (ifType 71, so `wifi`), a
    // Bluetooth medium behind a PAN adapter a driver calls Ethernet. Connected
    // and routed here, so only `multiwan_eligible` keeps them out.
    const virtualWifi = nicOf(51, 'Local Area Connection* 2', 'wifi', { multiwan_eligible: false, eligible_by_default: false, description: 'Microsoft Wi-Fi Direct Virtual Adapter #2' })
    const hosted = nicOf(52, 'Local Area Connection* 12', 'wifi', { multiwan_eligible: false, eligible_by_default: false, description: 'Microsoft Hosted Network Virtual Adapter' })
    const pan = nicOf(53, 'Ethernet 8', 'ethernet', { multiwan_eligible: false, eligible_by_default: false, description: 'Generic PAN Device' })
    const a = await renderWith(<ConnectionsPanel />, { view: connections([virtualWifi, hosted, pan, wifi, usbEthernet, cellular]) })
    expect(listed()).toEqual(['Wi-Fi', 'Ethernet 3', 'Cellular'])
    for (const n of [virtualWifi, hosted, pan]) expect(screen.queryByText(n.name), n.description).toBeNull()
    a.unmount()
    await renderWith(<ConnectionsPanel />, { view: connections([virtualWifi, wifi, ethernet], [virtualWifi.id]) })
    expect(listed()).toEqual(['Local Area Connection* 2', 'Wi-Fi', 'Ethernet'])
    expect(screen.getByRole('checkbox', { name: 'Use Local Area Connection* 2 for downloads' }).closest('label')!.textContent).toContain('Local Area Connection* 2 · Virtual')
    expect(ipc.called('set_interface_policy')).toHaveLength(0)
  })

  it('a saved “never use” for an adapter the list no longer offers stays in view, named by type, and in force when another changes', async () => {
    const vpn = noise.find((n) => n.kind === 'vpn')!
    const gone = 99 // an adapter excluded once, no longer present at all
    await renderWith(<ConnectionsPanel />, { view: connections([wifi, ethernet, cellular, ...noise], [vpn.id, gone]) })
    expect(listed()).toEqual(['Wi-Fi', 'Ethernet', 'Cellular'])
    expect(vpnListed()).toEqual(['NordLynx'])
    const kept = screen.getByRole('checkbox', { name: 'Use NordLynx for downloads' }) as HTMLInputElement
    expect(kept.checked).toBe(false)
    expect(kept.closest('[role="group"]')!.getAttribute('aria-labelledby')).toBe('opt-vpn-head')
    // Genuine adapters carry no type note.
    for (const n of ['Wi-Fi', 'Cellular']) expect(screen.getByRole('checkbox', { name: `Use ${n} for downloads` }).closest('label')!.textContent).not.toMatch(/· (Wi-Fi|Mobile broadband)/)
    fireEvent.click(screen.getByRole('checkbox', { name: 'Use Wi-Fi for downloads' }))
    await waitFor(() => expect(ipc.called('set_interface_policy')).toHaveLength(1))
    // Both saved exclusions survive, the hidden and the absent one, untouched.
    expect(ipc.called('set_interface_policy')[0]).toEqual({ policy: { allowed: [], exclude_metered: false, excluded: [vpn.id, gone, wifi.id], pinned: null } })
  })

  it('Properties › Network: the same adapters to pin or exclude; a saved pin on a VPN stays shown and selected', async () => {
    const all = [wifi, ethernet, usbEthernet, cellular, ...noise]
    const vpn = noise.find((n) => n.kind === 'vpn')!
    const det = details({ allowed: [], exclude_metered: false, pinned: vpn.id, excluded: [] })
    const Tab = (): JSX.Element => {
      const { t } = useI18n()
      const tab = PROPERTY_TABS.find((x) => x.id === 'network')!
      return <>{tab.render({ d: running, details: det, view: view([running], { interfaces: all }), samples: [], events: [], t, locale: 'en' })}</>
    }
    await renderWith(<Tab />, { view: view([running], { interfaces: all }) })
    const mode = screen.getByLabelText('Adapters for this download') as HTMLSelectElement
    expect(mode.value).toBe(String(vpn.id))
    expect(Array.from(mode.options).map((o) => o.textContent)).toEqual(['Automatic: every allowed adapter', 'Only Wi-Fi', 'Only Ethernet', 'Only Ethernet 3', 'Only Cellular', 'Only NordLynx'])
    const never = screen.getByRole('group', { name: 'Never use for this download' })
    expect(within(never).getAllByRole('checkbox').map((c) => c.closest('label')!.textContent)).toEqual(['Wi-Fi', 'Ethernet', 'Ethernet 3', 'Cellular · Likely metered', 'NordLynx · VPN'])
  })

  it('Properties › Network: a connected VPN can be chosen for this download, named as a VPN, without a saved pin', async () => {
    const all = [wifi, ethernet, ...noise]
    const det = details({ allowed: [], exclude_metered: false, pinned: null, excluded: [] })
    const Tab = (): JSX.Element => {
      const { t } = useI18n()
      const tab = PROPERTY_TABS.find((x) => x.id === 'network')!
      return <>{tab.render({ d: running, details: det, view: view([running], { interfaces: all }), samples: [], events: [], t, locale: 'en' })}</>
    }
    await renderWith(<Tab />, { view: view([running], { interfaces: all }) })
    const mode = screen.getByLabelText('Adapters for this download') as HTMLSelectElement
    expect(Array.from(mode.options).map((o) => o.textContent)).toEqual(['Automatic: every allowed adapter', 'Only Wi-Fi', 'Only Ethernet', 'Only NordLynx'])
    const never = screen.getByRole('group', { name: 'Never use for this download' })
    expect(within(never).getAllByRole('checkbox').map((c) => c.closest('label')!.textContent)).toEqual(['Wi-Fi', 'Ethernet', 'NordLynx · VPN'])
  })

  it('Quotas suggests the same adapter names; a saved quota keeps its own', async () => {
    ipc.handlers.set('quotas', () => [])
    await renderWith(<QuotasPanel />, { view: view([], { interfaces: [...noise, wifi, ethernet, cellular] }) })
    fireEvent.click(await screen.findByRole('button', { name: 'Add Quota' }))
    fireEvent.change(screen.getByLabelText('Covers'), { target: { value: 'adapter' } })
    const input = screen.getByLabelText('Adapter') as HTMLInputElement
    expect(input.value).toBe('Wi-Fi')
    expect(Array.from(document.querySelectorAll('#q-adapters option')).map((o) => o.getAttribute('value'))).toEqual(['Wi-Fi', 'Ethernet', 'Cellular'])
  })

  it('Arabic: the same adapters, each Windows name kept as it is and isolated in the right-to-left text', async () => {
    await renderWith(<ConnectionsPanel />, { view: connections([...noise, wifi, usbEthernet, cellular]), locale: 'ar' })
    const names = Array.from(document.querySelectorAll('.plain-list label > bdi')).map((b) => b.textContent)
    expect(names).toEqual(['Wi-Fi', 'Ethernet 3', 'Cellular', 'NordLynx'])
    // The Arabic interface around them (the window's direction is boot.ts's, checked in the real app).
    const ar = JSON.parse(readFileSync(resolve(__dirname, '../i18n/locales/ar.json'), 'utf8')) as Record<string, string>
    expect(screen.getByText(ar['options.connections.neverHelp'])).toBeTruthy()
    expect(screen.getByRole('checkbox', { name: ar['options.connections.useAdapter'].replace('{name}', 'Wi-Fi') })).toBeTruthy()
  })
})

describe('Network diagnostics keeps every adapter Windows reports', () => {
  it('lists Bluetooth, virtual, VPN, tunnel, loopback and Wi-Fi Direct with the genuine ones', async () => {
    const all = [wifi, ethernet, cellular, ...noise]
    ipc.handlers.set('list_interfaces', () => all)
    await renderWith(<NetworkWindow />, { view: view([], { interfaces: all }) })
    const table = await screen.findByRole('table', { name: 'Network adapters' })
    for (const n of all) expect(within(table).getAllByText(n.name).length, n.name).toBeGreaterThan(0)
  })
})

describe('Options › Connections: adapters every download may use', () => {
  it('unticking an adapter excludes it for every download, and ticking brings it back', async () => {
    const settings = { ...EMPTY_VIEW.settings, acceleration: 'automatic' as const, default_interfaces: { allowed: [], exclude_metered: false, excluded: [12] } }
    await renderWith(<ConnectionsPanel />, { view: view([], { interfaces, settings }) })
    const wifi = screen.getByRole('checkbox', { name: 'Use Wi-Fi for downloads' }) as HTMLInputElement
    expect(wifi.checked).toBe(false)
    fireEvent.click(screen.getByRole('checkbox', { name: 'Use Ethernet for downloads' }))
    await waitFor(() => expect(ipc.called('set_interface_policy')).toHaveLength(1))
    expect(ipc.called('set_interface_policy')[0]).toEqual({ policy: { allowed: [], exclude_metered: false, excluded: [12, 11], pinned: null } })
    fireEvent.click(wifi)
    await waitFor(() => expect(ipc.called('set_interface_policy')).toHaveLength(2))
    expect(ipc.called('set_interface_policy')[1]).toEqual({ policy: { allowed: [], exclude_metered: false, excluded: [], pinned: null } })
  })
})
