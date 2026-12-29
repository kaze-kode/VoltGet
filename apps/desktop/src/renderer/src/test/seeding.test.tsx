// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Seeding in the windows: a finished torrent sharing with peers reads as
 * Seeding, offers Stop Seeding; a finished torrent offers Seed and Check
 * Files Again; a plain download offers neither; Options sets the rule.
 */
import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { allows, statusOf } from '../model/status'
// Options › Torrents: the settings every torrent shares (once in Downloads).
import { TorrentsPanel } from '../windows/OptionsPanels'
import { EMPTY_VIEW } from '../tauri/store'
import type { CoreTorrentSummary, TorrentPhase } from '../tauri/contract'

const live = (phase: TorrentPhase, extra: Partial<CoreTorrentSummary> = {}): CoreTorrentSummary => ({
  phase,
  info_hash: '4d479660992273955aa9d4dd047eb04f80164d9a',
  uploaded_bytes: 0,
  upload_bps: 0,
  peers_connected: 0,
  peers_known: 0,
  ...extra
})

const finished = (phase: TorrentPhase) => item({ id: 1, protocol: 'bittorrent', name: 'Show', state: 'completed', total: 10, done: 10, torrent: live(phase) })

describe('seeding', () => {
  it('a finished torrent sharing with peers is Seeding, and can be stopped', () => {
    const d = finished('seeding')
    expect(statusOf(d)).toBe('seeding')
    expect(allows(d, 'stopSeeding')).toBe(true)
    expect(allows(d, 'seed')).toBe(false)
    // Not while it is sharing.
    expect(allows(d, 'recheck')).toBe(false)
  })

  it('a finished torrent can be seeded or checked again; a plain download cannot', () => {
    const d = finished('complete')
    expect(statusOf(d)).toBe('completed')
    expect(allows(d, 'seed')).toBe(true)
    expect(allows(d, 'recheck')).toBe(true)
    const plain = item({ id: 2, state: 'completed', total: 10, done: 10 })
    expect(allows(plain, 'seed')).toBe(false)
    expect(allows(plain, 'recheck')).toBe(false)
    // A paused torrent can be checked again, not seeded.
    const paused = item({ id: 3, protocol: 'bittorrent', state: 'paused', torrent: live('downloading') })
    expect(allows(paused, 'recheck')).toBe(true)
    expect(allows(paused, 'seed')).toBe(false)
  })

  it('Options sets what a torrent does when it finishes, stop by default', async () => {
    await renderWith(<TorrentsPanel />, { view: view([], { settings: { ...EMPTY_VIEW.settings } }) })
    const after = screen.getByLabelText('When a torrent finishes') as HTMLSelectElement
    expect(after.value).toBe('stop')
    fireEvent.change(after, { target: { value: 'ratio' } })
    await waitFor(() => expect(ipc.called('set_seeding_policy')).toEqual([{ policy: { mode: 'ratio', ratio: 1, minutes: 60 } }]))
  })

  it('the ratio is sent when the field is left', async () => {
    await renderWith(<TorrentsPanel />, { view: view([], { settings: { ...EMPTY_VIEW.settings, seeding: { mode: 'ratio', ratio: 1, minutes: 60 } } }) })
    const ratio = screen.getByLabelText('Share ratio')
    fireEvent.change(ratio, { target: { value: '2.5' } })
    fireEvent.blur(ratio)
    await waitFor(() => expect(ipc.called('set_seeding_policy')).toEqual([{ policy: { mode: 'ratio', ratio: 2.5, minutes: 60 } }]))
  })

  it('a finished torrent waiting for a seeding slot says so, and Stop Seeding takes it out of the line', () => {
    const d = item({ id: 1, protocol: 'bittorrent', name: 'Show', state: 'completed', total: 10, done: 10, torrent: live('complete', { seed_waiting: true }) })
    expect(statusOf(d)).toBe('seedWaiting')
    expect(allows(d, 'stopSeeding')).toBe(true)
    expect(allows(d, 'seed')).toBe(false)
    expect(allows(d, 'recheck')).toBe(false)
  })

  it('how many seed at once is asked only when torrents seed, and empty means no limit', async () => {
    const r = await renderWith(<TorrentsPanel />, { view: view([], { settings: { ...EMPTY_VIEW.settings } }) })
    expect(screen.queryByLabelText('Torrents seeding at once')).toBeNull()
    r.unmount()
    const s = await renderWith(<TorrentsPanel />, { view: view([], { settings: { ...EMPTY_VIEW.settings, seeding: { mode: 'forever', ratio: 1, minutes: 60 } } }) })
    const field = screen.getByLabelText('Torrents seeding at once') as HTMLInputElement
    expect(field.value).toBe('')
    fireEvent.change(field, { target: { value: '3' } })
    fireEvent.blur(field)
    await waitFor(() => expect(ipc.called('set_seeding_policy')).toEqual([{ policy: { mode: 'forever', ratio: 1, minutes: 60, max_active: 3 } }]))
    s.unmount()
    await renderWith(<TorrentsPanel />, { view: view([], { settings: { ...EMPTY_VIEW.settings, seeding: { mode: 'forever', ratio: 1, minutes: 60, max_active: 3 } } }) })
    const set = screen.getByLabelText('Torrents seeding at once') as HTMLInputElement
    expect(set.value).toBe('3')
    fireEvent.change(set, { target: { value: '' } })
    fireEvent.blur(set)
    await waitFor(() => expect(ipc.called('set_seeding_policy')).toContainEqual({ policy: { mode: 'forever', ratio: 1, minutes: 60, max_active: null } }))
  })

  it('port forwarding is off unless turned on, and is sent when changed', async () => {
    const r = await renderWith(<TorrentsPanel />, { view: view([], { settings: { ...EMPTY_VIEW.settings } }) })
    const box = screen.getByRole('checkbox', { name: /Forward the torrent port on my router/ }) as HTMLInputElement
    expect(box.checked).toBe(false)
    fireEvent.click(box)
    await waitFor(() => expect(ipc.called('set_torrent_port_forwarding')).toEqual([{ on: true }]))
    r.unmount()
    await renderWith(<TorrentsPanel />, { view: view([], { settings: { ...EMPTY_VIEW.settings, torrent_port_forwarding: true } }) })
    expect((screen.getByRole('checkbox', { name: /Forward the torrent port on my router/ }) as HTMLInputElement).checked).toBe(true)
  })

  it('shows the port in use and what the router said about it', async () => {
    ipc.handlers.set('torrent_port_status', () => ({
      listen_port: 51413,
      configured_port: null,
      forwarding_requested: true,
      answers: [
        { protocol: 'upnp', mapped_port: 51413, error: null },
        { protocol: 'natpmp', mapped_port: null, error: 'no gateway found' }
      ]
    }))
    await renderWith(<TorrentsPanel />, { view: view([], { settings: { ...EMPTY_VIEW.settings, torrent_port_forwarding: true } }) })
    expect(await screen.findByText(/Torrents listen on port 51413 now\./)).toBeTruthy()
    expect(screen.getByText(/Your router forwards it \(UPnP, port 51413\)\./)).toBeTruthy()
    expect(screen.getByText(/Not forwarded \(NAT-PMP: no gateway found\)\./)).toBeTruthy()
  })

  it('says a taken port was replaced, and that the port opens with the first torrent', async () => {
    ipc.handlers.set('torrent_port_status', () => ({ listen_port: 50000, configured_port: 6881, forwarding_requested: false, answers: [] }))
    const r = await renderWith(<TorrentsPanel />, { view: view([], { settings: { ...EMPTY_VIEW.settings, torrent_listen_port: 6881 } }) })
    expect(await screen.findByText(/Port 6881 was in use, so port 50000 is used\./)).toBeTruthy()
    expect(screen.queryByText(/Your router forwards|Not forwarded|Asking your router/)).toBeNull()
    r.unmount()
    // The port asked for is the one in use: said plainly.
    ipc.handlers.set('torrent_port_status', () => ({ listen_port: 6881, configured_port: 6881, forwarding_requested: false, answers: [] }))
    const same = await renderWith(<TorrentsPanel />, { view: view([], { settings: { ...EMPTY_VIEW.settings, torrent_listen_port: 6881 } }) })
    expect(await screen.findByText(/Torrents listen on port 6881 now\./)).toBeTruthy()
    expect(screen.queryByText(/was in use/)).toBeNull()
    same.unmount()
    ipc.handlers.set('torrent_port_status', () => null)
    await renderWith(<TorrentsPanel />, { view: view([], { settings: { ...EMPTY_VIEW.settings } }) })
    expect(await screen.findByText('The port opens when the first torrent starts.')).toBeTruthy()
  })

  it('a fixed listening port is sent, and an empty one means a new port each start', async () => {
    const r = await renderWith(<TorrentsPanel />, { view: view([], { settings: { ...EMPTY_VIEW.settings } }) })
    const field = screen.getByLabelText('Listening port') as HTMLInputElement
    expect(field.placeholder).toBe('New each start')
    fireEvent.change(field, { target: { value: '60000' } })
    fireEvent.blur(field)
    await waitFor(() => expect(ipc.called('set_torrent_listen_port')).toEqual([{ port: 60000 }]))
    r.unmount()
    await renderWith(<TorrentsPanel />, { view: view([], { settings: { ...EMPTY_VIEW.settings, torrent_listen_port: 60000 } }) })
    const fixed = screen.getByLabelText('Listening port') as HTMLInputElement
    expect(fixed.value).toBe('60000')
    fireEvent.change(fixed, { target: { value: '' } })
    fireEvent.blur(fixed)
    await waitFor(() => expect(ipc.called('set_torrent_listen_port')).toContainEqual({ port: null }))
  })
})

describe('a torrent upload limit', () => {
  it('Properties sends it, and names the default after the global limit', async () => {
    const { PropertiesWindow } = await import('../windows/PropertiesWindow')
    const d = item({ id: 7, protocol: 'bittorrent', name: 'Show', state: 'downloading', total: 10, done: 5, torrent: live('downloading') })
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 7, args: { tab: 'peers' } }
    await renderWith(<PropertiesWindow />, { view: view([d]) })
    const peers = screen.queryByRole('tab', { name: 'Peers' })
    if (peers) fireEvent.click(peers)
    const select = (await screen.findByDisplayValue('Same as all uploads')) as HTMLSelectElement
    fireEvent.change(select, { target: { value: String(1024 * 1024) } })
    await waitFor(() => expect(ipc.called('set_torrent_upload_limit')).toEqual([{ id: 7, bytesPerSec: 1024 * 1024 }]))
    // It applies at once (the Core tells a running or seeding torrent), so no
    // "next time it starts" note.
    expect(screen.queryByText('Applies the next time it starts.')).toBeNull()
  })
})
