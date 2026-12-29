// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Torrents in the windows: the file picker, the row, and Properties.
 *
 * What is under test here is only the frontend's part — which command a
 * control sends, and what a row says about a torrent the Core described.
 * That torrents actually download is tested where they download, against a
 * real swarm, in `voltget-torrent` and `voltget-app-api`.
 */
import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import { PropertiesWindow, maskTracker, peerDetail } from '../windows/PropertiesWindow'
import { TorrentWindow, indicesIn, treeOf } from '../windows/TorrentWindow'
import { statusOf } from '../model/status'
import { shareRatio } from '../model/downloads'
import { cellText, COLUMNS } from '../model/columns'
import type { CellContext } from '../model/columns'
import type { T } from '../i18n'
import type { CoreTorrentSummary, TorrentPhase } from '../tauri/contract'

const HASH = '4d479660992273955aa9d4dd047eb04f80164d9a'

const live = (phase: TorrentPhase, extra: Partial<CoreTorrentSummary> = {}): CoreTorrentSummary => ({
  phase,
  info_hash: HASH,
  uploaded_bytes: 0,
  upload_bps: 0,
  peers_connected: 0,
  peers_known: 0,
  ...extra
})

/** A torrent row, as the store would build it from the Core. */
const torrentItem = (extra: Partial<ReturnType<typeof item>> = {}) =>
  item({
    id: 1,
    protocol: 'bittorrent',
    url: `magnet:?xt=urn:btih:${HASH}&dn=Season%201`,
    name: 'Season 1',
    state: 'downloading',
    total: 25_000,
    done: 10_000,
    torrent: live('downloading', { peers_connected: 4, peers_known: 11, uploaded_bytes: 5_000 }),
    ...extra
  })

/** The window was opened with these arguments. */
function openedWith(args: unknown): void {
  window.__VOLTGET_WINDOW__ = { kind: 'torrent', download: null, args }
}

const FILE_VIEW = {
  path: 'C:/torrents/season.torrent',
  magnet: `magnet:?xt=urn:btih:${HASH}&dn=Season%201`,
  info_hash: HASH,
  name: 'Season 1',
  total_bytes: 25_000,
  files: [
    { index: 0, path: 'ep01.mkv', length: 20_000 },
    { index: 1, path: 'extras/behind the scenes.mkv', length: 4_000 },
    { index: 2, path: 'extras/notes.txt', length: 1_000 }
  ]
}

describe('the torrent file tree', () => {
  it('folds a flat file list into folders, keeping the torrent’s order', () => {
    const tree = treeOf(FILE_VIEW.files)
    expect(tree.map((n) => n.name)).toEqual(['ep01.mkv', 'extras'])
    expect(tree[1].children.map((n) => n.name)).toEqual(['behind the scenes.mkv', 'notes.txt'])
    expect(tree[1].length).toBe(5_000)
    // A folder stands for every file under it, so it ticks as one.
    expect(indicesIn(tree[1])).toEqual([1, 2])
    expect(indicesIn(tree[0])).toEqual([0])
  })
})

describe('Add Torrent', () => {
  it('reads the file it was opened with and offers every file in it', async () => {
    openedWith({ path: FILE_VIEW.path })
    ipc.handlers.set('read_torrent_file', () => FILE_VIEW)
    await renderWith(<TorrentWindow />, { view: view([]) })

    expect(await screen.findByText('Season 1')).toBeTruthy()
    expect(ipc.called('read_torrent_file')).toEqual([{ path: FILE_VIEW.path }])
    expect(screen.getByLabelText('ep01.mkv')).toBeTruthy()
    expect(screen.getByText('extras')).toBeTruthy()
    // Everything is chosen to begin with.
    expect(screen.getByText('24.4 KB of 24.4 KB chosen')).toBeTruthy()
  })

  it('says it is reading the torrent while the file is read, and the files replace it (GUI-057, W2)', async () => {
    openedWith({ path: FILE_VIEW.path })
    let finish: (v: typeof FILE_VIEW) => void = () => {}
    ipc.handlers.set('read_torrent_file', () => new Promise<typeof FILE_VIEW>((r) => (finish = r)))
    await renderWith(<TorrentWindow />, { view: view([]) })

    const reading = await screen.findByText('Reading the torrent…')
    expect(reading.classList.contains('tor-loading')).toBe(true)
    expect(reading.closest('[role=status]')).toBeTruthy()
    expect(screen.queryByLabelText('ep01.mkv')).toBeNull()

    finish(FILE_VIEW)
    expect(await screen.findByLabelText('ep01.mkv')).toBeTruthy()
    expect(screen.queryByText('Reading the torrent…')).toBeNull()
  })

  it('creates the torrent with only the files that are still ticked', async () => {
    openedWith({ path: FILE_VIEW.path })
    ipc.handlers.set('read_torrent_file', () => FILE_VIEW)
    ipc.handlers.set('create_torrent_download', () => 7)
    await renderWith(<TorrentWindow />, { view: view([]) })
    await screen.findByText('Season 1')

    // Unticking the folder unticks both files inside it.
    fireEvent.click(screen.getByLabelText('extras'))
    expect(screen.getByText('19.5 KB of 24.4 KB chosen')).toBeTruthy()

    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    await waitFor(() => expect(ipc.called('create_torrent_download')).toHaveLength(1))
    expect(ipc.called('create_torrent_download')[0]).toEqual({
      create: {
        source: { path: FILE_VIEW.path },
        files: [0],
        destination_dir: '',
        queue: 1,
        category: null,
        route: null,
        start: true
      }
    })
  })

  it('with every file chosen it asks for all of them, and Download Later does not start it', async () => {
    openedWith({ path: FILE_VIEW.path })
    ipc.handlers.set('read_torrent_file', () => FILE_VIEW)
    ipc.handlers.set('create_torrent_download', () => 8)
    await renderWith(<TorrentWindow />, { view: view([]) })
    await screen.findByText('Season 1')

    fireEvent.click(screen.getByRole('button', { name: 'Download Later' }))
    await waitFor(() => expect(ipc.called('create_torrent_download')).toHaveLength(1))
    const sent = ipc.called('create_torrent_download')[0].create as { files: unknown; start: boolean }
    expect(sent.files).toBeNull()
    expect(sent.start).toBe(false)
  })

  it('a magnet link says what will happen and creates the download from the link', async () => {
    const magnet = `magnet:?xt=urn:btih:${HASH}`
    openedWith({ magnet })
    ipc.handlers.set('create_torrent_download', () => 9)
    await renderWith(<TorrentWindow />, { view: view([]) })

    expect(screen.getByText(/ask other peers for this torrent’s details/)).toBeTruthy()
    expect(screen.getByLabelText('Magnet link')).toHaveProperty('value', magnet)
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    await waitFor(() => expect(ipc.called('create_torrent_download')).toHaveLength(1))
    expect(ipc.called('create_torrent_download')[0]).toMatchObject({ create: { source: { magnet }, files: null } })
  })

  it('a file that cannot be read is said so, and nothing is created', async () => {
    openedWith({ path: 'C:/torrents/broken.torrent' })
    ipc.handlers.set('read_torrent_file', () => {
      throw { kind: 'invalid_request', message: 'this .torrent file could not be read: invalid value' }
    })
    await renderWith(<TorrentWindow />, { view: view([]) })

    expect(await screen.findByRole('alert')).toBeTruthy()
    expect(screen.getByText('That request is not valid.')).toBeTruthy()
    expect(ipc.called('create_torrent_download')).toEqual([])
  })
})

describe('a torrent in the list', () => {
  const ctx = { t: (k: string) => k, locale: 'en', queueName: () => '', categoryName: () => '', ceiling: 64, singleConnection: false } as unknown as CellContext

  it('says which of its phases it is in', () => {
    expect(statusOf(torrentItem())).toBe('downloading')
    expect(statusOf(torrentItem({ torrent: live('fetching_metadata') }))).toBe('fetchingMetadata')
    expect(statusOf(torrentItem({ torrent: live('checking') }))).toBe('checking')
    expect(statusOf(torrentItem({ torrent: live('waiting_for_peers') }))).toBe('waitingPeers')
    // The Core calls a torrent Probing until its first bytes, which for a
    // magnet is the whole time the swarm is being asked. Seen in the running
    // app, where the row said Starting for a minute.
    expect(statusOf(torrentItem({ state: 'probing', torrent: live('fetching_metadata') }))).toBe('fetchingMetadata')
    expect(statusOf(torrentItem({ state: 'probing', torrent: live('checking') }))).toBe('checking')
    // A download is unaffected: Probing is Starting, as it always was.
    expect(statusOf(item({ id: 2, state: 'probing' }))).toBe('starting')
  })

  it('fills Peers seen, Peers and Ratio, and leaves them blank for a download', () => {
    const d = torrentItem()
    expect(cellText(d, 'peers', ctx)).toBe('4')
    expect(cellText(d, 'seeds', ctx)).toBe('11')
    expect(cellText(d, 'ratio', ctx)).toBe('0.50')
    expect(shareRatio(d)).toBeCloseTo(0.5)
    const http = item({ id: 2, state: 'downloading' })
    expect(cellText(http, 'peers', ctx)).toBe('')
    expect(cellText(http, 'ratio', ctx)).toBe('')
    // A torrent that has received nothing has no ratio, not an enormous one.
    expect(shareRatio(torrentItem({ done: 0, torrent: live('checking', { uploaded_bytes: 500 }) }))).toBe(0)
  })

  it('calls the swarm’s count Peers seen, never Seeds: the engine does not say who seeds', () => {
    const seen = COLUMNS.find((c) => c.id === 'seeds')
    expect(seen?.title).toBe('column.peersSeen')
  })

  it('shows a torrent with no size yet as working rather than as empty', async () => {
    const pending = torrentItem({ total: null, done: 0, torrent: live('fetching_metadata'), name: HASH })
    await renderWith(<MainWindow />, { view: view([pending]) })
    const row = within(screen.getByRole('grid')).getByText(HASH).closest('[role="row"]') as HTMLElement
    expect(within(row).getByText('Fetching metadata')).toBeTruthy()
  })

  it('says how many peers a metadata search has found, in the status tooltip', async () => {
    const pending = torrentItem({ total: null, done: 0, torrent: live('fetching_metadata', { peers_connected: 2, peers_known: 5 }), name: HASH })
    await renderWith(<MainWindow />, { view: view([pending]) })
    const row = within(screen.getByRole('grid')).getByText(HASH).closest('[role="row"]') as HTMLElement
    const cell = within(row).getByText('Fetching metadata').closest('.cell') as HTMLElement
    expect(cell.title).toBe('Fetching metadata · 2 connected, 5 seen')
  })

  it('offers the torrent window from the menu bar', async () => {
    await renderWith(<MainWindow />, { view: view([]) })
    fireEvent.mouseDown(screen.getByRole('menuitem', { name: 'File' }))
    fireEvent.click(await screen.findByRole('menuitem', { name: /Add Torrent/ }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'torrent' } }))
  })
})

describe('a torrent’s Properties', () => {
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
        { index: 1, path: 'extras/notes.txt', length: 5_000, selected: false, downloaded_bytes: 0 }
      ],
      trackers: ['udp://tracker.example:80'],
      total_bytes: 25_000,
      piece_length: 16_384,
      uploaded_bytes: 5_000
    }
  }

  const open = async (d = torrentItem()) => {
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: d.id, args: null }
    ipc.handlers.set('get_download', () => ({ ...details, summary: { id: d.id } }))
    return renderWith(<PropertiesWindow />, { view: view([d]) })
  }

  it('has the tabs a torrent has and not the ones it has not', async () => {
    await open()
    for (const tab of ['Files', 'Peers', 'Trackers']) expect(screen.getByRole('tab', { name: tab })).toBeTruthy()
    // Connections and Network are the file engine's; a swarm has neither.
    expect(screen.queryByRole('tab', { name: 'Connections' })).toBeNull()
    expect(screen.queryByRole('tab', { name: 'Network' })).toBeNull()
  })

  it('changes which files are downloaded, and refuses to leave none', async () => {
    await open()
    fireEvent.click(screen.getByRole('tab', { name: 'Files' }))
    const ep = await screen.findByLabelText('ep01.mkv')
    expect((ep as HTMLInputElement).checked).toBe(true)
    expect((screen.getByLabelText('extras/notes.txt') as HTMLInputElement).checked).toBe(false)

    // Ticking the second one asks for both.
    fireEvent.click(screen.getByLabelText('extras/notes.txt'))
    await waitFor(() => expect(ipc.called('set_torrent_files')).toEqual([{ id: 1, files: [0, 1] }]))

    // Unticking the only chosen file is refused rather than sent.
    fireEvent.click(ep)
    await screen.findByText('Keep at least one file.')
    expect(ipc.called('set_torrent_files')).toHaveLength(1)
  })

  it('sets the download order and a file priority; an unticked file stays skipped', async () => {
    await open()
    fireEvent.click(screen.getByRole('tab', { name: 'Files' }))
    const order = (await screen.findByLabelText('Download order')) as HTMLSelectElement
    expect(order.value).toBe('rarest')
    fireEvent.change(order, { target: { value: 'first_last' } })
    await waitFor(() => expect(ipc.called('set_torrent_piece_mode')).toEqual([{ id: 1, mode: 'first_last' }]))
    // Only a chosen file has a priority to set.
    const prio = screen.getByLabelText('Priority of ep01.mkv') as HTMLSelectElement
    expect(prio.value).toBe('normal')
    expect(screen.queryByLabelText('Priority of extras/notes.txt')).toBeNull()
    fireEvent.change(prio, { target: { value: 'high' } })
    await waitFor(() => expect(ipc.called('set_torrent_file_priorities')).toEqual([{ id: 1, priorities: ['high', 'skip'] }]))
  })

  it('shows what it has given back, and where it looks for peers', async () => {
    await open()
    fireEvent.click(screen.getByRole('tab', { name: 'Peers' }))
    expect(await screen.findByText('4 connected, 11 seen')).toBeTruthy()
    expect(screen.getByText('4.88 KB')).toBeTruthy()
    expect(screen.getByText('0.50')).toBeTruthy()

    fireEvent.click(screen.getByRole('tab', { name: 'Trackers' }))
    expect(await screen.findByText('udp://tracker.example:80')).toBeTruthy()
    expect(screen.getByText(HASH)).toBeTruthy()
    expect(screen.getByText('The trackers this torrent and its link name.')).toBeTruthy()
    // Direct, every tracker is used.
    expect(screen.queryByText(/not used/)).toBeNull()
  })

  it('its sections are one tab stop, move with the up and down arrows, and name their panel', async () => {
    await open()
    const tabs = screen.getAllByRole('tab')
    expect(tabs.filter((x) => x.tabIndex === 0)).toHaveLength(1)
    const first = tabs[0]
    first.focus()
    fireEvent.keyDown(first, { key: 'ArrowDown' })
    await waitFor(() => expect(tabs[1].getAttribute('aria-selected')).toBe('true'))
    expect(document.activeElement).toBe(tabs[1])
    fireEvent.keyDown(tabs[1], { key: 'End' })
    await waitFor(() => expect(tabs[tabs.length - 1].getAttribute('aria-selected')).toBe('true'))
    const panel = screen.getByRole('tabpanel')
    expect(panel.getAttribute('aria-labelledby')).toBe(tabs[tabs.length - 1].id)
    expect(tabs[tabs.length - 1].getAttribute('aria-controls')).toBe(panel.id)
  })

  it('lists the peers it is connected to, with rates this window measured', async () => {
    let reads = 0
    ipc.handlers.set('torrent_peers', () => {
      reads += 1
      return [
        { address: '203.0.113.7:51413', client: 'Transmission 4.0', connection: 'socks', downloaded_bytes: 1_000 + reads * 4_096, uploaded_bytes: 0 },
        { address: '198.51.100.2:6881', client: null, connection: 'tcp', downloaded_bytes: 0, uploaded_bytes: 2_048 },
        // A web seed: the engine names its connection "web".
        { address: '192.0.2.10:443', client: null, connection: 'web', downloaded_bytes: 512, uploaded_bytes: 0 }
      ]
    })
    await open()
    fireEvent.click(screen.getByRole('tab', { name: 'Peers' }))
    const table = await screen.findByRole('table', { name: 'Peers' })
    expect(within(table).getByText('203.0.113.7:51413')).toBeTruthy()
    expect(within(table).getByText('Transmission 4.0')).toBeTruthy()
    expect(within(table).getByText('Proxy')).toBeTruthy()
    expect(within(table).getByText('TCP')).toBeTruthy()
    expect(within(table).getByText('HTTP')).toBeTruthy()
    expect(ipc.called('torrent_peers')[0]).toEqual({ id: 1 })
    // A rate needs two readings; the second comes two seconds later.
    await waitFor(() => expect(within(table).getAllByText(/KB\/s$/).length).toBeGreaterThan(0), { timeout: 3500 })
    // The busiest peer first.
    const rows = within(table).getAllByRole('row')
    expect(within(rows[1]).getByText('203.0.113.7:51413')).toBeTruthy()
    expect(screen.getByText(/measured by this window/)).toBeTruthy()
  })

  it('says what each peer has, and how it was reached, naming the adapter only when there are several', async () => {
    ipc.handlers.set('torrent_peers', () => [
      {
        address: '203.0.113.7:51413', client: 'qBittorrent 5.0', connection: 'tcp', downloaded_bytes: 0, uploaded_bytes: 0,
        progress_ppm: 1_000_000, seed: true, encrypted: true, incoming: false, snubbed: false, found_via: ['tracker', 'dht'], adapter: 'Ethernet'
      },
      {
        address: '198.51.100.2:6881', client: null, connection: 'utp', downloaded_bytes: 0, uploaded_bytes: 0,
        progress_ppm: 250_000, seed: false, encrypted: false, incoming: true, snubbed: true, found_via: ['resume'], adapter: 'Wi-Fi'
      }
    ])
    await open()
    fireEvent.click(screen.getByRole('tab', { name: 'Peers' }))
    const table = await screen.findByRole('table', { name: 'Peers' })
    expect(within(table).getByRole('columnheader', { name: 'Has' })).toBeTruthy()
    const seed = within(table).getByText('203.0.113.7:51413').closest('[role="row"]') as HTMLElement
    expect(within(seed).getByText('100%')).toBeTruthy()
    const seedCell = within(seed).getByText('203.0.113.7:51413').closest('[role="cell"]') as HTMLElement
    expect(seedCell.title).toBe('203.0.113.7:51413\nHas the whole torrent · Encrypted · We connected to it · Found through a tracker and DHT · Over Ethernet')
    const other = within(table).getByText('198.51.100.2:6881').closest('[role="row"]') as HTMLElement
    expect(within(other).getByText('25%')).toBeTruthy()
    const otherCell = within(other).getByText('198.51.100.2:6881').closest('[role="cell"]') as HTMLElement
    expect(otherCell.title).toBe('198.51.100.2:6881\nConnected to us · Has sent nothing for a while · Found through a known address · Over Wi-Fi')
    // Screen readers hear the same detail.
    expect(otherCell.textContent).toContain('Connected to us')
  })

  it('leaves the adapter out when every peer uses the same one', async () => {
    ipc.handlers.set('torrent_peers', () => [
      { address: '203.0.113.7:51413', client: null, connection: 'tcp', downloaded_bytes: 0, uploaded_bytes: 0, incoming: false, found_via: [], adapter: 'Ethernet' },
      { address: '198.51.100.2:6881', client: null, connection: 'tcp', downloaded_bytes: 0, uploaded_bytes: 0, incoming: true, found_via: [], adapter: 'Ethernet' }
    ])
    await open()
    fireEvent.click(screen.getByRole('tab', { name: 'Peers' }))
    const table = await screen.findByRole('table', { name: 'Peers' })
    const cell = within(table).getByText('203.0.113.7:51413').closest('[role="cell"]') as HTMLElement
    expect(cell.title).toBe('203.0.113.7:51413\nWe connected to it')
    const echo = ((k: string) => k) as unknown as T
    const p = { address: 'a:1', client: null, connection: 'tcp', downloaded_bytes: 0, uploaded_bytes: 0, incoming: false, found_via: [], adapter: 'Ethernet' }
    expect(peerDetail(p, echo, 'en', false)).toBe('props.peers.detail.outgoing')
    // An older Core says none of it: nothing invented.
    expect(peerDetail({ address: 'a:1', client: null, connection: 'tcp', downloaded_bytes: 0, uploaded_bytes: 0 }, echo, 'en', true)).toBe('')
  })

  it('says why there is no peer list when the torrent is not running', async () => {
    await open(torrentItem({ state: 'paused', torrent: live('downloading') }))
    fireEvent.click(screen.getByRole('tab', { name: 'Peers' }))
    expect(await screen.findByText('Peers are listed while the torrent downloads or seeds.')).toBeTruthy()
    expect(ipc.called('torrent_peers')).toHaveLength(0)
  })

  it('masks a passkey in a tracker address and nothing else', () => {
    expect(maskTracker('https://tracker.example/0123456789abcdef0123456789abcdef/announce')).toBe('https://tracker.example/•••/announce')
    expect(maskTracker('http://tracker.example/announce.php?passkey=0123456789ABCDEFabcdef&x=1')).toBe('http://tracker.example/announce.php?passkey=•••&x=1')
    expect(maskTracker('udp://averyveryverylonghostname.example:6969/announce')).toBe('udp://averyveryverylonghostname.example:6969/announce')
    expect(maskTracker('udp://tracker.opentrackr.org:1337/announce')).toBe('udp://tracker.opentrackr.org:1337/announce')
  })

  it('shows how each tracker answered while it runs, its passkey masked', async () => {
    const d = torrentItem()
    const pass = 'https://tracker.example/abcdef0123456789abcdef0123456789/announce'
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: d.id, args: null }
    ipc.handlers.set('get_download', () => ({
      ...details,
      summary: { id: d.id },
      torrent: { ...details.torrent, trackers: [pass, 'udp://dead.example:80', 'udp://later.example:80'] }
    }))
    ipc.handlers.set('torrent_trackers', () => [
      { url: pass, tier: 0, state: 'working', message: null, next_announce_secs: 1700, seeds: 3, peers: 7 },
      { url: 'udp://dead.example:80', tier: 0, state: 'failing', message: 'unregistered torrent', next_announce_secs: null, seeds: null, peers: null },
      { url: 'udp://later.example:80', tier: 1, state: 'not_contacted', message: null, next_announce_secs: null, seeds: null, peers: null }
    ])
    await renderWith(<PropertiesWindow />, { view: view([d]) })
    fireEvent.click(screen.getByRole('tab', { name: 'Trackers' }))
    const working = (await screen.findByText('https://tracker.example/•••/announce')).closest('li') as HTMLElement
    await waitFor(() => expect(within(working).getByText(/Working · seeds: 3, peers: 7/)).toBeTruthy())
    expect(document.body.textContent).not.toContain('abcdef0123456789')
    const dead = screen.getByText('udp://dead.example:80').closest('li') as HTMLElement
    expect(within(dead).getByText(/Not answering/)).toBeTruthy()
    expect(within(dead).getByText(/unregistered torrent/)).toBeTruthy()
    const later = screen.getByText('udp://later.example:80').closest('li') as HTMLElement
    expect(within(later).getByText(/Not contacted yet/)).toBeTruthy()
    expect(ipc.called('torrent_trackers')[0]).toEqual({ id: 1 })
  })

  it('says tracker answers show while the torrent runs, and asks for none when paused', async () => {
    const d = torrentItem({ state: 'paused', torrent: live('downloading') })
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: d.id, args: null }
    ipc.handlers.set('get_download', () => ({ ...details, summary: { id: d.id }, torrent: { ...details.torrent, trackers: ['https://tracker.example/announce'] } }))
    await renderWith(<PropertiesWindow />, { view: view([d]) })
    fireEvent.click(screen.getByRole('tab', { name: 'Trackers' }))
    expect(await screen.findByText(/shown while the torrent downloads or seeds/)).toBeTruthy()
    expect(ipc.called('torrent_trackers')).toHaveLength(0)
  })

  it('marks the trackers a SOCKS5 proxy cannot carry', async () => {
    const d = torrentItem()
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: d.id, args: null }
    ipc.handlers.set('get_download', () => ({
      ...details,
      summary: { id: d.id },
      torrent: { ...details.torrent, trackers: ['udp://tracker.example:80', 'https://tracker.example/announce'], trackers_proxyable: [false, true], proxied: true }
    }))
    await renderWith(<PropertiesWindow />, { view: view([d]) })
    fireEvent.click(screen.getByRole('tab', { name: 'Trackers' }))
    const udp = (await screen.findByText('udp://tracker.example:80')).closest('li') as HTMLElement
    expect(within(udp).getByText(/not used: the proxy cannot carry it/)).toBeTruthy()
    const https = screen.getByText('https://tracker.example/announce').closest('li') as HTMLElement
    expect(within(https).queryByText(/not used/)).toBeNull()
  })

  it('edits its trackers only when asked, sends the cleaned list, and announces now', async () => {
    await open()
    fireEvent.click(screen.getByRole('tab', { name: 'Trackers' }))
    await screen.findByText('udp://tracker.example:80')
    // No edit box (and no address in one) until the user asks.
    expect(screen.queryByLabelText('Trackers, one address per line')).toBeNull()
    expect(screen.queryByText('Use the torrent’s own trackers')).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: 'Edit trackers' }))
    const box = screen.getByLabelText('Trackers, one address per line') as HTMLTextAreaElement
    expect(box.value).toBe('udp://tracker.example:80')
    // Cancel sends nothing.
    fireEvent.click(screen.getByRole('button', { name: 'Cancel' }))
    expect(screen.queryByLabelText('Trackers, one address per line')).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: 'Edit trackers' }))
    fireEvent.change(screen.getByLabelText('Trackers, one address per line'), { target: { value: ' udp://a.example:80\r\n\nhttps://b.example/announce ' } })
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(ipc.called('set_torrent_trackers')).toEqual([{ id: 1, trackers: ['udp://a.example:80', 'https://b.example/announce'] }]))
    await waitFor(() => expect(screen.queryByLabelText('Trackers, one address per line')).toBeNull())

    fireEvent.click(screen.getByRole('button', { name: 'Announce now' }))
    await waitFor(() => expect(ipc.called('reannounce_torrent')).toEqual([{ id: 1 }]))
    expect(await screen.findByText('The trackers were asked for peers.')).toBeTruthy()
  })

  it('says the trackers are the user’s, and goes back to the torrent’s own', async () => {
    const d = torrentItem()
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: d.id, args: null }
    ipc.handlers.set('get_download', () => ({ ...details, summary: { id: d.id }, torrent: { ...details.torrent, custom_trackers: true } }))
    await renderWith(<PropertiesWindow />, { view: view([d]) })
    fireEvent.click(screen.getByRole('tab', { name: 'Trackers' }))
    expect(await screen.findByText('These are the trackers you set, not the torrent’s own.')).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Use the torrent’s own trackers' }))
    await waitFor(() => expect(ipc.called('set_torrent_trackers')).toEqual([{ id: 1, trackers: null }]))
  })

  it('offers no announce for a paused torrent', async () => {
    await open(torrentItem({ state: 'paused', torrent: live('downloading') }))
    fireEvent.click(screen.getByRole('tab', { name: 'Trackers' }))
    await screen.findByRole('button', { name: 'Edit trackers' })
    expect(screen.queryByRole('button', { name: 'Announce now' })).toBeNull()
  })
})
