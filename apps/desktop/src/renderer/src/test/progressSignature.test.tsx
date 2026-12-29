// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The unified compact Progress window's signature parts, held to the Core:
 * the V lit by area (not height), a torrent's DOWNLOAD and UPLOAD kept apart,
 * connected peers and seeds with their sources named, seeding as a phase of
 * the same window, and the energy lines saying only what the transfer does.
 * Values like 42 peers or 18 seeds are this file's fixtures, nothing more.
 */
import { afterEach, describe, expect, it } from 'vitest'
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { phaseOf, ProgressWindow, SEEDS_POLL_MS } from '../windows/ProgressWindow'
import { V_HEIGHT, vLevel, vLitArea } from '../windows/ProgressChrome'
import type { CoreInterface, CoreTorrentSummary } from '../tauri/contract'
import type { DownloadItem } from '../tauri/store'

const MIB = 1024 * 1024
const GIB = 1024 * MIB

afterEach(() => {
  delete window.__VOLTGET_WINDOW__
})

const torrentSummary = (p: Partial<CoreTorrentSummary> = {}): CoreTorrentSummary => ({ phase: 'downloading', info_hash: 'ab'.repeat(20), uploaded_bytes: 2 * GIB, upload_bps: 1.1 * MIB, peers_connected: 42, peers_known: 180, seeded_secs: 0, seed_waiting: false, ...p })

const torrent = (p: Partial<DownloadItem> = {}): DownloadItem =>
  item({
    id: 1,
    name: 'ubuntu-26.04-desktop-amd64.iso',
    protocol: 'bittorrent' as never,
    url: 'magnet:?xt=urn:btih:' + 'ab'.repeat(20),
    state: 'downloading',
    total: 5 * GIB,
    done: 2.1 * GIB,
    speed: 13.8 * MIB,
    eta: 230,
    torrent: torrentSummary(),
    // A torrent's networks: the Core's verified-byte attribution, without a kind.
    sources: [
      { interfaceId: 11, name: 'Ethernet', localIp: null, speed: 6.4 * MIB, bytes: 1, connections: 0 },
      { interfaceId: 12, name: 'Wi-Fi', localIp: null, speed: 7.4 * MIB, bytes: 1, connections: 0 }
    ],
    ...p
  })

const ADAPTERS: CoreInterface[] = [
  { id: 11, name: 'Ethernet', description: '', kind: 'ethernet', is_up: true, usable: true, eligible_by_default: true, multiwan_eligible: true, ipv4: [], ipv6: [], unusable_reason: null, metered: 'unmetered', link_speed_bps: null },
  { id: 12, name: 'Wi-Fi', description: '', kind: 'wifi', is_up: true, usable: true, eligible_by_default: true, multiwan_eligible: true, ipv4: [], ipv6: [], unusable_reason: null, metered: 'unmetered', link_speed_bps: null }
]

const health = (seeds: number) => () => ({ verdict: 'available', seeds_connected: seeds, peers_connected: 42, distributed_copies_milli: 0, missing_pieces: 0, unavailable_pieces: 0, reported_seeds: null, reported_peers: null })

async function open(d: DownloadItem) {
  window.__VOLTGET_WINDOW__ = { kind: 'progress', download: d.id, args: null }
  const r = await renderWith(<ProgressWindow />, { view: view([d], { interfaces: ADAPTERS }) })
  await screen.findAllByText(d.name)
  return r
}

const figures = (c: Element) => Array.from(c.querySelectorAll('.pw-fig')).map((f) => [f.querySelector('dt')!.textContent, f.querySelector('dd bdi')!.textContent])
const context = (c: Element) => Array.from(c.querySelectorAll('.pw-ctx-item')).map((i) => i.textContent)
const buttons = (c: Element) => Array.from(c.querySelectorAll('.tool-buttons button')).map((b) => b.textContent)

describe('the V is lit by area', () => {
  it('at 0, 25, 42, 50, 75 and 100 % the yellow is that share of the V, to half a percent', () => {
    for (const f of [0, 0.25, 0.42, 0.5, 0.75, 1]) expect(Math.abs(vLitArea(vLevel(f)) - f)).toBeLessThan(0.005)
    expect(vLevel(0)).toBe(V_HEIGHT)
    expect(vLevel(1)).toBe(0)
  })

  it('a level at the fraction of the V’s height would under-report: 42 % of its height lights about a quarter of it', () => {
    expect(vLitArea(V_HEIGHT * (1 - 0.42))).toBeCloseTo(0.263, 2)
    // So the level for 42 % sits well above 42 % of the height.
    expect(1 - vLevel(0.42) / V_HEIGHT).toBeGreaterThan(0.55)
  })

  it('more progress never lights less', () => {
    let last = -1
    for (let f = 0; f <= 1.0001; f += 0.01) {
      const lit = vLitArea(vLevel(Math.min(1, f)))
      expect(lit).toBeGreaterThanOrEqual(last - 1e-9)
      last = lit
    }
  })
})

describe('a torrent in the same window', () => {
  it('DOWNLOAD and UPLOAD apart, never added; its networks from the Core’s attribution, drawn by their adapters’ kind', async () => {
    ipc.handlers.set('torrent_health', health(18))
    const { container } = await open(torrent())
    expect(figures(container)).toEqual([
      ['Download', '13.8 MB/s'],
      ['Upload', '1.10 MB/s']
    ])
    // No sum of the two anywhere, and no Connections figure for a torrent.
    expect(container.textContent).not.toContain('14.9 MB/s')
    expect(container.querySelector('.pw-fig.is-connections')).toBeNull()
    // Volt Boost's rail from the per-network bytes the Core verified.
    expect(within(screen.getByRole('list', { name: 'Networks' })).getAllByRole('listitem').map((n) => n.textContent)).toEqual(['Ethernet6.40 MB/s', 'Wi-Fi7.40 MB/s'])
    const glyphs = Array.from(container.querySelectorAll('.pw-rail-icon svg')).map((s) => (s.getAttribute('class') ?? '').split(' ').find((c) => c.startsWith('lucide-') && c !== 'lucide'))
    expect(glyphs).toEqual(['lucide-ethernet-port', 'lucide-wifi'])
    // No badge or heading naming the protocol in the window's body.
    expect(container.querySelector('.tool-body')!.textContent).not.toMatch(/bittorrent|torrent properties/i)
  })

  it('connected peers from the progress event; connected seeds from the Core’s torrent health, a dash until it answers, never a 0 it did not say', async () => {
    let answer: ((v: unknown) => void) | null = null
    ipc.handlers.set('torrent_health', () => new Promise((r) => (answer = r)))
    const { container } = await open(torrent())
    expect(context(container)).toEqual(['Connected peers42', 'Connected seeds—'])
    await act(async () => answer!(health(18)()))
    await waitFor(() => expect(context(container)).toEqual(['Connected peers42', 'Connected seeds18']))
    expect(ipc.called('torrent_health')).toEqual([{ id: 1 }])
  })

  it('reads the seeds again every two seconds while shown, and stops when the window closes', async () => {
    ipc.handlers.set('torrent_health', health(18))
    const { unmount } = await open(torrent())
    await waitFor(() => expect(ipc.called('torrent_health')).toHaveLength(1))
    await act(async () => void (await new Promise((r) => setTimeout(r, SEEDS_POLL_MS + 100))))
    expect(ipc.called('torrent_health').length).toBeGreaterThanOrEqual(2)
    unmount()
    const after = ipc.called('torrent_health').length
    await new Promise((r) => setTimeout(r, SEEDS_POLL_MS + 100))
    expect(ipc.called('torrent_health')).toHaveLength(after)
  }, 10_000)

  it('paused: no live rates and no swarm counted, the bytes it has kept', async () => {
    ipc.handlers.set('torrent_health', health(18))
    const { container } = await open(torrent({ state: 'paused', speed: 0, eta: null, sources: [] }))
    expect(figures(container)).toEqual([
      ['Download', '—'],
      ['Upload', '—']
    ])
    expect(context(container)).toEqual(['Connected peers—', 'Connected seeds—'])
    expect(ipc.called('torrent_health')).toEqual([])
    expect(container.querySelector('.pw-hero')!.classList.contains('is-idle')).toBe(true)
  })

  it('searching for metadata: no size, no percentage, an indeterminate bar', async () => {
    const { container } = await open(torrent({ total: null, done: 0, speed: 0, eta: null, sources: [], torrent: torrentSummary({ phase: 'fetching_metadata', upload_bps: 0, peers_connected: 6 }) }))
    expect(container.querySelector('.pw-pct')!.textContent).toBe('—')
    expect(screen.getByRole('progressbar').className).toContain('indeterminate')
    expect(screen.getByRole('status').textContent).toBe('Fetching metadata')
  })
})

describe('seeding: the same window, not a completion view', () => {
  const seeding = () => torrent({ state: 'completed', done: 5 * GIB, speed: 0, eta: null, sources: [], torrent: torrentSummary({ phase: 'seeding', uploaded_bytes: 4.2 * GIB, seeded_secs: 3720 }) })

  it('is a phase of its own: a seeding torrent is not "complete", a finished one not seeding is', () => {
    expect(phaseOf(seeding())).toBe('seeding')
    expect(phaseOf(torrent({ state: 'completed', torrent: torrentSummary({ phase: 'complete' }) }))).toBe('completed')
    expect(phaseOf(torrent({ state: 'completed', torrent: torrentSummary({ phase: 'complete', seed_waiting: true }) }))).toBe('seeding')
  })

  it('a whole V and bar, UPLOAD and SHARE RATIO, the upload graph, what it has given and to whom', async () => {
    ipc.handlers.set('torrent_health', health(18))
    const { container } = await open(seeding())
    expect(screen.getByRole('status').textContent).toBe('Seeding')
    expect(container.querySelector('.pw-volt')!.getAttribute('data-fill')).toBe('1')
    expect(container.querySelector('.pw-pct')!.textContent).toBe('100%')
    expect(container.querySelector('.pw-eta')!.textContent).toBe('Seeding')
    expect(figures(container)).toEqual([
      ['Upload', '1.10 MB/s'],
      ['Share ratio', '0.84']
    ])
    // No download rate shown as if it were still downloading.
    expect(container.querySelector('.pw-fig.is-download')).toBeNull()
    expect(container.querySelector('.pw-legend')!.textContent).toBe('Upload (1.10 MB/s)')
    await waitFor(() => expect(context(container)).toEqual(['Uploaded4.20 GB', 'Connected peers42', 'Connected seeds18', 'Seeded for1 hr 2 min']))
    // No Volt Boost split of uploads: the Core gives none.
    expect(container.querySelector('.pw-rail')).toBeNull()
    expect(container.querySelector('.pw-hero')!.classList.contains('is-out')).toBe(true)
    expect(screen.queryByText('Download complete')).toBeNull()
  })

  it('its actions: Stop Seeding (the Core’s) and Open; no Pause Seeding the Core cannot do', async () => {
    const { container } = await open(seeding())
    expect(buttons(container)).toEqual(['More Details', 'Advanced Settings', 'Open Folder', 'Stop Seeding', 'Open'])
    fireEvent.click(screen.getByRole('button', { name: 'Stop Seeding' }))
    await waitFor(() => expect(ipc.called('stop_seeding')).toEqual([{ id: 1 }]))
    expect(ipc.called('pause_download')).toEqual([])
    expect(ipc.called('remove_download')).toEqual([])
    expect(ipc.called('remove_download_undoable')).toEqual([])
  })
})

describe('the energy lines say only what the transfer does', () => {
  it('in while bytes arrive; still while paused or waiting; faint once it failed', async () => {
    const http = (p: Partial<DownloadItem>) => item({ id: 1, name: 'a.iso', state: 'downloading', total: 100, done: 40, speed: 5 * MIB, ...p })
    const flow = async (d: DownloadItem) => {
      const { container, unmount } = await open(d)
      const cls = container.querySelector('.pw-hero')!.className
      unmount()
      delete window.__VOLTGET_WINDOW__
      return cls
    }
    expect(await flow(http({}))).toContain('is-in')
    expect(await flow(http({ speed: 0 }))).toContain('is-idle')
    expect(await flow(http({ state: 'paused', speed: 0 }))).toContain('is-idle')
    expect(await flow(http({ state: 'failed', speed: 0, error: { kind: 'network', message: 'timed out', code: 'timeout', retryable: true } as never }))).toContain('is-out-of-service')
  })
})
