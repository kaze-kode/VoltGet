// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The fidelity and latency pass: a spare Progress window takes its download
 * and shows the state it already holds; networks lay out by count without
 * the window growing; the graph starts from the Core's recorded history; a
 * command's button acknowledges at once and settles on the Core's state;
 * an empty selection takes no room; narrow windows give up columns in
 * priority order; a new window opens in its theme's colour.
 */
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc, windowApi } from './setup'
import { CoreStore } from '../tauri/store'
import { spareReady } from '../tauri/native'
import { EXPECTED_CONTRACT_VERSION, type CoreSnapshot } from '../tauri/contract'
import { item, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import { ProgressWindow } from '../windows/ProgressWindow'
import { graphedNetworks, NO_RAIL_PICK, pickRail, RAIL_NETWORKS, RAIL_SWAP_HOLD_MS } from '../windows/ProgressTelemetry'
import { columnDef, defaultLayout, fittedColumns, visibleColumns, withWidth } from '../model/columns'
import { ACTION_ICON, isFilled } from '../ui/icons'
import { COMMANDS } from '../model/commands'
import type { SourceLink } from '../tauri/store'

const MIB = 1024 * 1024

afterEach(() => {
  delete window.__VOLTGET_WINDOW__
})

const net = (id: number, name: string, speed: number, extra: Partial<SourceLink> = {}): SourceLink => ({ interfaceId: id, name, localIp: null, speed, bytes: 1, connections: speed > 0 ? 4 : 0, ...extra })
const running = (sources: SourceLink[], p = {}) =>
  item({
    id: 1,
    name: 'ubuntu.iso',
    state: 'downloading',
    total: 100 * MIB,
    done: 42 * MIB,
    speed: sources.reduce((a, s) => a + s.speed, 0),
    eta: 60,
    sources,
    boost: { state: 'active', active_connections: 4 * sources.length } as never,
    ...p
  })

describe('a spare Progress window', () => {
  let targetListeners: ((e: { payload: unknown }) => void)[] = []
  it('shows only its empty frame until the shell gives it a download, then that download at once', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'progress', download: null, args: null, spare: true }
    const { container } = await renderWith(<ProgressWindow />, { view: view([running([net(1, 'Ethernet', 5 * MIB)])]) })
    // Nothing of any download: no name, no number.
    expect(container.querySelector('.pw-spare')).toBeTruthy()
    expect(screen.queryByText('ubuntu.iso')).toBeNull()
    expect(container.textContent).not.toMatch(/\d/)
    // The shell's event: the state the window already holds, straight away.
    await waitFor(() => expect(ipc.listeners.get('voltget://progress_target')?.size).toBeGreaterThan(0))
    targetListeners = [...ipc.listeners.get('voltget://progress_target')!]
    act(() => ipc.emit('voltget://progress_target', { download: 1 }))
    expect(await screen.findByText('ubuntu.iso')).toBeTruthy()
    expect(screen.getByText('42%')).toBeTruthy()
    expect(container.querySelector('.pw-spare')).toBeNull()
  })

  // The real lifecycle: a spare starts with the Core's state as it was, and
  // the download it is then given is usually newer than anything its page
  // has read (made while it waited, hidden, its timers throttled).
  const summary = (id: number, state: string) => ({ id, url: `https://a.example/${id}`, file_name: `file-${id}.bin`, destination: `C:\\d\\file-${id}.bin`, state, total_bytes: 100, downloaded_bytes: 10, speed_bps: 0, eta_seconds: null, created_at_unix: 1, error: null, queue_id: 1, waiting: null, category: 'other' })
  const snapshotOf = (downloads: unknown[]) => ({ contract_version: EXPECTED_CONTRACT_VERSION, downloads, interfaces: [], settings: { global_limit_bps: null, acceleration: 'automatic', metered_networks: 'ask', download_dir: null, category_folders: false, max_connections_per_download: null, proxy: null }, aggregate_speed_bps: 0, queues: [], schedule: [], categories: [], default_download_dir: 'C:\\d' }) as unknown as CoreSnapshot
  const spareWithCore = async (core: () => unknown[]) => {
    ipc.handlers.set('contract_version', () => EXPECTED_CONTRACT_VERSION)
    ipc.handlers.set('get_snapshot', () => snapshotOf(core()))
    window.__VOLTGET_WINDOW__ = { kind: 'progress', download: null, args: null, spare: true }
    const store = new CoreStore()
    await store.start({ progress: true })
    const r = await renderWith(<ProgressWindow />, { store })
    // A page listens for its download once (`native.ts`); the test's IPC is
    // reset between tests, so give it back the listener it already has.
    ipc.listeners.set('voltget://progress_target', new Set(targetListeners))
    windowApi.close.mockClear()
    return r
  }

  it('given a download newer than its page has read, shows it rather than closing as if it were gone', async () => {
    let downloads = [summary(1, 'completed')]
    await spareWithCore(() => downloads)
    // The Core makes download 2 and the shell hands it over at once, before
    // this page has re-read anything.
    downloads = [summary(1, 'completed'), summary(2, 'downloading')]
    act(() => {
      ipc.emit('voltget://download_created', { id: 2 })
      ipc.emit('voltget://progress_target', { download: 2 })
    })
    expect(await screen.findByText('file-2.bin')).toBeTruthy()
    expect(windowApi.close).not.toHaveBeenCalled()
  })

  it('a former spare whose page started again shows the download it was given, not an empty frame', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'progress', download: null, args: null, spare: true }
    // The shell knows this window shows download 1 (`progress_spare_ready`).
    ipc.handlers.set('progress_spare_ready', () => 1)
    const { container } = await renderWith(<ProgressWindow />, { view: view([running([net(1, 'Ethernet', 5 * MIB)])]) })
    expect(container.querySelector('.pw-spare')).toBeTruthy()
    await act(() => spareReady())
    expect(await screen.findByText('ubuntu.iso')).toBeTruthy()
    expect(container.querySelector('.pw-spare')).toBeNull()
  })

  it('a new spare saying it is ready stays empty', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'progress', download: null, args: null, spare: true }
    ipc.handlers.set('progress_spare_ready', () => null)
    const { container } = await renderWith(<ProgressWindow />, { view: view([running([net(1, 'Ethernet', 5 * MIB)])]) })
    await act(() => spareReady())
    expect(container.querySelector('.pw-spare')).toBeTruthy()
    expect(screen.queryByText('ubuntu.iso')).toBeNull()
  })

  it('given a download the Core no longer has, closes once the Core has said so', async () => {
    await spareWithCore(() => [summary(1, 'completed')])
    act(() => ipc.emit('voltget://progress_target', { download: 9 }))
    await waitFor(() => expect(windowApi.close).toHaveBeenCalled())
  })
})

describe('events sent to one window', () => {
  // The shell sends a spare its download, and a window its arguments, with
  // `emit_to(label, …)`. The event module's `listen` hears such an event in
  // every window; the real app showed every former spare taking every later
  // download (two windows on one download, none on the other). Each must be
  // heard on the window itself.
  it('a spare hears its download, and any window its arguments, on itself alone', async () => {
    vi.resetModules()
    const native = await import('../tauri/native')
    const events = await import('@tauri-apps/api/event')
    window.__VOLTGET_WINDOW__ = { kind: 'progress', download: null, args: null, spare: true }
    await native.listenForTarget()
    await native.onWindowArgs(() => undefined)
    const onWindow = windowApi.listen.mock.calls.map((c) => c[0])
    const global = vi.mocked(events.listen).mock.calls.map((c) => c[0])
    expect(onWindow).toEqual(expect.arrayContaining(['voltget://progress_target', 'voltget://window_args']))
    expect(global).not.toContain('voltget://progress_target')
    expect(global).not.toContain('voltget://window_args')
  })
})

describe('networks by count', () => {
  const layout = async (sources: SourceLink[]): Promise<Element> => {
    window.__VOLTGET_WINDOW__ = { kind: 'progress', download: 1, args: null }
    const { container } = await renderWith(<ProgressWindow />, { view: view([running(sources)]) })
    await screen.findByText('ubuntu.iso')
    return container.querySelector('.pw-hero')!
  }
  const items = (hero: Element): (string | null)[] => within(hero as HTMLElement).getAllByRole('listitem').map((n) => n.textContent)

  // Owner addendum (Multi-WAN in the Progress window): "Volt Boost · N
  // networks active" over at most two named networks, "+N" for the other
  // networks carrying bytes. Every case here is a synthetic fixture, not
  // proof of real Multi-WAN hardware.
  it('one: Volt Boost’s line counts it, the network named with its speed, no share bar and no invented symmetry', async () => {
    const hero = await layout([net(1, 'Ethernet', 5 * MIB)])
    expect(hero.querySelector('.pw-rail-title')!.textContent).toBe('Volt Boost · 1 network active')
    expect(hero.querySelector('.pw-rail.is-boost')).toBeNull()
    expect(items(hero)).toEqual(['Ethernet5.00 MB/s'])
    expect(hero.querySelector('.pw-share')).toBeNull()
  })

  it('one, with no Volt Boost telemetry: a single quiet line, no Volt Boost claimed', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'progress', download: 1, args: null }
    const { container } = await renderWith(<ProgressWindow />, { view: view([running([net(1, 'Ethernet', 5 * MIB)], { boost: null })]) })
    await screen.findByText('ubuntu.iso')
    expect(container.querySelector('.pw-rail.is-single')).toBeTruthy()
    expect(container.querySelector('.pw-rail')!.textContent).toBe('Ethernet5.00 MB/s')
  })

  it('none carrying: Volt Boost’s own state, no count, no share bar, no "+N"', async () => {
    const hero = await layout([net(1, 'Ethernet', 0, { connections: 2 }), net(2, 'Wi-Fi', 0, { connections: 1 })])
    expect(hero.querySelector('.pw-rail-title')!.textContent).toBe('Volt Boost · Active')
    expect(items(hero)).toEqual(['EthernetIdle', 'Wi-FiIdle'])
    expect(hero.querySelector('.pw-share')).toBeNull()
    expect(hero.querySelector('.pw-rail-more')).toBeNull()
  })

  it('one carrying, one unavailable: only the one counted; the other named with what happened', async () => {
    const hero = await layout([net(1, 'Ethernet', 6.4 * MIB), net(2, 'Wi-Fi', 0, { state: 'offline', failure: 'connection_failed' })])
    expect(hero.querySelector('.pw-rail-title')!.textContent).toBe('Volt Boost · 1 network active')
    expect(items(hero)).toEqual(['Ethernet6.40 MB/s', 'Wi-FiUnavailableConnection failed'])
    expect(hero.querySelector('.pw-share')).toBeNull()
  })

  it('three — Ethernet, Wi-Fi and Cellular: two named, "+1", the Cellular one in its tooltip; More Details lists all three', async () => {
    const hero = await layout([net(1, 'Ethernet', 6.4 * MIB, { kind: 'ethernet' }), net(2, 'Wi-Fi', 5 * MIB, { kind: 'wifi' }), net(3, 'Cellular', 1.2 * MIB, { kind: 'mobile' })])
    expect(hero.querySelector('.pw-rail-title')!.textContent).toBe('Volt Boost · 3 networks active')
    expect(items(hero)).toEqual(['Ethernet6.40 MB/s', 'Wi-Fi5.00 MB/s', '+1'])
    const more = within(hero as HTMLElement).getByRole('button', { name: '+1 network · More Details' })
    expect(more.title).toBe('Cellular 1.20 MB/s · More Details › Networks')
    expect(hero.querySelectorAll('.pw-share i')).toHaveLength(3)
    // "+N" opens More Details at its Networks: every network, its speed, its share, what it is doing.
    fireEvent.click(more)
    const table = await screen.findByRole('table', { name: 'Networks' })
    expect(Array.from(table.querySelectorAll('tr')).map((r) => Array.from(r.children).map((c) => c.textContent))).toEqual([
      ['Ethernet', '6.40 MB/s', '50%', 'Active'],
      ['Wi-Fi', '5.00 MB/s', '39%', 'Active'],
      ['Cellular', '1.20 MB/s', '9%', 'Active']
    ])
    await waitFor(() => expect(document.activeElement).toBe(table))
    expect(screen.getByRole('button', { name: 'Less Details' })).toBeTruthy()
  })

  it('four: two named and "+2", the real count of the others carrying; a connected network at 0 B/s is not counted', async () => {
    const hero = await layout([net(1, 'Ethernet', 6.4 * MIB), net(2, 'Wi-Fi', 5 * MIB), net(3, 'Cellular', 2 * MIB), net(4, 'USB 5G', MIB), net(5, 'Hotspot', 0, { connections: 1 })])
    expect(hero.querySelector('.pw-rail-title')!.textContent).toBe('Volt Boost · 4 networks active')
    expect(items(hero)).toEqual(['Ethernet6.40 MB/s', 'Wi-Fi5.00 MB/s', '+2'])
    // The idle one is in More Details, with no share.
    fireEvent.click(screen.getByRole('button', { name: 'More Details' }))
    const rows = Array.from((await screen.findByRole('table', { name: 'Networks' })).querySelectorAll('tr'))
    expect(rows.map((r) => r.lastElementChild!.textContent)).toEqual(['Active', 'Active', 'Active', 'Active', 'Idle'])
    expect(rows[4].children[2].textContent).toBe('—')
  })

  it('a long adapter name: the rail’s label may be shortened; its tooltip and More Details have it whole', async () => {
    const long = 'Intel(R) Wi-Fi 7 BE200 320MHz Wireless Network Adapter #2'
    const hero = await layout([net(1, 'Ethernet', 6.4 * MIB), net(2, long, 5 * MIB)])
    const li = within(hero as HTMLElement).getAllByRole('listitem')[1]
    expect(li.title).toBe(long)
    expect(li.querySelector('.pw-rail-name')!.textContent).toBe(long)
    fireEvent.click(screen.getByRole('button', { name: 'More Details' }))
    expect(within(await screen.findByRole('table', { name: 'Networks' })).getByText(long)).toBeTruthy()
  })

  it('which two are named: the strongest, kept through a short burst; a clearly faster one takes the slower place only once it has held', () => {
    const at = (speeds: number[]): SourceLink[] => speeds.map((v, i) => net(i + 1, `N${i + 1}`, v))
    let p = pickRail(at([6, 5, 1]), NO_RAIL_PICK, 0)
    expect(p.ids).toEqual([1, 2])
    // N3 bursts past N2 for a moment: nothing moves.
    p = pickRail(at([6, 5, 9]), p, 1000)
    p = pickRail(at([6, 5, 1]), p, 2000)
    expect(p.ids).toEqual([1, 2])
    expect(p.challenger).toBeNull()
    // Only a little faster: never a reason to move.
    p = pickRail(at([6, 5, 6]), p, 3000)
    p = pickRail(at([6, 5, 6]), p, 3000 + RAIL_SWAP_HOLD_MS + 1)
    expect(p.ids).toEqual([1, 2])
    // Clearly faster, and held: it takes the slower named one's place.
    p = pickRail(at([6, 5, 9]), p, 10000)
    expect(p.ids).toEqual([1, 2])
    p = pickRail(at([6, 5, 9]), p, 10000 + RAIL_SWAP_HOLD_MS)
    expect(p.ids).toEqual([1, 3])
    // A named network that stops carrying gives its place at once.
    p = pickRail(at([0, 5, 9]).filter((s) => s.speed > 0), p, 14000)
    expect(p.ids).toEqual([3, 2])
  })

  it('two: Volt Boost combines them, each named with its speed, their shares in one thin bar', async () => {
    const hero = await layout([net(1, 'Ethernet', 5 * MIB), net(2, 'Wi-Fi', 4 * MIB)])
    expect(hero.querySelector('.pw-rail.is-boost')).toBeTruthy()
    expect(items(hero)).toEqual(['Ethernet5.00 MB/s', 'Wi-Fi4.00 MB/s'])
    expect(hero.querySelectorAll('.pw-share i')).toHaveLength(2)
    expect(hero.querySelector('.pw-anchor .pw-volt')).toBeTruthy()
    // One list of the networks.
    expect(within(hero as HTMLElement).getAllByRole('list')).toHaveLength(1)
  })

  it('a network being verified says so instead of a speed, and is not counted as combined', async () => {
    const hero = await layout([net(1, 'Ethernet', 5 * MIB), net(3, 'USB 5G', 0, { source: 'verifying', connections: 0 })])
    expect(items(hero)).toEqual(['Ethernet5.00 MB/s', 'USB 5GVerifyingVerifying source…'])
    expect(hero.querySelector('.pw-share')).toBeNull()
  })

  it('more than two: the two strongest named, in the Core’s order; the rest counted, and Volt Boost reports them all', async () => {
    const six = [1, 2, 3, 4, 5, 6].map((i) => net(i, `Net ${i}`, i * MIB))
    const hero = await layout(six)
    const list = items(hero)
    expect(list).toHaveLength(RAIL_NETWORKS + 1)
    expect(list).toEqual(['Net 55.00 MB/s', 'Net 66.00 MB/s', '+4'])
    // Its number is isolated left to right, so the line is read as a whole.
    expect(hero.querySelector('.pw-rail-title')!.textContent).toBe('Volt Boost · 6 networks active')
    // Every carrying network has its share in the bar, the counted ones too.
    expect(hero.querySelectorAll('.pw-share i')).toHaveLength(6)
    // The graph draws the total and the strongest three: nothing merged.
    expect(graphedNetworks(six).map((s) => s.name)).toEqual(['Net 6', 'Net 5', 'Net 4'])
  })
})

describe('the throughput graph', () => {
  it('starts from the history the Core kept, not from an empty right edge', async () => {
    const now = Date.now()
    ipc.handlers.set('get_download', () => ({
      throughput: Array.from({ length: 50 }, (_, i) => ({ at_unix_ms: now - (50 - i) * 1000, speed_bps: (i === 20 ? 9 : 4) * MIB, links: [{ interface_id: 1, speed_bps: 4 * MIB }] }))
    }))
    window.__VOLTGET_WINDOW__ = { kind: 'progress', download: 1, args: null }
    await renderWith(<ProgressWindow />, { view: view([running([net(1, 'Ethernet', 4 * MIB)])]) })
    // The peak is a recorded one: 9 MB/s, forty seconds before this window.
    await waitFor(() => expect(screen.getByRole('img', { name: /peak 9\.00 MB\/s/ })).toBeTruthy())
    expect(ipc.called('get_download')).toEqual([{ id: 1 }])
  })
})

describe('buttons acknowledge at once and the Core settles them', () => {
  it('Pause in the Progress window waits for the Core, then shows Resume', async () => {
    let resolvePause: () => void = () => undefined
    ipc.handlers.set('pause_download', () => new Promise<void>((r) => (resolvePause = r)))
    window.__VOLTGET_WINDOW__ = { kind: 'progress', download: 1, args: null }
    const d = running([net(1, 'Ethernet', 5 * MIB)])
    const { store } = await renderWith(<ProgressWindow />, { view: view([d]) })
    const pause = await screen.findByRole('button', { name: 'Pause' })
    fireEvent.click(pause)
    // Acknowledged: busy at once, not a dead button, and not yet "Paused".
    expect(pause.getAttribute('aria-busy')).toBe('true')
    expect(pause.hasAttribute('disabled')).toBe(true)
    expect(screen.queryByRole('button', { name: 'Resume' })).toBeNull()
    resolvePause()
    // Settled by the Core's state, not by the click.
    act(() => store.set(view([{ ...d, state: 'paused', speed: 0, eta: null, sources: [] }])))
    expect(await screen.findByRole('button', { name: 'Resume' })).toBeTruthy()
    expect(screen.getByRole('button', { name: 'Resume' }).getAttribute('aria-busy')).toBe('false')
  })

  it('Pause in the main window’s details pane does the same', async () => {
    ipc.handlers.set('pause_download', () => new Promise<void>(() => undefined))
    const d = running([net(1, 'Ethernet', 5 * MIB)])
    await renderWith(<MainWindow />, { view: view([d]) })
    fireEvent.mouseDown(within(screen.getByRole('grid')).getAllByRole('row')[1])
    const pane = await screen.findByRole('region', { name: 'Selected download' })
    const pause = within(pane).getByRole('button', { name: 'Pause' })
    fireEvent.click(pause)
    await waitFor(() => expect(pause.getAttribute('aria-busy')).toBe('true'))
  })
})

describe('the details pane', () => {
  it('with nothing selected is a thin strip with no actions', async () => {
    await renderWith(<MainWindow />, { view: view([item({ id: 1, name: 'a.zip', state: 'queued' })]) })
    const pane = screen.getByRole('region', { name: 'Selected download' })
    expect(pane.classList.contains('is-empty')).toBe(true)
    expect(within(pane).queryAllByRole('button')).toHaveLength(0)
  })
})

describe('a narrow window', () => {
  const layout = defaultLayout()
  const cols = visibleColumns(layout)
  const ids = (w: number, l = layout): string[] => fittedColumns(cols, l, w).map((c) => c.id)

  it('gives up Source, then Size, then Time left — never Name, Progress, Status or Speed', () => {
    expect(ids(1100)).toEqual(['name', 'size', 'progress', 'status', 'speed', 'eta', 'source'])
    expect(ids(760)).toEqual(['name', 'size', 'progress', 'status', 'speed', 'eta'])
    expect(ids(680)).toEqual(['name', 'progress', 'status', 'speed', 'eta'])
    expect(ids(560)).toEqual(['name', 'progress', 'status', 'speed'])
    expect(ids(200)).toEqual(['name', 'progress', 'status', 'speed'])
  })

  it('keeps a column the user sized, and takes nothing out of the saved layout', () => {
    const sized = withWidth(layout, 'source', 200)
    expect(ids(760, sized)).toContain('source')
    expect(ids(760, sized)).not.toContain('eta')
    expect(visibleColumns(sized).map((c) => c.id)).toContain('eta')
    expect(columnDef('name').yields).toBeUndefined()
  })
})

describe('one icon language', () => {
  it('the same glyph for the same action in every window, and only transport glyphs filled', () => {
    expect(COMMANDS.resume.icon).toBe(ACTION_ICON.resume)
    expect(COMMANDS.pause.icon).toBe(ACTION_ICON.pause)
    expect(COMMANDS.openFolder.icon).toBe(ACTION_ICON.openFolder)
    expect(COMMANDS.remove.icon).toBe(ACTION_ICON.remove)
    expect(COMMANDS.properties.icon).toBe(ACTION_ICON.properties)
    expect(COMMANDS.pauseAll.icon).not.toBe(ACTION_ICON.pause)
    for (const k of ['resume', 'pause', 'stop'] as const) expect(isFilled(ACTION_ICON[k])).toBe(true)
    for (const k of ['openFolder', 'remove', 'properties', 'details'] as const) expect(isFilled(ACTION_ICON[k])).toBe(false)
  })
})

describe('a new window opens in its theme', () => {
  it('the page is the theme’s colour before any stylesheet loads', () => {
    const html = readFileSync(resolve(__dirname, '../../index.html'), 'utf8')
    expect(html).toMatch(/html \{ background: #f5f8fe;/)
    // Obsidian: the owner's dark base, the same in every window.
    expect(html).toMatch(/prefers-color-scheme: dark\) \{ html \{ background: #070d10;/)
    const tokens = readFileSync(resolve(__dirname, '../styles/tokens.css'), 'utf8')
    // The same colours as the tokens and the shell's `windows::background`.
    expect(tokens).toMatch(/--bg: #070d10;/)
    expect(tokens).toMatch(/--bg: #f5f8fe;/)
    const shell = readFileSync(resolve(__dirname, '../../../../src-tauri/src/windows.rs'), 'utf8')
    expect(shell).toMatch(/Color\(0x07, 0x0d, 0x10, 0xff\)/)
    expect(shell).toMatch(/Color\(0xf5, 0xf8, 0xfe, 0xff\)/)
    // The Progress and completion windows stand on the same ground.
    const css = readFileSync(resolve(__dirname, '../styles/desktop.css'), 'utf8')
    expect(css).toMatch(/--pw-bg: #070d10;/)
    expect(css).toMatch(/--cw-bg: #070d10;/)
  })
})
