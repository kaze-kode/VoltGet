// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Advanced Settings — a download's Properties, as the Progress window's
 * footer opens it: the heading over the file's name, every section in a
 * vertical sidebar with its glyph, piece verification stated and never a
 * control, Check Files Again where the status allows it, and a Seeding
 * section that says which rule a torrent follows and where it is set.
 */
import { afterEach, describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { PropertiesWindow } from '../windows/PropertiesWindow'
import type { CoreTorrentSummary } from '../tauri/contract'
import type { DownloadItem } from '../tauri/store'

const MIB = 1024 * 1024

afterEach(() => {
  delete window.__VOLTGET_WINDOW__
})

const summary = (p: Partial<CoreTorrentSummary> = {}): CoreTorrentSummary => ({ phase: 'downloading', info_hash: 'ab'.repeat(20), uploaded_bytes: 50 * MIB, upload_bps: MIB, peers_connected: 4, peers_known: 9, seeded_secs: 0, ...p })
const torrent = (p: Partial<DownloadItem> = {}): DownloadItem => item({ id: 1, name: 'Ubuntu', protocol: 'bittorrent' as never, state: 'downloading', total: 100 * MIB, done: 40 * MIB, torrent: summary(), ...p })
const files = { torrent: { info_hash: 'ab'.repeat(20), files: [{ index: 0, path: 'a.iso', length: 100 * MIB, selected: true, priority: 'normal', downloaded_bytes: 40 * MIB }, { index: 1, path: 'b.txt', length: 10, selected: true, priority: 'normal', downloaded_bytes: 0 }], trackers: [], total_bytes: 100 * MIB, piece_length: MIB, uploaded_bytes: 0 } }

async function open(d: DownloadItem, extra = {}) {
  ipc.handlers.set('get_download', () => files)
  ipc.handlers.set('torrent_health', () => null)
  ipc.handlers.set('torrent_peers', () => [])
  ipc.handlers.set('torrent_trackers', () => [])
  window.__VOLTGET_WINDOW__ = { kind: 'properties', download: d.id, args: null }
  const r = await renderWith(<PropertiesWindow />, { view: view([d], extra) })
  await screen.findByRole('heading', { name: 'Advanced Settings' })
  return r
}

const section = (name: string) => fireEvent.click(screen.getByRole('tab', { name }))

describe('Advanced Settings', () => {
  it('is headed Advanced Settings over the file’s name, its sections a vertical list, each with its glyph', async () => {
    const { container } = await open(torrent())
    expect(container.querySelector('.props-name')!.textContent).toBe('Ubuntu')
    const list = screen.getByRole('tablist')
    expect(list.getAttribute('aria-orientation')).toBe('vertical')
    const tabs = within(list).getAllByRole('tab')
    expect(tabs.map((x) => x.textContent)).toEqual(['General', 'Transfer', 'Files', 'Peers', 'Trackers', 'Seeding', 'Health', 'History'])
    for (const x of tabs) expect(x.querySelector('svg.lucide'), x.textContent!).toBeTruthy()
    // The open section's own heading over its controls.
    expect(container.querySelector('.props-panel-title')!.textContent).toBe('General')
  })

  it('an HTTP download has no Seeding, Peers or Trackers section', async () => {
    await open(item({ id: 1, name: 'b.zip', state: 'downloading', total: 100, done: 10 }))
    const names = screen.getAllByRole('tab').map((x) => x.textContent)
    for (const n of ['Seeding', 'Peers', 'Trackers', 'Health']) expect(names).not.toContain(n)
  })

  it('piece verification is said as always on, and is not a control', async () => {
    await open(torrent())
    section('Files')
    const verify = (await screen.findByText('Piece verification: always on')).closest('.props-verify') as HTMLElement
    expect(within(verify).queryByRole('checkbox')).toBeNull()
    expect(within(verify).queryByRole('switch')).toBeNull()
    expect(verify.textContent).toContain('It cannot be turned off.')
  })

  it('Check Files Again waits while the torrent runs, says why, and is the Core’s recheck once it may', async () => {
    const { store } = await open(torrent())
    section('Files')
    const button = await screen.findByRole('button', { name: 'Check Files Again' })
    expect((button as HTMLButtonElement).disabled).toBe(true)
    expect(button.title).toBe('Available while the torrent is paused, has failed or has finished.')
    store.set(view([torrent({ state: 'paused', speed: 0 })]))
    await waitFor(() => expect((screen.getByRole('button', { name: 'Check Files Again' }) as HTMLButtonElement).disabled).toBe(false))
    fireEvent.click(screen.getByRole('button', { name: 'Check Files Again' }))
    await waitFor(() => expect(ipc.called('recheck_torrent')).toEqual([{ id: 1 }]))
  })

  it('Seeding: what it has given, the rule for every torrent, and Stop Seeding while it seeds', async () => {
    const seeding = torrent({ state: 'completed', done: 100 * MIB, torrent: summary({ phase: 'seeding', uploaded_bytes: 84 * MIB, seeded_secs: 600 }) })
    await open(seeding, { settings: { ...view([]).settings, seeding: { mode: 'ratio', ratio: 2, minutes: 60 } } })
    section('Seeding')
    const panel = screen.getByRole('tabpanel')
    expect(within(panel).getByText('0.84')).toBeTruthy()
    expect(within(panel).getByText('Seed until a share ratio · 2.00')).toBeTruthy()
    expect(within(panel).getByText('The rule for every torrent, set in Options.')).toBeTruthy()
    fireEvent.click(within(panel).getByRole('button', { name: 'Stop Seeding' }))
    await waitFor(() => expect(ipc.called('stop_seeding')).toEqual([{ id: 1 }]))
    expect(within(panel).queryByRole('button', { name: /pause seeding/i })).toBeNull()
  })

  it('a category’s own rule is the one it follows, and says so', async () => {
    const d = torrent({ state: 'completed', done: 100 * MIB, categoryId: 'video', torrent: summary({ phase: 'complete' }) })
    const v = view([d])
    const categories = v.categories.map((c) => (c.id === 'video' ? { ...c, torrent: { seed_mode: 'forever' as const } } : c))
    await open(d, { categories })
    section('Seeding')
    const panel = screen.getByRole('tabpanel')
    expect(within(panel).getByText('Keep seeding until I stop it')).toBeTruthy()
    expect(within(panel).getByText('The rule for the category “Video”, set in Options.')).toBeTruthy()
    // Finished and not seeding: Seed is offered, Stop Seeding is not.
    expect(within(panel).getByRole('button', { name: 'Seed' })).toBeTruthy()
    expect(within(panel).queryByRole('button', { name: 'Stop Seeding' })).toBeNull()
    // Where the rule is changed: the settings every torrent shares.
    fireEvent.click(within(panel).getByRole('button', { name: 'Change in Options…' }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'options', args: { focus: 'torrents' } } }))
  })
})

describe('Properties opened at a section (Torrent Tools)', () => {
  const at = async (d: DownloadItem, tab: string) => {
    ipc.handlers.set('get_download', () => files)
    ipc.handlers.set('torrent_health', () => null)
    ipc.handlers.set('torrent_peers', () => [])
    ipc.handlers.set('torrent_trackers', () => [])
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: d.id, args: { tab } }
    await renderWith(<PropertiesWindow />, { view: view([d]) })
    await screen.findByRole('heading', { name: 'Advanced Settings' })
  }

  it('a torrent opens at the section asked for', async () => {
    await at(torrent(), 'trackers')
    expect(screen.getByRole('tab', { selected: true }).textContent).toBe('Trackers')
  })

  it('a direct download asked for a torrent section shows its own General, never a torrent one', async () => {
    await at(item({ id: 1, name: 'b.zip', state: 'paused', total: 100, done: 10 }), 'trackers')
    expect(screen.getByRole('tab', { selected: true }).textContent).toBe('General')
    for (const n of ['Seeding', 'Peers', 'Trackers', 'Files']) expect(screen.queryByRole('tab', { name: n }), n).toBeNull()
  })
})
