// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The torrent tools added in S11/S12, in the windows (Torrent program S13):
 * which command each control sends and what is shown of what the Core says.
 * That the tools work is tested against real swarms in the Rust suites.
 */
import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc, windowApi } from './setup'
import { item, renderWith, view } from './harness'
import { PropertiesWindow } from '../windows/PropertiesWindow'
import { RssWindow } from '../windows/RssWindow'
import { CreatorWindow } from '../windows/CreatorWindow'
import { cellClass } from '../windows/TorrentProps'
import { hhmm, minutesOf } from '../windows/TorrentOptions'
import type { CoreTorrentSummary, TorrentPhase } from '../tauri/contract'

const HASH = '4d479660992273955aa9d4dd047eb04f80164d9a'

const live = (phase: TorrentPhase, extra: Partial<CoreTorrentSummary> = {}): CoreTorrentSummary => ({
  phase,
  info_hash: HASH,
  uploaded_bytes: 0,
  upload_bps: 0,
  peers_connected: 2,
  peers_known: 5,
  ...extra
})

const torrentItem = (extra: Partial<ReturnType<typeof item>> = {}) =>
  item({
    id: 1,
    protocol: 'bittorrent',
    url: `magnet:?xt=urn:btih:${HASH}&dn=Season`,
    name: 'Season',
    state: 'downloading',
    total: 25_000,
    done: 10_000,
    torrent: live('downloading'),
    ...extra
  })

const details = {
  summary: {},
  final_url: null,
  content_type: null,
  range_capable: false,
  segmentation_note: null,
  validator: null,
  resumed_bytes: 0,
  sha256: null,
  per_interface: [],
  multi_link_active: false,
  multi_link_reason: null,
  torrent: {
    info_hash: HASH,
    files: [
      { index: 0, path: 'ep01.mkv', length: 20_000, selected: true, downloaded_bytes: 10_000 },
      { index: 1, path: 'docs/README.txt', length: 5_000, selected: true, downloaded_bytes: 0, original_path: 'notes.txt' }
    ],
    trackers: ['https://tracker.example/announce/•••', 'udp://open.example:80/announce'],
    trackers_proxyable: [true, false],
    total_bytes: 25_000,
    piece_length: 16_384,
    uploaded_bytes: 5_000
  }
}

const openProps = async (d = torrentItem(), extra: Record<string, unknown> = {}) => {
  window.__VOLTGET_WINDOW__ = { kind: 'properties', download: d.id, args: null }
  ipc.handlers.set('get_download', () => ({ ...details, summary: { id: d.id }, torrent: { ...details.torrent, ...extra } }))
  ipc.handlers.set('torrent_identities', () => ({ v1: HASH, v2: null }))
  return renderWith(<PropertiesWindow />, { view: view([d]) })
}

describe('the piece map and schedule helpers', () => {
  it('draws a cell by the most telling state of its pieces', () => {
    const c = (p: Partial<{ verified: number; downloading: number; missing: number; unavailable: number; skipped: number }>) => ({ verified: 0, downloading: 0, missing: 0, unavailable: 0, skipped: 0, ...p })
    expect(cellClass(c({ verified: 4 }))).toBe('pm-cell pm-verified')
    expect(cellClass(c({ verified: 3, missing: 1 }))).toBe('pm-cell pm-partial')
    expect(cellClass(c({ verified: 3, unavailable: 1 }))).toBe('pm-cell pm-unavailable')
    expect(cellClass(c({ missing: 1, downloading: 1 }))).toBe('pm-cell pm-downloading')
    expect(cellClass(c({ skipped: 2 }))).toBe('pm-cell pm-skipped')
    expect(cellClass(c({ missing: 2 }))).toBe('pm-cell pm-missing')
  })

  it('reads and writes the times of a window', () => {
    expect(hhmm(9 * 60 + 5)).toBe('09:05')
    expect(minutesOf('17:30')).toBe(17 * 60 + 30)
    expect(minutesOf('24:00')).toBeNull()
    expect(minutesOf('nine')).toBeNull()
  })
})

describe('Properties: the torrent tools', () => {
  it('marks only what the Core says the proxy cannot carry (TD-18)', async () => {
    // A host-named https tracker the old rule judged by its scheme alone:
    // the Core says it is carried; the UDP one is not.
    await openProps(torrentItem(), { proxied: true })
    fireEvent.click(screen.getByRole('tab', { name: 'Trackers' }))
    const https = (await screen.findByText('https://tracker.example/announce/•••')).closest('li') as HTMLElement
    expect(within(https).queryByText(/not used/)).toBeNull()
    const udp = screen.getByText('udp://open.example:80/announce').closest('li') as HTMLElement
    expect(within(udp).getByText(/not used: the proxy cannot carry it/)).toBeTruthy()
  })

  it('follows the Core even where the scheme would say otherwise', async () => {
    await openProps(torrentItem(), { proxied: true, trackers_proxyable: [false, false] })
    fireEvent.click(screen.getByRole('tab', { name: 'Trackers' }))
    const https = (await screen.findByText('https://tracker.example/announce/•••')).closest('li') as HTMLElement
    expect(within(https).getByText(/not used/)).toBeTruthy()
  })

  it('shows a tracker the Core gave no answer for as not used (fail safe)', async () => {
    await openProps(torrentItem(), { proxied: true, trackers_proxyable: [] })
    fireEvent.click(screen.getByRole('tab', { name: 'Trackers' }))
    const https = (await screen.findByText('https://tracker.example/announce/•••')).closest('li') as HTMLElement
    expect(within(https).getByText(/not used/)).toBeTruthy()
  })

  it('copies the magnet link without secrets, and with them only after a warning', async () => {
    ipc.handlers.set('torrent_link', (a) => ({ link: (a as { withSecrets: boolean }).withSecrets ? 'magnet:?with' : 'magnet:?without', omitted: (a as { withSecrets: boolean }).withSecrets ? 0 : 1 }))
    await openProps()
    fireEvent.click(screen.getByRole('tab', { name: 'Trackers' }))
    fireEvent.click(await screen.findByRole('button', { name: /Copy magnet link/ }))
    await waitFor(() => expect(ipc.called('torrent_link')).toEqual([{ id: 1, withSecrets: false }]))
    expect(await screen.findByText(/without 1 tracker address that may carry a passkey/)).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: /Copy with private trackers/ }))
    expect(await screen.findByText('Copy with private tracker addresses?')).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Cancel' }))
    // Cancelled: nothing copied, not even later (what follows the dialog runs after it closes).
    await waitFor(() => expect(screen.queryByText('Copy with private tracker addresses?')).toBeNull())
    await new Promise((r) => setTimeout(r, 50))
    expect(ipc.called('torrent_link')).toHaveLength(1)
    fireEvent.click(screen.getByRole('button', { name: /Copy with private trackers/ }))
    fireEvent.click(await screen.findByRole('button', { name: 'Copy anyway' }))
    await waitFor(() => expect(ipc.called('torrent_link')[1]).toEqual({ id: 1, withSecrets: true }))
    // Only the v1 identity exists: no v2 button.
    expect(screen.getByRole('button', { name: 'Copy v1 hash' })).toBeTruthy()
    expect(screen.queryByRole('button', { name: 'Copy v2 hash' })).toBeNull()
  })

  it('exports the .torrent through the save picker and says what was left out', async () => {
    ipc.handlers.set('export_torrent_file', () => ({ path: 'C:/out/Season.torrent', omitted: 0, private: true }))
    await openProps()
    fireEvent.click(screen.getByRole('tab', { name: 'Trackers' }))
    fireEvent.click(await screen.findByRole('button', { name: /Export .torrent/ }))
    await waitFor(() => expect(ipc.called('export_torrent_file')).toEqual([{ id: 1, name: expect.any(String) }]))
    expect(await screen.findByText(/without its private trackers/)).toBeTruthy()
  })

  it('renames a file in place, and shows the torrent’s own name of one renamed', async () => {
    ipc.handlers.set('rename_torrent_file', () => null)
    await openProps()
    fireEvent.click(screen.getByRole('tab', { name: 'Files' }))
    const renamed = await screen.findByText('docs/README.txt')
    expect(renamed.getAttribute('title')).toContain('notes.txt')
    fireEvent.click(screen.getByRole('button', { name: 'Rename ep01.mkv' }))
    const input = screen.getByLabelText('New name for ep01.mkv') as HTMLInputElement
    fireEvent.change(input, { target: { value: 'Season/ep01.mkv' } })
    fireEvent.keyDown(input, { key: 'Enter' })
    await waitFor(() => expect(ipc.called('rename_torrent_file')).toEqual([{ id: 1, file: 0, newPath: 'Season/ep01.mkv' }]))
  })

  it('Escape in a rename ends the rename and leaves Properties open (GUI-054)', async () => {
    await openProps()
    fireEvent.click(screen.getByRole('tab', { name: 'Files' }))
    fireEvent.click(await screen.findByRole('button', { name: 'Rename ep01.mkv' }))
    const input = screen.getByLabelText('New name for ep01.mkv')
    fireEvent.keyDown(input, { key: 'Escape' })
    await waitFor(() => expect(screen.queryByLabelText('New name for ep01.mkv')).toBeNull())
    expect(windowApi.close).not.toHaveBeenCalled()
    expect(ipc.called('rename_torrent_file')).toEqual([])
  })

  it('sets its own connection limit, refusing what libtorrent would not take', async () => {
    ipc.handlers.set('set_torrent_peer_limits', () => null)
    await openProps()
    fireEvent.click(screen.getByRole('tab', { name: 'Peers' }))
    const conns = (await screen.findByLabelText('Its connections at most')) as HTMLInputElement
    fireEvent.change(conns, { target: { value: '1' } })
    fireEvent.blur(conns)
    expect(await screen.findByText(/at least 2 connections/)).toBeTruthy()
    expect(ipc.called('set_torrent_peer_limits')).toHaveLength(0)
    fireEvent.change(conns, { target: { value: '30' } })
    fireEvent.blur(conns)
    await waitFor(() => expect(ipc.called('set_torrent_peer_limits')).toEqual([{ id: 1, maxConnections: 30, maxUploads: null }]))
  })

  it('shows health and the piece map while it runs, and why it may be stuck', async () => {
    ipc.handlers.set('torrent_health', () => ({ verdict: 'stalled', seeds_connected: 0, peers_connected: 2, distributed_copies_milli: 750, missing_pieces: 6, unavailable_pieces: 2, reported_seeds: null, reported_peers: null }))
    ipc.handlers.set('torrent_piece_map', () => ({
      pieces: 8,
      cells: [
        { verified: 2, downloading: 0, missing: 0, unavailable: 0, skipped: 0 },
        { verified: 0, downloading: 0, missing: 2, unavailable: 2, skipped: 0 }
      ],
      totals: { verified: 2, downloading: 0, missing: 4, unavailable: 2, skipped: 0 },
      availability_min: 0,
      availability_mean_x100: 50,
      stuck: 'x'
    }))
    await openProps()
    fireEvent.click(screen.getByRole('tab', { name: 'Health' }))
    expect(await screen.findByText(/no tracker reports a seed/)).toBeTruthy()
    expect(screen.getByText(/2 pieces are on no connected peer/)).toBeTruthy()
    expect(screen.getByRole('img', { name: 'Piece map: 2 of 8 pieces verified' })).toBeTruthy()
    expect(ipc.called('torrent_piece_map')[0]).toEqual({ id: 1, cells: 256 })
  })

  it('asks for no health while paused', async () => {
    await openProps(torrentItem({ state: 'paused' }))
    fireEvent.click(screen.getByRole('tab', { name: 'Health' }))
    expect(await screen.findByText(/shown while the torrent downloads or seeds/)).toBeTruthy()
    expect(ipc.called('torrent_health')).toHaveLength(0)
  })

  it('offers no Health tab for a torrent a debrid service fetches', async () => {
    await openProps(torrentItem({ route: 'debrid' }))
    await screen.findByRole('tab', { name: 'Files' })
    expect(screen.queryByRole('tab', { name: 'Health' })).toBeNull()
  })
})

const FEED = {
  id: 3,
  name: 'Distros',
  display_url: 'https://tracker.example/rss.php?•••',
  secret: true,
  lost: false,
  every_minutes: 30,
  enabled: true,
  auto_download: true,
  rules: [{ name: 'ubuntu', contains: ['ubuntu'], excludes: ['beta'], enabled: true }],
  category: null,
  destination_dir: '',
  last_checked_unix: null,
  next_check_unix: null,
  failures: 0,
  last_error: null
}

describe('RSS feeds', () => {
  it('adds a feed with its address and rules', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'rss', download: null, args: null }
    ipc.handlers.set('rss_feeds', () => [])
    ipc.handlers.set('add_rss_feed', () => 4)
    await renderWith(<RssWindow />, { view: view([]) })
    expect(await screen.findByText('No feeds yet.')).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: /Add a Feed/ }))
    fireEvent.change(screen.getByLabelText('Feed address'), { target: { value: 'https://example.org/feed.xml' } })
    fireEvent.change(screen.getAllByLabelText('Has')[0], { target: { value: 'ubuntu desktop' } })
    fireEvent.change(screen.getAllByLabelText('Not')[0], { target: { value: 'beta' } })
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(ipc.called('add_rss_feed')).toHaveLength(1))
    const sent = (ipc.called('add_rss_feed')[0] as { input: { url: string; rules: unknown[]; every_minutes: number } }).input
    expect(sent.url).toBe('https://example.org/feed.xml')
    expect(sent.every_minutes).toBe(30)
    expect(sent.rules).toEqual([{ name: 'Rule 1', contains: ['ubuntu', 'desktop'], excludes: ['beta'], enabled: true }])
  })

  it('edits a feed without ever holding its address: an empty one keeps it', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'rss', download: null, args: null }
    ipc.handlers.set('rss_feeds', () => [FEED])
    ipc.handlers.set('update_rss_feed', () => null)
    await renderWith(<RssWindow />, { view: view([]) })
    expect(await screen.findByText('Distros')).toBeTruthy()
    expect(document.body.textContent).toContain('https://tracker.example/rss.php?•••')
    fireEvent.click(screen.getByRole('button', { name: 'Edit' }))
    expect((screen.getByLabelText('Feed address') as HTMLInputElement).value).toBe('')
    fireEvent.change(screen.getByLabelText('Name'), { target: { value: 'Linux' } })
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(ipc.called('update_rss_feed')).toHaveLength(1))
    const sent = ipc.called('update_rss_feed')[0] as { id: number; input: { url: string; name: string } }
    expect(sent.id).toBe(3)
    expect(sent.input.url).toBe('')
    expect(sent.input.name).toBe('Linux')
  })

  it('looks now, lists what it found, and adds an item by hand', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'rss', download: null, args: null }
    ipc.handlers.set('rss_feeds', () => [FEED])
    ipc.handlers.set('check_rss_feed', () => ({ not_modified: false, items: 2, added: [9], already_seen: 0 }))
    ipc.handlers.set('rss_preview', () => [
      { title: 'Ubuntu 26.04', kind: 'magnet', display_link: 'magnet:?xt=urn:btih:…', matched_rule: 'ubuntu', seen: true },
      { title: 'News', kind: 'page', display_link: 'https://example.org/news', matched_rule: null, seen: false }
    ])
    ipc.handlers.set('add_rss_item', () => 10)
    await renderWith(<RssWindow />, { view: view([]) })
    fireEvent.click(await screen.findByRole('button', { name: 'Look now' }))
    expect(await screen.findByText('2 items read, 1 added.')).toBeTruthy()
    expect(await screen.findByText('Matches “ubuntu”')).toBeTruthy()
    expect(screen.getByText('A page, not a torrent')).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Add again' }))
    await waitFor(() => expect(ipc.called('add_rss_item')).toEqual([{ id: 3, index: 0 }]))
  })
})

describe('the Torrent Creator', () => {
  it('sends what was chosen and follows the hashing', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'creator', download: null, args: null }
    ipc.handlers.set('create_torrent', () => 5)
    ipc.handlers.set('torrent_creations', () => [{ id: 5, state: 'done', source: 'C:/share/Pack', output: 'C:/out/Pack.torrent', hashed_pieces: 10, total_pieces: 10, info_hash: HASH, download: 12, error: null }])
    await renderWith(<CreatorWindow />, { view: view([]) })
    fireEvent.change(screen.getByLabelText('File or folder to share'), { target: { value: 'C:/share/Pack' } })
    fireEvent.change(screen.getByLabelText('Save the .torrent as'), { target: { value: 'C:/out/Pack.torrent' } })
    fireEvent.change(screen.getByLabelText('Trackers'), { target: { value: 'https://t1.example/announce\n\nudp://t2.example:80' } })
    fireEvent.click(screen.getByLabelText(/Private torrent/))
    fireEvent.click(screen.getByRole('button', { name: 'Create' }))
    await waitFor(() => expect(ipc.called('create_torrent')).toHaveLength(1))
    expect(ipc.called('create_torrent')[0]).toEqual({
      req: {
        source: 'C:/share/Pack',
        output: 'C:/out/Pack.torrent',
        format: 'hybrid',
        piece_size: null,
        private: true,
        trackers: ['https://t1.example/announce', '', 'udp://t2.example:80'],
        web_seeds: [],
        comment: null,
        start_seeding: true
      }
    })
    expect(await screen.findByText(/VoltGet is sharing the files/)).toBeTruthy()
  })
})
