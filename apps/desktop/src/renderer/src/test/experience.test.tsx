// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The Ultimate UI Experience refinements, as behaviour:
 *
 * - double-click (and Enter): the live Progress window for a download that
 *   is actively transferring, its Properties for anything else; never a
 *   transfer change; one window per download, however fast the clicks;
 * - Alt+Enter is always Properties;
 * - the toolbar's Torrent opens the settings every torrent shares
 *   (Options › Torrents), never one download's Properties;
 * - a row's menu follows the download's technology and state: no address
 *   items for a torrent, Torrent Tools only for one torrent, Seeding Activity
 *   for one that seeds; right-click keeps a selection it lands in;
 * - menus open on intent: a closed menu bar does not open on hover, a
 *   submenu waits for the pointer to rest and survives a diagonal move;
 * - the primary button reads Add Download (it adds links, magnets, torrent
 *   files and batches); commands that open the address dialog keep Add URL;
 * - the torrent listening port field is as wide as what it says when empty.
 */
import { readdirSync, readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { act, cleanup, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import { OptionsWindow } from '../windows/OptionsWindow'
import { COMMANDS, primaryAction } from '../model/commands'
import { ACTION_ICON, Glyph, ICON, STROKE, TorrentExchange } from '../ui/icons'
import { SUBMENU_GRACE_MS, SUBMENU_OPEN_MS } from '../ui/Menu'
import type { CoreTorrentSummary } from '../tauri/contract'
import type { DownloadItem } from '../tauri/store'

const swarm = (phase: CoreTorrentSummary['phase']): CoreTorrentSummary => ({ phase, info_hash: 'ab'.repeat(20), uploaded_bytes: 0, upload_bps: 0, peers_connected: 2, peers_known: 5 })
const torrent = (p: Partial<DownloadItem> & { id: number }): DownloadItem => item({ protocol: 'bittorrent' as never, url: '', torrent: swarm('downloading'), ...p })

const httpActive = item({ id: 1, name: 'http-active.iso', state: 'downloading', done: 400, speed: 1000 })
const httpPaused = item({ id: 2, name: 'http-paused.iso', state: 'paused', done: 500 })
const httpQueued = item({ id: 3, name: 'http-queued.iso', state: 'queued' })
const httpDone = item({ id: 4, name: 'http-done.iso', state: 'completed', done: 1000 })
const httpFailed = item({ id: 5, name: 'http-failed.iso', state: 'failed', done: 10 })
const torActive = torrent({ id: 6, name: 'tor-active', state: 'downloading', done: 300, speed: 900 })
const torMeta = torrent({ id: 7, name: 'tor-metadata', state: 'probing', torrent: swarm('fetching_metadata') })
const torPaused = torrent({ id: 8, name: 'tor-paused', state: 'paused', done: 300 })
const torSeeding = torrent({ id: 9, name: 'tor-seeding', state: 'completed', done: 1000, torrent: swarm('seeding') })
const library = [httpActive, httpPaused, httpQueued, httpDone, httpFailed, torActive, torMeta, torPaused, torSeeding]

const row = (name: string): HTMLElement => within(screen.getByRole('grid')).getByText(name).closest('[role="row"]') as HTMLElement
const lastOpen = () => (ipc.called('open_window').at(-1) as { request: { kind: string; download?: number; args?: unknown } } | undefined)?.request
const TRANSFER = ['resume_download', 'pause_download', 'cancel_download', 'retry_now', 'stop_seeding', 'seed_torrent', 'open_download']

async function main(downloads = library) {
  const r = await renderWith(<MainWindow />, { view: view(downloads) })
  await screen.findByText(downloads[0].name)
  return r
}

afterEach(() => vi.useRealTimers())

describe('double-click: Progress while transferring, Properties otherwise', () => {
  it('the matrix, decided by state', () => {
    for (const d of [httpActive, torActive, torMeta]) expect(primaryAction(d), d.name).toBe('progress')
    for (const d of [httpPaused, httpQueued, httpDone, httpFailed, torPaused, torSeeding]) expect(primaryAction(d), d.name).toBe('properties')
  })

  it('in the real list, each row opens its own window, and nothing else happens', async () => {
    await main()
    for (const d of library) {
      fireEvent.doubleClick(row(d.name))
      await waitFor(() => expect(lastOpen()).toMatchObject({ kind: primaryAction(d), download: d.id }))
    }
    // Opening a window is all a double-click does.
    for (const cmd of TRANSFER) expect(ipc.called(cmd), cmd).toEqual([])
  })

  it('Enter on the focused row does the same', async () => {
    await main()
    fireEvent.mouseDown(row('http-paused.iso'), { button: 0 })
    fireEvent.keyDown(screen.getByRole('grid'), { key: 'Enter' })
    await waitFor(() => expect(lastOpen()).toMatchObject({ kind: 'properties', download: 2 }))
    expect(ipc.called('resume_download')).toEqual([])
  })

  it('Alt+Enter is Properties even for a download that is transferring', async () => {
    await main()
    fireEvent.mouseDown(row('http-active.iso'), { button: 0 })
    fireEvent.keyDown(screen.getByRole('grid'), { key: 'Enter', altKey: true })
    await waitFor(() => expect(lastOpen()).toMatchObject({ kind: 'properties', download: 1 }))
    expect(ipc.called('open_window').some((c) => (c as { request: { kind: string } }).request.kind === 'progress')).toBe(false)
  })

  it('a burst of double-clicks asks for one window while the first is still opening', async () => {
    let release: () => void = () => undefined
    ipc.handlers.set('open_window', () => new Promise<void>((r) => (release = r)))
    await main()
    for (let i = 0; i < 4; i++) fireEvent.doubleClick(row('tor-active'))
    await waitFor(() => expect(ipc.called('open_window')).toHaveLength(1))
    await act(async () => release())
    fireEvent.doubleClick(row('tor-active'))
    // Once it has opened, asking again is the shell's to focus, not a duplicate here.
    await waitFor(() => expect(ipc.called('open_window')).toHaveLength(2))
    expect(ipc.called('open_window').every((c) => (c as { request: { kind: string; download: number } }).request.kind === 'progress')).toBe(true)
  })

  it('decides from the download as it is now, not as the row was drawn', async () => {
    const { store } = await main([httpActive])
    // The download is paused between drawing and the click: Properties.
    act(() => store.set(view([{ ...httpActive, state: 'paused', speed: 0 }])))
    fireEvent.doubleClick(row('http-active.iso'))
    await waitFor(() => expect(lastOpen()).toMatchObject({ kind: 'properties', download: 1 }))
  })
})

describe('the toolbar’s Torrent: every torrent’s settings', () => {
  it('is named Torrent Settings and opens Options › Torrents with nothing selected', async () => {
    await main()
    const button = within(screen.getByRole('toolbar')).getByRole('button', { name: 'Torrent Settings' })
    expect(button.textContent).toContain('Torrent')
    fireEvent.click(button)
    await waitFor(() => expect(lastOpen()).toEqual(expect.objectContaining({ kind: 'options', args: { focus: 'torrents' } })))
  })

  it('never opens a download’s Properties, even with a torrent selected', async () => {
    await main()
    fireEvent.mouseDown(row('tor-paused'), { button: 0 })
    fireEvent.click(within(screen.getByRole('toolbar')).getByRole('button', { name: 'Torrent Settings' }))
    await waitFor(() => expect(lastOpen()?.kind).toBe('options'))
    expect(ipc.called('open_window').some((c) => (c as { request: { kind: string } }).request.kind === 'properties')).toBe(false)
  })

  it('sits after Queues and before Cloud, and Browser comes after Network', async () => {
    await main()
    const labels = within(screen.getByRole('toolbar')).getAllByRole('button').map((b) => b.textContent?.trim())
    const at = (s: string) => labels.indexOf(s)
    expect(at('Queues')).toBeLessThan(at('Torrent'))
    expect(at('Torrent')).toBe(at('Cloud') - 1)
    expect(at('Network')).toBeLessThan(at('Browser'))
    expect(at('Browser')).toBeLessThan(at('Options'))
  })
})

describe('a row’s menu follows the technology and the state', () => {
  const openMenu = async (name: string) => {
    fireEvent.contextMenu(row(name), { clientX: 20, clientY: 20 })
    return screen.findByRole('menu')
  }
  const names = (menu: HTMLElement) => Array.from(menu.querySelectorAll('[role^=menuitem]')).map((e) => e.textContent?.trim() ?? '')

  it('a direct download: address items, no torrent items', async () => {
    await main()
    const m = names(await openMenu('http-paused.iso'))
    expect(m).toContain('Copy URL')
    expect(m).toContain('Download Again')
    for (const x of ['Torrent Tools', 'Stop Seeding', 'Seed', 'Seeding Activity']) expect(m, x).not.toContain(x)
  })

  it('a torrent: no address items, and Torrent Tools opening Properties at its tabs', async () => {
    await main()
    const menu = await openMenu('tor-paused')
    const m = names(menu)
    expect(m).not.toContain('Copy URL')
    expect(m).not.toContain('Download Again')
    fireEvent.click(within(menu).getByRole('menuitem', { name: 'Torrent Tools' }))
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Trackers' }))
    await waitFor(() => expect(lastOpen()).toEqual(expect.objectContaining({ kind: 'properties', download: 8, args: { tab: 'trackers' } })))
  })

  it('a seeding torrent offers its Seeding Activity: the Progress window', async () => {
    await main()
    const menu = await openMenu('tor-seeding')
    expect(names(menu)).toContain('Stop Seeding')
    fireEvent.click(within(menu).getByRole('menuitem', { name: 'Seeding Activity' }))
    await waitFor(() => expect(lastOpen()).toMatchObject({ kind: 'progress', download: 9 }))
    expect(ipc.called('stop_seeding')).toEqual([])
  })

  it('right-click inside a selection keeps it; outside it, targets that row alone', async () => {
    await main()
    fireEvent.mouseDown(row('http-paused.iso'), { button: 0 })
    fireEvent.mouseDown(row('tor-paused'), { button: 0, ctrlKey: true })
    fireEvent.contextMenu(row('tor-paused'), { clientX: 20, clientY: 20 })
    await screen.findByRole('menu')
    expect(row('http-paused.iso').getAttribute('aria-selected')).toBe('true')
    expect(row('tor-paused').getAttribute('aria-selected')).toBe('true')
    // A mixed selection: Resume names how many of the two it reaches; the
    // torrent-only items say so too, and no single-download tools appear.
    const m = names(screen.getByRole('menu'))
    expect(m).not.toContain('Torrent Tools')
    fireEvent.keyDown(screen.getByRole('menu'), { key: 'Escape' })
    fireEvent.contextMenu(row('http-done.iso'), { clientX: 20, clientY: 20 })
    await screen.findByRole('menu')
    expect(row('http-done.iso').getAttribute('aria-selected')).toBe('true')
    expect(row('http-paused.iso').getAttribute('aria-selected')).toBe('false')
    expect(row('tor-paused').getAttribute('aria-selected')).toBe('false')
  })

  it('Remove takes the entry off the list; deleting the file is a different, confirmed item', async () => {
    await main()
    const menu = await openMenu('http-done.iso')
    const remove = within(menu).getByRole('menuitem', { name: 'Remove' })
    const del = within(menu).getByRole('menuitem', { name: /Remove and Delete File/ })
    expect(remove.className).not.toContain('danger')
    expect(del.className).toContain('danger')
    fireEvent.click(del)
    // Asks first: nothing is deleted by the click alone.
    expect(await screen.findByRole('alertdialog').catch(() => screen.findByRole('dialog'))).toBeTruthy()
    expect(ipc.called('remove_download')).toEqual([])
    expect(ipc.called('remove_download_undoable')).toEqual([])
  })
})

describe('menus open on intent', () => {
  it('a closed menu bar does not open on hover; a click opens it; hover then switches', async () => {
    await main()
    const bar = screen.getByRole('menubar')
    const file = within(bar).getByRole('menuitem', { name: 'File' })
    const edit = within(bar).getByRole('menuitem', { name: 'Edit' })
    fireEvent.mouseEnter(file)
    expect(screen.queryByRole('menu')).toBeNull()
    fireEvent.mouseDown(file, { button: 0 })
    expect(screen.getByRole('menu', { name: 'File' })).toBeTruthy()
    fireEvent.mouseEnter(edit)
    expect(screen.getByRole('menu', { name: 'Edit' })).toBeTruthy()
    // The open title again closes it.
    fireEvent.mouseDown(edit, { button: 0 })
    expect(screen.queryByRole('menu')).toBeNull()
  })

  it('Escape in a menu opened with the mouse leaves its title with the keyboard', async () => {
    await main()
    const view = within(screen.getByRole('menubar')).getByRole('menuitem', { name: 'View' })
    fireEvent.mouseDown(view, { button: 0 })
    fireEvent.keyDown(screen.getByRole('menu'), { key: 'Escape' })
    await waitFor(() => expect(screen.queryByRole('menu')).toBeNull())
    expect(document.activeElement).toBe(view)
  })

  it('a submenu opens after a rest, not on a pass, and survives a diagonal move', async () => {
    await main()
    vi.useFakeTimers()
    fireEvent.mouseDown(within(screen.getByRole('menubar')).getByRole('menuitem', { name: 'View' }), { button: 0 })
    const root = screen.getByRole('menu', { name: 'View' })
    const columns = within(root).getByRole('menuitem', { name: 'Columns' })
    // Passing over: nothing.
    fireEvent.mouseEnter(columns)
    act(() => void vi.advanceTimersByTime(SUBMENU_OPEN_MS - 50))
    expect(screen.queryByRole('menu', { name: 'Columns' })).toBeNull()
    act(() => void vi.advanceTimersByTime(60))
    const sub = screen.getByRole('menu', { name: 'Columns' })
    // On the way into it the pointer crosses the next row: it stays...
    fireEvent.mouseEnter(within(root).getByRole('menuitemcheckbox', { name: 'Sidebar' }))
    act(() => void vi.advanceTimersByTime(SUBMENU_GRACE_MS - 50))
    expect(screen.getByRole('menu', { name: 'Columns' })).toBe(sub)
    // ...and once it is there, it stays for good.
    fireEvent.mouseEnter(sub)
    act(() => void vi.advanceTimersByTime(SUBMENU_GRACE_MS * 2))
    expect(screen.getByRole('menu', { name: 'Columns' })).toBe(sub)
    // Resting on another row instead closes it.
    fireEvent.mouseEnter(within(root).getByRole('menuitemcheckbox', { name: 'Sidebar' }))
    act(() => void vi.advanceTimersByTime(SUBMENU_GRACE_MS + 10))
    expect(screen.queryByRole('menu', { name: 'Columns' })).toBeNull()
  })
})

describe('Options › Torrents: the settings every torrent shares, in one place', () => {
  const page = async (focus: string) => {
    window.__VOLTGET_WINDOW__ = { kind: 'options', download: null, args: { focus } }
    await renderWith(<OptionsWindow />, { view: view([]) })
  }
  afterEach(() => {
    delete window.__VOLTGET_WINDOW__
  })

  it('holds what a finished torrent does, its connections, the alternative speed and category rules', async () => {
    await page('torrents')
    expect((await screen.findAllByText('When a torrent finishes')).length).toBeGreaterThan(0)
  })

  it('and Downloads no longer carries them', async () => {
    await page('downloads')
    await screen.findAllByText('Download folder')
    expect(screen.queryByText('When a torrent finishes')).toBeNull()
  })
})

describe('the Torrent Settings glyph (A3, piece exchange)', () => {
  it('is VoltGet’s own, drawn as one of the lucide family: three pieces, two exchanges, the family’s stroke', async () => {
    const { container } = await renderWith(<Glyph icon={ACTION_ICON.torrentSettings} size={ICON.control} />)
    const svg = container.querySelector('svg')!
    expect(svg.getAttribute('viewBox')).toBe('0 0 24 24')
    expect(svg.getAttribute('width')).toBe('18')
    expect(svg.getAttribute('stroke-width')).toBe(String(STROKE))
    expect(svg.getAttribute('stroke')).toBe('currentColor')
    expect(svg.getAttribute('fill')).toBe('none')
    expect(svg.getAttribute('aria-hidden')).toBe('true')
    expect(svg.querySelectorAll('rect')).toHaveLength(3)
    expect(svg.querySelectorAll('path')).toHaveLength(4)
    // Not a magnet: adding a torrent keeps its own glyph and command.
    expect(ACTION_ICON.torrentSettings).not.toBe(COMMANDS.torrent.icon)
    expect(COMMANDS.torrentSettings.icon).toBe(TorrentExchange)
  })
})

describe('Add Download: the primary button names every way it adds', () => {
  const LOCALES = resolve(__dirname, '../i18n/locales')
  const locales = readdirSync(LOCALES).map((f) => [f, JSON.parse(readFileSync(resolve(LOCALES, f), 'utf8')) as Record<string, string>] as const)

  it('reads Add Download with its plus and its arrow; the arrow and the File menu still say Add URL for the address dialog', async () => {
    await main()
    const add = screen.getByRole('toolbar').querySelector('.tb-add') as HTMLElement
    const primary = add.querySelector('.tb-add-main') as HTMLElement
    expect(primary.textContent).toBe('Add Download')
    expect(primary.querySelector('.tb-icon svg.lucide-plus')).toBeTruthy()
    // The caption changed, not the command: Add Download opens the same
    // dialog Ctrl+N does.
    fireEvent.click(primary)
    await waitFor(() => expect(lastOpen()).toMatchObject({ kind: 'add' }))
    const opened = ipc.called('open_window').length
    fireEvent.keyDown(window, { key: 'n', ctrlKey: true })
    await waitFor(() => expect(ipc.called('open_window').length).toBe(opened + 1))
    expect(lastOpen()).toMatchObject({ kind: 'add' })
    // The arrow keeps every way in, each under its own name.
    fireEvent.click(within(add).getByRole('button', { name: 'More ways to add downloads' }))
    const ways = within(screen.getByRole('menu', { name: 'More ways to add downloads' })).getAllByRole('menuitem')
    expect(ways.map((m) => m.textContent)).toEqual(['Add URL…Ctrl+N', 'Add Batch Download…Ctrl+B', 'Add Torrent…Ctrl+T', 'Import URLs from File…'])
    fireEvent.keyDown(document.activeElement ?? window, { key: 'Escape' })
    fireEvent.mouseDown(screen.getByRole('menuitem', { name: 'File' }))
    expect(screen.getByRole('menuitem', { name: /^Add URL…/ })).toBeTruthy()
  })

  // The toolbar's own measurement, as the real app reports it: how wide it
  // wants to be in each fit, inside a 1220 px bar.
  const measured = async (need: Record<string, number>) => {
    // setup.ts gives every HTMLElement a clientWidth; override at that level.
    const proto = HTMLElement.prototype
    const sw = Object.getOwnPropertyDescriptor(Element.prototype, 'scrollWidth')!
    const cw = Object.getOwnPropertyDescriptor(proto, 'clientWidth')!
    const bar = (e: HTMLElement) => e.getAttribute('role') === 'toolbar' && e.classList.contains('toolbar')
    Object.defineProperty(proto, 'scrollWidth', { configurable: true, get(this: HTMLElement) { return bar(this) ? need[this.dataset.fit ?? 'full'] : sw.get!.call(this) } })
    Object.defineProperty(proto, 'clientWidth', { configurable: true, get(this: HTMLElement) { return bar(this) ? 1220 : cw.get!.call(this) } })
    try {
      await main()
      await act(async () => {})
      return screen.getByRole('toolbar').dataset.fit
    } finally {
      delete (proto as { scrollWidth?: number }).scrollWidth
      Object.defineProperty(proto, 'clientWidth', cw)
    }
  }

  it('a toolbar a little too wide (Add Download at the default width) closes up first, every caption whole', async () => {
    expect(await measured({ full: 1241, snug: 1177, tight: 1100, icons: 600 })).toBe('snug')
  })

  it('cuts captions short only when closing up is not enough, and drops them only after that', async () => {
    expect(await measured({ full: 1460, snug: 1396, tight: 1210, icons: 600 })).toBe('tight')
    cleanup()
    expect(await measured({ full: 1700, snug: 1600, tight: 1400, icons: 600 })).toBe('icons')
    cleanup()
    expect(await measured({ full: 1200, snug: 1100, tight: 1000, icons: 600 })).toBe('full')
  })

  it('in every language: the caption is not the address command’s name, and Getting Started names the button as it reads', () => {
    expect(locales).toHaveLength(25)
    for (const [file, s] of locales) {
      expect(s['toolbar.add'], file).toBeTruthy()
      expect(s['toolbar.add'], file).not.toBe(s['menu.addUrl'].replace(/…$/, ''))
      expect(s['toolbar.add'], file).not.toMatch(/URL/)
      // The step that says where to start (with its Ctrl+N), not a heading
      // that happens to share the words.
      const step = s['help.gettingStarted.body'].split('\n').find((l) => /\+N\b/.test(l))
      expect(step, file).toContain(s['toolbar.add'])
    }
  })
})

describe('Options › Torrents: the listening port field says all it says', () => {
  it('is a port field sized to its words when empty, never narrower than a narrow field', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'options', download: null, args: { focus: 'torrents' } }
    await renderWith(<OptionsWindow />, { view: view([]) })
    const port = (await screen.findByLabelText('Listening port')) as HTMLInputElement
    delete window.__VOLTGET_WINDOW__
    expect(port.placeholder).toBe('New each start')
    expect(port.classList).toContain('port-input')
    expect(port.type).toBe('number')
    const css = readFileSync(resolve(__dirname, '../styles/desktop.css'), 'utf8')
    const rule = /\.input\.narrow\.port-input\s*\{([^}]*)\}/.exec(css)?.[1] ?? ''
    expect(rule).toMatch(/field-sizing:\s*content/)
    expect(rule).toMatch(/min-width:\s*110px/)
    expect(rule).toMatch(/max-width:\s*100%/)
    // No spinner over the words' end on hover and focus; still a number field.
    const spinner = /\.input\.narrow\.port-input::-webkit-inner-spin-button\s*\{([^}]*)\}/.exec(css)?.[1] ?? ''
    expect(spinner).toMatch(/-webkit-appearance:\s*none/)
    expect([port.min, port.max, port.step]).toEqual(['1024', '65535', '1'])
  })
})
