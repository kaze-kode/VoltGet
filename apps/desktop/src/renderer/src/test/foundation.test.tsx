// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The desktop shell's foundation: the registries every surface reads (commands,
 * status, protocols, columns, windows, errors) and the screens built on them.
 * These are the extension points a new protocol plugs into, so each is tested
 * for what it promises: one definition, used everywhere, and nothing shown for
 * a capability no protocol has.
 */
import { describe, expect, it } from 'vitest'
import type { TorrentPhase } from '../tauri/contract'
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { ipc } from './setup'
import { item, openSidebarQueues, renderWith, view } from './harness'
import type { DownloadItem } from '../tauri/store'
import type { CoreDownloadState, CoreInterface } from '../tauri/contract'
import { ALL_COMMANDS, canCancel, canPause, canResume, commandForKey, commandForTray, COMMANDS, enabled, hasProgress, shortcutText, type CommandId } from '../model/commands'
import { presentation, progressMode, STATUS, statusOf } from '../model/status'
import { anyProtocolHas, PROTOCOLS, protocolFor } from '../model/transfer'
import { applyFilter, STATUS_FILTERS } from '../model/downloads'
import { appliesTo, availableColumns, cellText, COLUMNS, columnDef, sortDownloads, type CellContext } from '../model/columns'
import { WINDOWS } from '../app/windows'
import { CORE_NOTES, coreNote, redact } from '../app/errors'
import { toolbarTip } from '../main/Toolbar'
import { shortcutRows } from '../main/ShortcutsDialog'
import { MainWindow } from '../main/MainWindow'
import { NetworkWindow, linkSpeed, loadByAdapter } from '../windows/NetworkWindow'
import { PropertiesWindow, tabsFor } from '../windows/PropertiesWindow'
import { AddWindow } from '../windows/AddWindow'
import { loadMessages, makeI18n } from '../i18n'
import { speed } from '../i18n/format'
import en from '../i18n/locales/en.json'

const ROOT = join(__dirname, '..', '..', '..', '..', '..', '..')
const rust = (p: string): string => readFileSync(join(ROOT, p), 'utf8')

const STATES: CoreDownloadState[] = ['probing', 'downloading', 'verifying', 'queued', 'paused', 'completed', 'failed', 'cancelled']

/** Every combination of state and flags the Core can report. */
function everyItem(): DownloadItem[] {
  const out: DownloadItem[] = []
  let id = 1
  for (const state of STATES)
    for (const retrying of [false, true])
      for (const waiting of [null, 'queue_full', 'queue_stopped'] as const)
        for (const held of [false, true]) {
          if (retrying && state !== 'downloading') continue
          if (waiting && state !== 'queued') continue
          if (held && state !== 'queued') continue
          out.push(item({ id: id++, state, retrying, waiting, held, done: state === 'queued' ? 0 : 10 }))
        }
  return out
}

describe('command registry', () => {
  it('keeps exactly the eligibility rules the surfaces had before it', () => {
    // The previous implementations, verbatim.
    const running = (d: DownloadItem): boolean => d.state === 'downloading' || d.state === 'probing' || d.state === 'verifying'
    const old = {
      resume: (d: DownloadItem) => !d.held && (d.state === 'paused' || d.state === 'failed' || (d.state === 'queued' && !d.waiting)),
      pause: (d: DownloadItem) => running(d) || d.state === 'queued',
      cancel: (d: DownloadItem) => d.state !== 'completed' && d.state !== 'cancelled',
      progress: (d: DownloadItem) => running(d) || d.state === 'paused',
      priority: (d: DownloadItem) => d.state !== 'completed' && d.state !== 'cancelled',
      order: (d: DownloadItem) => d.state === 'queued' || d.state === 'paused',
      open: (d: DownloadItem) => d.state === 'completed',
      again: (d: DownloadItem) => d.state === 'completed' || d.state === 'failed' || d.state === 'cancelled'
    }
    const all = everyItem()
    expect(all.length).toBeGreaterThan(10)
    for (const d of all) {
      const at = `${d.state}${d.held ? ' held' : ''}${d.waiting ? ' ' + d.waiting : ''}${d.retrying ? ' retrying' : ''}`
      expect(canResume(d), at).toBe(old.resume(d))
      expect(canPause(d), at).toBe(old.pause(d))
      expect(canCancel(d), at).toBe(old.cancel(d))
      expect(hasProgress(d), at).toBe(old.progress(d))
      expect(enabled('setPriority', [d], all), at).toBe(old.priority(d))
      expect(enabled('moveTop', [d], all), at).toBe(old.order(d))
      expect(enabled('open', [d], all), at).toBe(old.open(d))
      expect(enabled('redownload', [d], all), at).toBe(old.again(d))
    }
  })

  it('every command has a real label, and each surface finds it by id', () => {
    for (const c of ALL_COMMANDS) {
      expect(c.label in en, c.id).toBe(true)
      if (c.short) expect(c.short in en, c.id).toBe(true)
      if (c.tip) expect(c.tip in en, c.id).toBe(true)
      expect(COMMANDS[c.id]).toBe(c)
    }
  })

  it('no two commands share a shortcut in one scope, or a tray id', () => {
    const seen = new Set<string>()
    for (const c of ALL_COMMANDS.filter((x) => x.shortcut)) {
      const k = `${c.shortcut!.scope}:${shortcutText(c.shortcut!, (x) => x)}`
      expect(seen.has(k), k).toBe(false)
      seen.add(k)
    }
    const trays = ALL_COMMANDS.filter((c) => c.tray).map((c) => c.tray)
    expect(new Set(trays).size).toBe(trays.length)
  })

  it('maps keys and tray ids to commands', () => {
    const key = (k: string, m: Partial<Record<'ctrlKey' | 'shiftKey' | 'altKey', boolean>> = {}) => ({ key: k, ctrlKey: false, shiftKey: false, altKey: false, ...m })
    expect(commandForKey(key('N', { ctrlKey: true }), 'global')).toBe('add')
    expect(commandForKey(key('F5'), 'global', true)).toBe('refresh')
    // Select All is not stolen from a text field; Find works from one.
    expect(commandForKey(key('a', { ctrlKey: true }), 'global', true)).toBeNull()
    expect(commandForKey(key('f', { ctrlKey: true }), 'global', true)).toBe('find')
    expect(commandForKey(key('Delete'), 'table')).toBe('remove')
    expect(commandForKey(key('Delete', { shiftKey: true }), 'table')).toBe('removeDelete')
    expect(commandForKey(key(' '), 'table')).toBe('togglePause')
    expect(commandForKey(key('Delete'), 'global')).toBeNull()
    expect(commandForTray('pause_all')).toBe('pauseAll')
    expect(commandForTray('open')).toBe('showMain')
    expect(commandForTray('nope')).toBeNull()
  })

  it('prints shortcuts with the user’s key names', async () => {
    const de = makeI18n('de', await loadMessages('de'))
    expect(toolbarTip('add', de.t)).toBe('Download hinzufügen (Strg+N)')
    expect(shortcutText(COMMANDS.removeDelete.shortcut!, de.t)).toBe('Umschalt+Entf')
    const enT = makeI18n('en', await loadMessages('en')).t
    expect(toolbarTip('remove', enT)).toBe('Remove the selected downloads from the list. Finished files stay on disk. (Delete)')
    // The Shortcuts dialog lists every command that has one.
    const rows = shortcutRows(enT).map(([k]) => k)
    for (const c of ALL_COMMANDS.filter((x) => x.shortcut)) expect(rows).toContain(shortcutText(c.shortcut!, enT))
  })
})

describe('status presentation', () => {
  it('every status has a label, icon, tone and progress mode; future ones map from no Core state', () => {
    const phases = ['fetching_metadata', 'checking', 'waiting_for_peers', 'downloading', 'complete'] as const
    const torrents = phases.map((phase) =>
      item({ id: 1, state: 'downloading' as const, torrent: { phase, info_hash: 'a', uploaded_bytes: 0, upload_bps: 0, peers_connected: 0, peers_known: 0 } })
    )
    // A debrid job's own phases reach statuses nothing else does.
    const debrid = (['submitting', 'fetching_metadata', 'preparing_remotely', 'resolving', 'downloading', 'complete'] as const).map(
      (phase) => item({ id: 1, state: 'downloading' as const, debrid: { provider: 'real_debrid' as const, phase } })
    )
    // Extraction's statuses belong to a download that has completed, and
    // are reached by its archive's state rather than by any Core state.
    const archives = (['pending', 'inspecting', 'waiting_for_password', 'extracting', 'cancelling', 'complete', 'failed', 'cancelled', 'interrupted'] as const).map(
      (state) => item({ id: 1, state: 'completed' as const, archive: { state, permille: 0, tasks: 1, current: 1 } })
    )
    // The malware scan's too: a finished download, by its scan's state.
    const scans = (['queued', 'scanning', 'clean', 'threat', 'failed', 'unavailable', 'cancelled', 'interrupted', 'changed'] as const).map(
      (state) => item({ id: 1, state: 'completed' as const, scan: { state } })
    )
    // Waiting to try again, at a time or for the network; for the schedule,
    // a data quota or a login.
    const retries = (['retrying', 'offline', 'scheduled', 'quota', 'credentials'] as const).map((waiting) => item({ id: 1, state: 'queued' as const, waiting }))
    // Seeding: a finished torrent sharing with peers, or waiting for a slot to.
    const seeding = [
      item({ id: 1, state: 'completed' as const, torrent: { phase: 'seeding' as const, info_hash: 'a', uploaded_bytes: 0, upload_bps: 0, peers_connected: 0, peers_known: 0 } }),
      item({ id: 1, state: 'completed' as const, torrent: { phase: 'complete' as const, info_hash: 'a', uploaded_bytes: 0, upload_bps: 0, peers_connected: 0, peers_known: 0, seed_waiting: true } })
    ]
    // Paused where Resume will start over (no ranges, no validator).
    const restarts = [item({ id: 1, state: 'paused' as const, restartsOnResume: true })]
    // Finishing a media download: merging, converting, checking the file.
    const media = (['merging', 'converting', 'verifying'] as const).map((phase) => item({ id: 1, state: 'verifying' as const, mediaPhase: { phase, fraction: null } }))
    const reachable = new Set([...everyItem(), ...torrents, ...debrid, ...archives, ...scans, ...retries, ...seeding, ...restarts, ...media].map((d) => statusOf(d)))
    for (const s of Object.values(STATUS)) {
      expect(s.label in en, s.key).toBe(true)
      expect(s.icon, s.key).toBeTruthy()
      if (s.future) expect(reachable.has(s.key), s.key).toBe(false)
      else expect(reachable.has(s.key), s.key).toBe(true)
    }
  })

  it('a torrent’s phase is what its row says it is doing', () => {
    const at = (phase: TorrentPhase) =>
      statusOf(item({ id: 1, state: 'downloading', torrent: { phase, info_hash: 'a', uploaded_bytes: 0, upload_bps: 0, peers_connected: 0, peers_known: 0 } }))
    expect(at('fetching_metadata')).toBe('fetchingMetadata')
    expect(at('checking')).toBe('checking')
    expect(at('waiting_for_peers')).toBe('waitingPeers')
    expect(at('downloading')).toBe('downloading')
    expect(at('complete')).toBe('downloading')
    // The state still decides everything else: a paused torrent is paused,
    // whatever the engine last said it was doing.
    expect(statusOf(item({ id: 1, state: 'paused', torrent: { phase: 'downloading', info_hash: 'a', uploaded_bytes: 0, upload_bps: 0, peers_connected: 0, peers_known: 0 } }))).toBe('paused')
  })

  it('a transfer with no size moves instead of filling', () => {
    expect(progressMode(item({ id: 1, state: 'downloading', total: null }))).toBe('indeterminate')
    expect(progressMode(item({ id: 1, state: 'downloading', total: 10 }))).toBe('determinate')
    expect(presentation(item({ id: 1, state: 'completed' })).progress).toBe('full')
  })

  it('offers a Seeding filter now that finished torrents can seed', () => {
    expect(STATUS_FILTERS).toContain('seeding')
    expect(anyProtocolHas('upload')).toBe(true)
    expect(STATUS.seeding.future).toBeUndefined()
  })
})

describe('transfer model', () => {
  it('knows a transfer’s protocol from the Core, not by guessing', () => {
    expect(protocolFor('https://a/b.iso', null)).toBe('https')
    expect(protocolFor('http://a/b.iso', undefined)).toBe('http')
    expect(protocolFor('https://a/playlist.m3u8', 'stream')).toBe('media')
    // A torrent says so itself; its magnet link agrees.
    expect(protocolFor('magnet:?xt=urn:btih:abc', null)).toBe('bittorrent')
    expect(protocolFor('magnet:?xt=urn:btih:abc', null, { phase: 'downloading' })).toBe('bittorrent')
    expect(PROTOCOLS.bittorrent.available).toBe(true)
  })

  it('columns are offered when a protocol has what they need, and go blank where they do not apply', () => {
    const ids = availableColumns().map((c) => c.id)
    // Torrents brought these three with them.
    expect(ids).toContain('seeds')
    expect(ids).toContain('peers')
    expect(ids).toContain('ratio')
    expect(ids).toContain('connections')
    // And they say nothing about a download that is not one.
    const ctxBlank = { t: (k: string) => k, locale: 'en', queueName: () => '', categoryName: () => '', ceiling: 64, singleConnection: false } as unknown as CellContext
    expect(cellText(item({ id: 1, protocol: 'https' }), 'peers', ctxBlank)).toBe('')
    expect(appliesTo(columnDef('peers'), item({ id: 1, protocol: 'https' }))).toBe(false)
    expect(appliesTo(columnDef('peers'), item({ id: 1, protocol: 'bittorrent' }))).toBe(true)
    const media = item({ id: 1, protocol: 'media', state: 'downloading', boost: { mode: 'automatic', state: 'active', active_connections: 4, active_segments: 4, active_interfaces: 1, useful_bps: 1, interfaces: [], reason: null } })
    expect(appliesTo(columnDef('connections'), media)).toBe(false)
    const ctx = { t: (k: string) => k, locale: 'en', queueName: () => '', categoryName: () => '', ceiling: 64, singleConnection: false } as unknown as CellContext
    expect(cellText(media, 'connections', ctx)).toBe('')
    expect(cellText({ ...media, protocol: 'https' }, 'connections', ctx)).toBe('4')
  })

  it('every column has a real title and sorts with its own key', () => {
    const list = [item({ id: 1, name: 'b', total: 5 }), item({ id: 2, name: 'a', total: 9 })]
    for (const c of COLUMNS) {
      expect(c.title in en, c.id).toBe(true)
      expect(c.min).toBeLessThanOrEqual(c.width)
      expect(c.width).toBeLessThanOrEqual(c.max)
      expect(sortDownloads(list, { column: c.id, dir: 'asc' }, { queueName: () => '', categoryName: () => '', locale: 'en' })).toHaveLength(2)
    }
    expect(sortDownloads(list, { column: 'name', dir: 'asc' }, { queueName: () => '', categoryName: () => '', locale: 'en' }).map((d) => d.id)).toEqual([2, 1])
    expect(sortDownloads(list, { column: 'size', dir: 'desc' }, { queueName: () => '', categoryName: () => '', locale: 'en' }).map((d) => d.id)).toEqual([2, 1])
  })

  it('Properties shows the tabs a transfer’s protocol supports', () => {
    // One tab per idea: a plain file's origin and mirrors are one tab; a
    // stream has only an origin. History holds what the old Log showed.
    expect(tabsFor(item({ id: 1, protocol: 'https' })).map((t) => t.id)).toEqual(['general', 'transfer', 'connections', 'network', 'sources', 'history'])
    expect(tabsFor(item({ id: 1, protocol: 'media' })).map((t) => t.id)).toEqual(['general', 'transfer', 'source', 'history'])
    // A finished download adds Security & Content.
    expect(tabsFor(item({ id: 1, protocol: 'https', state: 'completed', done: 1000 })).map((t) => t.id)).toContain('content')
  })

  it('the sidebar shows a protocol section only when the transfer model makes it available', async () => {
    const first = await renderWith(<MainWindow />)
    expect(screen.getAllByText('Torrents').length).toBeGreaterThan(0)
    first.unmount()
    const was = PROTOCOLS.bittorrent.available
    ;(PROTOCOLS.bittorrent as { available: boolean }).available = false
    try {
      await renderWith(<MainWindow />)
      expect(screen.queryByText('Torrents')).toBeNull()
    } finally {
      ;(PROTOCOLS.bittorrent as { available: boolean }).available = was
    }
  })

  it('filters compose: scope, status, protocol group and search', () => {
    const list = [item({ id: 1, protocol: 'https', state: 'downloading', name: 'ubuntu.iso' }), item({ id: 2, protocol: 'media', state: 'downloading', name: 'ubuntu-talk.mp4' }), item({ id: 3, protocol: 'http', state: 'paused', name: 'ubuntu.zip' })]
    const ctx = { categoryName: () => '', queueName: () => '' }
    expect(applyFilter(list, { scope: { kind: 'all' }, status: 'active', protocol: 'web', query: 'ubuntu' }, ctx).map((d) => d.id)).toEqual([1])
    expect(applyFilter(list, { scope: { kind: 'all' }, status: 'all', protocol: 'media', query: '' }, ctx).map((d) => d.id)).toEqual([2])
    expect(applyFilter(list, { scope: { kind: 'all' }, status: 'all', query: 'ubuntu' }, ctx)).toHaveLength(3)
  })
})

describe('window registry', () => {
  it('matches the shell’s window kinds exactly', () => {
    const src = rust('apps/desktop/src-tauri/src/windows.rs')
    const all = /pub const ALL: \[WindowKind; \d+\] = \[([\s\S]*?)\];/.exec(src)![1]
    // As serde names them (`rename_all = "snake_case"`): CloudExplorer is cloud_explorer.
    const kinds = [...all.matchAll(/WindowKind::(\w+)/g)].map((m) => m[1].replace(/([a-z])([A-Z])/g, '$1_$2').toLowerCase())
    // `notice` is deliberately not one of the shell's kinds: the shell
    // builds that window itself, undecorated and unfocused, and it can
    // never be opened with `openTool`. It is cross-checked against the
    // label `notice.rs` actually uses instead.
    expect(Object.keys(WINDOWS).filter((k) => k !== 'main' && k !== 'notice').sort()).toEqual(kinds.sort())
    const label = /pub const NOTICE: &str = "(\w+)"/.exec(rust('apps/desktop/src-tauri/src/notice.rs'))![1]
    expect(label).toBe('notice')
    expect(WINDOWS.notice.instances).toBe('singleton')
    for (const w of Object.values(WINDOWS)) if (w.title) expect(w.title in en, w.kind).toBe(true)
  })
})

describe('error presentation', () => {
  it('never shows credentials or tokens', () => {
    expect(redact('GET https://bob:hunter2@example.com/a?x=1&token=abc&sig=def#f failed')).toBe('GET https://***@example.com/a?x=1&token=***&sig=***#f failed')
    expect(redact('Authorization: Bearer abc.def')).toBe('Authorization: ***')
    expect(redact('Cookie=session=abc; other=1')).toBe('Cookie=***')
    expect(redact('plain message')).toBe('plain message')
  })

  it('translates every fixed Core note it knows, and each still exists in the Core', () => {
    const sources = ['crates/voltget-core/src/session/mod.rs', 'crates/voltget-core/src/probe/http.rs', 'crates/voltget-app-api/src/lib.rs'].map(rust).join('\n')
    for (const [note, key] of Object.entries(CORE_NOTES)) {
      expect(sources.includes(`"${note}"`) || sources.includes(note), note).toBe(true)
      expect(key in en, key).toBe(true)
    }
    const t = (k: string): string => (en as Record<string, string>)[k]
    expect(coreNote('link is down', t as never)).toEqual({ text: 'The link is down', detail: '' })
    // An unknown note is never the sentence; it is kept as detail.
    expect(coreNote('something new at https://u:p@h/x', t as never)).toEqual({ text: 'The engine reported a technical note.', detail: 'something new at https://***@h/x' })
  })
})

// ── screens ────────────────────────────────────────────────────────────────

const iface = (p: Partial<CoreInterface> & { id: number; name: string }): CoreInterface => ({
  description: p.name,
  kind: 'ethernet',
  is_up: true,
  usable: true,
  eligible_by_default: true,
  multiwan_eligible: true,
  ipv4: ['192.168.0.2'],
  ipv6: [],
  unusable_reason: null,
  metered: 'unmetered',
  link_speed_bps: 1_000_000_000,
  ...p
})

describe('Network Inspector', () => {
  const running = item({
    id: 1,
    name: 'big.iso',
    state: 'downloading',
    speed: 3_000_000,
    boost: { mode: 'automatic', state: 'active', active_connections: 6, active_segments: 6, active_interfaces: 2, useful_bps: 3_000_000, interfaces: [], reason: null },
    sources: [
      { interfaceId: 1, name: 'Ethernet', localIp: '192.168.0.2', speed: 2_000_000, bytes: 10, connections: 4 },
      { interfaceId: 2, name: 'Wi-Fi', localIp: '192.168.1.5', speed: 1_000_000, bytes: 5, connections: 2 }
    ]
  })
  const adapters = [iface({ id: 1, name: 'Ethernet' }), iface({ id: 2, name: 'Wi-Fi', kind: 'wifi', link_speed_bps: 866_000_000 }), iface({ id: 3, name: 'Cellular', kind: 'mobile', usable: false, unusable_reason: 'no default gateway — cannot reach an origin', metered: 'likely_metered' })]

  it('shows the Core’s adapters, what each carries now, and each download’s links', async () => {
    ipc.handlers.set('list_interfaces', () => adapters)
    window.__VOLTGET_WINDOW__ = { kind: 'network', download: null, args: null }
    await renderWith(<NetworkWindow />, { view: view([running]) })
    const table = await screen.findByRole('table', { name: 'Network adapters' })
    const rows = within(table).getAllByRole('row').slice(1)
    expect(rows.map((r) => within(r).getAllByRole('cell')[0].textContent)).toEqual(['Ethernet', 'Wi-Fi', 'Cellular'])
    expect(within(rows[0]).getByText(speed(2_000_000, 'en'))).toBeTruthy()
    expect(within(rows[0]).getByText('4')).toBeTruthy()
    expect(within(rows[0]).getByText('1 Gb/s')).toBeTruthy()
    // An unusable adapter says why, in words, and is never shown carrying bytes.
    expect(within(rows[2]).getByText('No default gateway, so it cannot reach a server')).toBeTruthy()
    expect(within(rows[2]).getByText('Likely metered')).toBeTruthy()
    const link = screen.getByRole('region', { name: 'big.iso' })
    expect(within(link).getByText('Accelerating')).toBeTruthy()
    expect(within(link).getByText('Ethernet')).toBeTruthy()
    expect(screen.getByText('Volt Boost · Automatic')).toBeTruthy()
    delete window.__VOLTGET_WINDOW__
  })

  it('sums per adapter across downloads, and invents nothing for stopped ones', () => {
    const paused = { ...running, id: 2, state: 'paused' as const }
    const m = loadByAdapter([running, paused, { ...running, id: 3 }])
    expect(m.get(1)).toEqual({ speed: 4_000_000, connections: 8, transfers: 2 })
    expect(linkSpeed(100_000_000, 'en')).toBe('100 Mb/s')
  })
})

describe('Properties History', () => {
  it('lists what the Core recorded and the events seen while open', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 1, args: null }
    ipc.handlers.set('get_download', () => ({ summary: {}, resumed_bytes: 2048, completed_at_unix: null, transfer_millis: null, per_interface: [] }))
    const d = item({ id: 1, state: 'downloading' })
    const { store } = await renderWith(<PropertiesWindow />, { view: view([d]) })
    fireEvent.click(await screen.findByRole('tab', { name: 'History' }))
    await screen.findByText('Added')
    await screen.findByText('Resumed with 2.00 KB already downloaded')
    act(() => store.emit({ id: 1, kind: 'state', state: 'paused', at: Date.now() + 1000 }))
    act(() => store.emit({ id: 2, kind: 'state', state: 'failed', at: Date.now() + 2000 }))
    const log = screen.getByRole('list', { name: 'Summary' })
    expect(within(log).getAllByRole('listitem').map((li) => li.lastChild!.textContent)).toEqual(['Paused', 'Resumed with 2.00 KB already downloaded', 'Added'])
    delete window.__VOLTGET_WINDOW__
  })
})

describe('Main window foundation', () => {
  it('the Type filter narrows by protocol group, composed with status', async () => {
    const list = [item({ id: 1, name: 'web.iso', state: 'downloading' }), item({ id: 2, name: 'talk.mp4', protocol: 'media', state: 'downloading' })]
    await renderWith(<MainWindow />, { view: view(list) })
    await screen.findByText('web.iso')
    fireEvent.change(screen.getByRole('combobox', { name: 'Transfer type' }), { target: { value: 'media' } })
    await waitFor(() => expect(screen.queryByText('web.iso')).toBeNull())
    expect(screen.getByText('talk.mp4')).toBeTruthy()
  })

  it('a queue in the sidebar shows its state and starts or stops it through the Core', async () => {
    const stopped = { id: 1, name: 'Main', max_active: 3, limit_bps: null, running: false, order: [1] }
    await renderWith(<MainWindow />, { view: view([item({ id: 1 })], { queues: [stopped] }) })
    openSidebarQueues()
    fireEvent.click(await screen.findByRole('button', { name: /^Main/ }))
    const bar = await screen.findByRole('region', { name: 'Main' })
    expect(within(bar).getByText('Stopped')).toBeTruthy()
    expect(within(bar).getByText('Downloads at once: 3')).toBeTruthy()
    expect(within(bar).getByText(/Not scheduled/)).toBeTruthy()
    fireEvent.click(within(bar).getByRole('button', { name: /Start/ }))
    await waitFor(() => expect(ipc.called('start_queue')).toEqual([{ id: 1 }]))
  })

  it('table keys run the registry’s commands', async () => {
    const d = item({ id: 1, name: 'a.zip', state: 'downloading' })
    await renderWith(<MainWindow />, { view: view([d]) })
    const row = (await screen.findByText('a.zip')).closest('[role="row"]') as HTMLElement
    fireEvent.mouseDown(row, { button: 0 })
    fireEvent.keyDown(screen.getByRole('grid'), { key: ' ' })
    await waitFor(() => expect(ipc.called('pause_download')).toEqual([{ id: 1 }]))
  })

  it('Alt+Enter opens Properties; Alt alone opens the menu bar, as in Windows', async () => {
    const d = item({ id: 1, name: 'a.zip', state: 'completed' })
    await renderWith(<MainWindow />, { view: view([d]) })
    const row = (await screen.findByText('a.zip')).closest('[role="row"]') as HTMLElement
    fireEvent.mouseDown(row, { button: 0 })
    const grid = screen.getByRole('grid')
    fireEvent.keyDown(grid, { key: 'Alt', altKey: true })
    fireEvent.keyDown(grid, { key: 'Enter', altKey: true })
    fireEvent.keyUp(grid, { key: 'Alt' })
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'properties', download: 1 } }))
    expect(ipc.called('open_download')).toEqual([])
    expect(document.activeElement?.closest('[role="menubar"]')).toBeNull()
    fireEvent.keyDown(grid, { key: 'Alt', altKey: true })
    fireEvent.keyUp(grid, { key: 'Alt' })
    expect(document.activeElement?.closest('[role="menubar"]')).not.toBeNull()
  })

  it('the Network Inspector opens from the Tools menu', async () => {
    await renderWith(<MainWindow />, { view: view([]) })
    fireEvent.mouseDown(await screen.findByRole('menuitem', { name: 'Tools' }))
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Network Inspector…' }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'network', title: 'Network Inspector — VoltGet' } }))
  })
})

describe('Add Download', () => {
  it('sends a magnet link to Add Torrent rather than refusing it', async () => {
    await renderWith(<AddWindow />, { view: view([]) })
    fireEvent.change(screen.getByLabelText('URL'), { target: { value: 'magnet:?xt=urn:btih:abc' } })
    expect(await screen.findByText(/VoltGet opens it in Add Torrent/)).toBeTruthy()
    // Add Download itself cannot start it: a torrent is added from its own
    // window, which is one click away.
    expect((screen.getByRole('button', { name: 'Download Now' }) as HTMLButtonElement).disabled).toBe(true)
    fireEvent.click(screen.getByRole('button', { name: 'Add Torrent…' }))
    await waitFor(() =>
      expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'torrent', args: { magnet: 'magnet:?xt=urn:btih:abc' } } })
    )
  })

  it('a duplicate can go back to choose another name', async () => {
    const url = 'https://example.com/a.zip'
    ipc.handlers.set('probe_url', () => ({ final_url: url, file_name: 'a.zip', size: 10, content_type: null, range_capable: true, category: 'archives' }))
    ipc.handlers.set('find_existing', () => 5)
    await renderWith(<AddWindow />, { view: view([item({ id: 5, url, name: 'a.zip', state: 'completed' })]) })
    fireEvent.change(screen.getByLabelText('URL'), { target: { value: url } })
    await screen.findByText('10 B', {}, { timeout: 3000 })
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    const dialog = await screen.findByRole('alertdialog')
    fireEvent.click(within(dialog).getByRole('button', { name: 'Choose Another Name' }))
    await waitFor(() => expect(document.activeElement?.id).toBe('add-name'))
    expect(ipc.called('create_download')).toEqual([])
  })
})

// Referenced so a missing command id fails to compile here, not at runtime.
export const _ids: CommandId[] = ['network', 'showMain', 'togglePause']
