// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Phase 4 · main window, Add Download and tool windows (register GUI-004,
 * 010, 020, 025, 027, 028, 035, 037, 042, 044, 045, 047, 056, 070, 094 and
 * the Phase 3 follow-ups P4-F3/F4). Each test names what it holds to.
 */
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { ipc, windowApi } from './setup'
import { item, renderWith, view } from './harness'
import { AddWindow } from '../windows/AddWindow'
import { TorrentWindow } from '../windows/TorrentWindow'
import { MainWindow } from '../main/MainWindow'
import { PropertiesWindow } from '../windows/PropertiesWindow'
import { Sidebar } from '../main/Sidebar'
import { Toolbar, DEFAULT_TOOLBAR } from '../main/Toolbar'
import { downloadError } from '../app/errors'
import { makeI18n, loadMessages } from '../i18n'
import { commandForKey } from '../model/commands'
import { usePoll } from '../ui/usePoll'
import { CoreStore, HIDDEN_PUBLISH_MS } from '../tauri/store'
import { EXPECTED_CONTRACT_VERSION } from '../tauri/contract'
import { counts } from '../model/downloads'
import type { Commands } from '../app/useCommands'
import { render } from '@testing-library/react'

const CSS = readFileSync(join(__dirname, '..', 'styles', 'desktop.css'), 'utf8')

afterEach(() => {
  delete window.__VOLTGET_WINDOW__
  vi.useRealTimers()
})

const confirmView = (id: string, title: string) => ({
  confirm_id: id,
  items: [{ title, file_name: null, host: 'video.example', choice: '720p', size_bytes: 1000, size_exact: true, disk_bytes: null, media: true }],
  browser: 'Google Chrome',
  private: false
})

describe('Add Download waits its turn, never replacing one on screen (GUI-010)', () => {
  it('a second video choice queues behind the first; both are answerable and neither is dismissed', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { confirm_id: 'a'.repeat(32) } }
    ipc.handlers.set('browser_pending_confirmation', (a) => confirmView(a.confirmId as string, a.confirmId === 'a'.repeat(32) ? 'First video' : 'Second video'))
    ipc.handlers.set('browser_confirm_download', () => [1])
    await renderWith(<AddWindow />, { view: view([]) })
    expect(await screen.findByText('First video')).toBeTruthy()
    act(() => ipc.emit('voltget://window_args', { confirm_id: 'b'.repeat(32) }))
    expect(await screen.findByText('More from the browser after this one: 1')).toBeTruthy()
    // Still the first, and nothing let go.
    expect(screen.getByText('First video')).toBeTruthy()
    expect(ipc.called('browser_dismiss_download')).toEqual([])
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    expect(await screen.findByText('Second video')).toBeTruthy()
    expect(windowApi.close).not.toHaveBeenCalled()
    expect(ipc.called('browser_confirm_download')).toHaveLength(1)
    expect(ipc.called('browser_dismiss_download')).toEqual([])
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    await waitFor(() => expect(windowApi.close).toHaveBeenCalledTimes(1))
    expect(ipc.called('browser_confirm_download')).toHaveLength(2)
  })

  it('two confirmations exactly 1,000 ms apart: both answerable, in order, neither dismissed', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true })
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { confirm_id: 'a'.repeat(32) } }
    ipc.handlers.set('browser_pending_confirmation', (a) => confirmView(a.confirmId as string, a.confirmId === 'a'.repeat(32) ? 'First video' : 'Second video'))
    ipc.handlers.set('browser_confirm_download', () => [1])
    await renderWith(<AddWindow />, { view: view([]) })
    expect(await screen.findByText('First video')).toBeTruthy()
    await act(async () => vi.advanceTimersByTimeAsync(1000))
    act(() => ipc.emit('voltget://window_args', { confirm_id: 'b'.repeat(32) }))
    expect(await screen.findByText('More from the browser after this one: 1')).toBeTruthy()
    // A while later, both still stand: the first on screen, the second waiting.
    await act(async () => vi.advanceTimersByTimeAsync(5000))
    expect(screen.getByText('First video')).toBeTruthy()
    expect(ipc.called('browser_dismiss_download')).toEqual([])
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    expect(await screen.findByText('Second video')).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    await waitFor(() => expect(windowApi.close).toHaveBeenCalledTimes(1))
    expect(ipc.called('browser_confirm_download').map((c) => c.confirmId)).toEqual(['a'.repeat(32), 'b'.repeat(32)])
    expect(ipc.called('browser_dismiss_download')).toEqual([])
  })

  it('a link to review that arrives during a confirmation is kept for after it', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { confirm_id: 'a'.repeat(32) } }
    ipc.handlers.set('browser_pending_confirmation', () => confirmView('a'.repeat(32), 'The video'))
    await renderWith(<AddWindow />, { view: view([]) })
    await screen.findByText('The video')
    act(() => ipc.emit('voltget://window_args', { url: 'https://example.com/file.zip' }))
    expect(await screen.findByText('More from the browser after this one: 1')).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Cancel' }))
    await waitFor(() => expect((screen.getByLabelText('URL') as HTMLInputElement).value).toBe('https://example.com/file.zip'))
    expect(windowApi.close).not.toHaveBeenCalled()
  })
})

describe('Cancel waits while the download is being created (GUI-004)', () => {
  it('Cancel is disabled and Escape does nothing until the create answers', async () => {
    let answer: (id: number) => void = () => undefined
    ipc.handlers.set('create_download', () => new Promise<number>((r) => (answer = r)))
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { url: 'https://example.com/a.zip' } }
    await renderWith(<AddWindow />, { view: view([]) })
    fireEvent.click(screen.getByRole('button', { name: 'Download Later' }))
    await waitFor(() => expect(ipc.called('create_download')).toHaveLength(1))
    expect((screen.getByRole('button', { name: 'Cancel' }) as HTMLButtonElement).disabled).toBe(true)
    fireEvent.keyDown(screen.getByLabelText('URL'), { key: 'Escape' })
    expect(windowApi.close).not.toHaveBeenCalled()
    answer(7)
    await waitFor(() => expect(windowApi.close).toHaveBeenCalledTimes(1))
  })
})

describe('the Torrent window keeps the torrent on screen (GUI-056)', () => {
  it('a second magnet while a .torrent is reviewed waits, counted, and comes next', async () => {
    ipc.handlers.set('read_torrent_file', () => ({ name: 'first', total_bytes: 10, files: [{ index: 0, path: 'first.bin', size: 10 }], info_hash: 'x' }))
    ipc.handlers.set('launch_waiting', () => 0)
    ipc.handlers.set('launch_next_intent', () => null)
    window.__VOLTGET_WINDOW__ = { kind: 'torrent', download: null, args: { path: 'C:\\t\\first.torrent' } }
    await renderWith(<TorrentWindow />, { view: view([]) })
    await waitFor(() => expect(ipc.called('read_torrent_file')).toHaveLength(1))
    expect(await screen.findByText('first.bin')).toBeTruthy()
    expect(screen.queryByText('Waiting after this one: 1')).toBeNull()
    act(() => ipc.emit('voltget://window_args', { magnet: 'magnet:?xt=urn:btih:' + 'c'.repeat(40) }))
    // Exactly one waiting, said in full (a bare "1" anywhere passed before).
    expect(await screen.findByText('Waiting after this one: 1', { selector: '[role=status]' })).toBeTruthy()
    // The torrent being reviewed is still the one read, not the magnet.
    expect(screen.getByText('first.bin')).toBeTruthy()
    expect(screen.queryByText(/magnet/i, { selector: '.notice span' })).toBeNull()
    expect(ipc.called('read_torrent_file')).toHaveLength(1)
  })
})

describe('F1 is Help everywhere; the shortcuts list is Ctrl+/ (GUI-047)', () => {
  it('maps the keys', () => {
    const key = (k: string, ctrl = false) => ({ key: k, ctrlKey: ctrl, shiftKey: false, altKey: false })
    expect(commandForKey(key('F1'), 'global')).toBe('help')
    expect(commandForKey(key('/', true), 'global')).toBe('shortcuts')
  })

  it('F1 in a tool window opens the Help Center', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: null }
    await renderWith(<AddWindow />, { view: view([]) })
    fireEvent.keyDown(screen.getByLabelText('URL'), { key: 'F1' })
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'help' } }))
  })
})

describe('the sidebar is one tab stop with arrow keys (GUI-045)', () => {
  it('only the item for what the table shows is in the tab order; arrows move; Right opens a group', async () => {
    const downloads = [item({ id: 1 })]
    await renderWith(
      <Sidebar
        scope={{ kind: 'all' }}
        status="completed"
        counts={counts(downloads)}
        queues={view([]).queues}
        categories={view([]).categories}
        collapsed={false}
        onNavigate={() => undefined}
        onQueueMenu={() => undefined}
        onCategoryMenu={() => undefined}
        onDropOnQueue={() => undefined}
      />
    )
    const nav = screen.getByRole('navigation')
    const stops = within(nav).getAllByRole('button').filter((b) => b.tabIndex === 0)
    expect(stops).toHaveLength(1)
    expect(stops[0].getAttribute('aria-current')).toBe('page')
    stops[0].focus()
    fireEvent.keyDown(stops[0], { key: 'ArrowDown' })
    expect(document.activeElement).not.toBe(stops[0])
    expect((document.activeElement as HTMLElement).tabIndex).toBe(0)
    expect(stops[0].tabIndex).toBe(-1)
    fireEvent.keyDown(document.activeElement as HTMLElement, { key: 'End' })
    const queues = within(nav).getByRole('button', { name: /saved filters/i })
    expect(document.activeElement).toBe(queues)
    fireEvent.keyDown(queues, { key: 'ArrowRight' })
    expect(queues.getAttribute('aria-expanded')).toBe('true')
    fireEvent.keyDown(queues, { key: 'ArrowLeft' })
    expect(queues.getAttribute('aria-expanded')).toBe('false')
  })
})

describe('the tray follows the downloads at once (GUI-027)', () => {
  it('activity goes at once and the tooltip at most every 1.5 s (so within 2 s), even with progress every frame', async () => {
    const r = await renderWith(<MainWindow />, { view: view([item({ id: 1, state: 'queued' })]) })
    await waitFor(() => expect(ipc.called('set_tray_status').length).toBeGreaterThan(0))
    const before = ipc.called('set_tray_status').length
    act(() => r.store.set(view([item({ id: 1, state: 'downloading', speed: 1000 })])))
    await waitFor(() => expect(ipc.called('set_tray_status').length).toBe(before + 1))
    expect(ipc.called('set_tray_status').at(-1)).toMatchObject({ activity: 'active' })
    // Speed changing every 100 ms for 2.5 s: a debounce would never send; a
    // throttle sends at least once more.
    for (let i = 0; i < 25; i++) {
      act(() => r.store.set(view([item({ id: 1, state: 'downloading', speed: 2000 + i * 10_000 })])))
      await new Promise((res) => setTimeout(res, 100))
    }
    expect(ipc.called('set_tray_status').length).toBeGreaterThanOrEqual(before + 2)
    // Throttled still: 2.5 s of changes every 100 ms send at most one tip per 1.5 s.
    expect(ipc.called('set_tray_status').length).toBeLessThanOrEqual(before + 3)
  }, 10_000)
})

describe('a hidden window keeps publishing (GUI-028)', () => {
  it('without animation frames, a progress event still reaches listeners within a few hundred ms', async () => {
    ipc.handlers.set('contract_version', () => EXPECTED_CONTRACT_VERSION)
    const snap = {
      contract_version: EXPECTED_CONTRACT_VERSION,
      downloads: [{ id: 1, url: 'https://e.x/a', file_name: 'a', destination: 'C:\\a', state: 'downloading', total_bytes: 100, downloaded_bytes: 1, speed_bps: 1, eta_seconds: 1, created_at_unix: 1, error: null, queue_id: 1, waiting: null, category: 'other', priority: 'normal' }],
      interfaces: [],
      settings: { global_limit_bps: null, global_upload_limit_bps: null, acceleration: 'automatic', metered_networks: 'ask', download_dir: null, category_folders: false, max_connections_per_download: null, proxy: null },
      aggregate_speed_bps: 0,
      queues: [{ id: 1, name: 'Main', max_active: 3, limit_bps: null, running: true, order: [] }],
      schedule: [],
      categories: [],
      default_download_dir: 'C:\\dl'
    }
    ipc.handlers.set('get_snapshot', () => snap)
    const raf = vi.spyOn(window, 'requestAnimationFrame').mockImplementation(() => 0)
    const hidden = Object.getOwnPropertyDescriptor(Document.prototype, 'hidden')
    Object.defineProperty(document, 'hidden', { configurable: true, get: () => true })
    try {
      const store = new CoreStore()
      await store.start({ progress: true })
      let heard = 0
      store.subscribe(() => heard++)
      act(() => ipc.emit('voltget://download_progress', { id: 1, state: 'downloading', downloaded_bytes: 50, total_bytes: 100, speed_bps: 9, eta_seconds: 5, multi_link_active: false, per_interface: [] }))
      await new Promise((r) => setTimeout(r, HIDDEN_PUBLISH_MS + 100))
      expect(heard).toBeGreaterThan(0)
      expect(store.getSnapshot().byId.get(1)?.done).toBe(50)
      store.dispose()
    } finally {
      raf.mockRestore()
      if (hidden) Object.defineProperty(document, 'hidden', hidden)
      else delete (document as unknown as Record<string, unknown>).hidden
    }
  })
})

describe('polls stop while the window is hidden (GUI-070)', () => {
  function Poller({ fn }: { fn: () => void }): null {
    usePoll(fn, 50)
    return null
  }
  it('reads at once when shown, nothing while hidden, again when shown', async () => {
    let hidden = false
    Object.defineProperty(document, 'hidden', { configurable: true, get: () => hidden })
    const fn = vi.fn()
    const r = render(<Poller fn={fn} />)
    expect(fn).toHaveBeenCalledTimes(1)
    await new Promise((res) => setTimeout(res, 130))
    const seen = fn.mock.calls.length
    expect(seen).toBeGreaterThanOrEqual(2)
    hidden = true
    act(() => void document.dispatchEvent(new Event('visibilitychange')))
    await new Promise((res) => setTimeout(res, 160))
    expect(fn.mock.calls.length).toBe(seen)
    hidden = false
    act(() => void document.dispatchEvent(new Event('visibilitychange')))
    expect(fn.mock.calls.length).toBe(seen + 1)
    r.unmount()
    delete (document as unknown as Record<string, unknown>).hidden
  })

  it('Properties of a running download asks nothing while hidden, and reads again once shown', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true })
    let hidden = true
    Object.defineProperty(document, 'hidden', { configurable: true, get: () => hidden })
    try {
      window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 1, args: null }
      await renderWith(<PropertiesWindow />, { view: view([item({ id: 1, name: 'run.iso', state: 'downloading' })]) })
      await act(async () => vi.advanceTimersByTimeAsync(500))
      const opened = ipc.called('get_download').length
      await act(async () => vi.advanceTimersByTimeAsync(60_000))
      expect(ipc.called('get_download').length, 'polled while hidden').toBe(opened)
      hidden = false
      act(() => void document.dispatchEvent(new Event('visibilitychange')))
      await act(async () => vi.advanceTimersByTimeAsync(3_100))
      expect(ipc.called('get_download').length).toBeGreaterThanOrEqual(opened + 2)
    } finally {
      delete (document as unknown as Record<string, unknown>).hidden
    }
  })

  it("the status bar's browser read waits while the main window is hidden", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true })
    let hidden = true
    Object.defineProperty(document, 'hidden', { configurable: true, get: () => hidden })
    try {
      await renderWith(<MainWindow />, { view: view([]) })
      await act(async () => vi.advanceTimersByTimeAsync(95_000))
      expect(ipc.called('browser_integration_status')).toEqual([])
      hidden = false
      act(() => void document.dispatchEvent(new Event('visibilitychange')))
      await waitFor(() => expect(ipc.called('browser_integration_status').length).toBe(1))
    } finally {
      delete (document as unknown as Record<string, unknown>).hidden
    }
  })
})

describe('the toolbar never cuts a command off out of reach (GUI-020)', () => {
  it('icons alone and still too wide: the last commands go behind More Commands', async () => {
    const commands = { run: vi.fn(), enabled: () => true, reach: () => null, pending: () => false } as unknown as Commands
    const onOverflow = vi.fn()
    const width = vi.spyOn(Element.prototype, 'scrollWidth', 'get').mockImplementation(function (this: HTMLElement) {
      return this.classList.contains('toolbar') ? this.querySelectorAll('.tb-slot').length * 150 : 0
    })
    try {
      await renderWith(<Toolbar items={DEFAULT_TOOLBAR} commands={commands} onMenu={() => undefined} onAddMenu={() => undefined} onOverflow={onOverflow} />)
      const more = await screen.findByRole('button', { name: 'More commands' })
      const bar = screen.getByRole('toolbar')
      expect(bar.getAttribute('data-fit')).toBe('icons')
      expect(bar.querySelectorAll('.tb-slot').length * 150).toBeLessThanOrEqual(1000)
      fireEvent.click(more)
      const hiddenCmds = onOverflow.mock.calls[0][1] as string[]
      expect(hiddenCmds.length).toBeGreaterThan(0)
      // Every command is either on the bar or behind the chevron.
      const onBar = bar.querySelectorAll('.tb-slot').length - 1
      expect(onBar + hiddenCmds.length).toBe(DEFAULT_TOOLBAR.length)
    } finally {
      width.mockRestore()
    }
  })
})

describe('a column drag stores the width once, when it ends (GUI-042)', () => {
  it('pointer moves change the width on screen; storage is written on pointerup', async () => {
    await renderWith(<MainWindow />, { view: view([item({ id: 1 })]) })
    const set = vi.spyOn(Storage.prototype, 'setItem')
    try {
      const grip = document.querySelector('.th .resize') as HTMLElement
      fireEvent.pointerDown(grip, { clientX: 100 })
      for (let i = 1; i <= 10; i++) fireEvent.pointerMove(window, { clientX: 100 + i * 5 })
      const layoutWrites = (): number => set.mock.calls.filter(([k]) => String(k).startsWith('voltget.table')).length
      expect(layoutWrites()).toBe(0)
      fireEvent.pointerUp(window)
      expect(layoutWrites()).toBe(1)
    } finally {
      set.mockRestore()
    }
  })
})

describe('sorting by a live column holds still under the pointer (GUI-025)', () => {
  it('the order does not change while the pointer is over the list, and does once it leaves', async () => {
    localStorage.setItem('voltget.table.v1', JSON.stringify({ sort: { column: 'speed', dir: 'desc' } }))
    const a = item({ id: 1, name: 'alpha.bin', state: 'downloading', speed: 100 })
    const b = item({ id: 2, name: 'beta.bin', state: 'downloading', speed: 50 })
    const r = await renderWith(<MainWindow />, { view: view([a, b]) })
    const order = (): string[] => Array.from(document.querySelectorAll('.tbody .row')).map((row) => row.id)
    expect(order()).toEqual(['row-1', 'row-2'])
    const grid = screen.getByRole('grid')
    fireEvent.pointerEnter(grid)
    // The speeds swap: same structure, only numbers moved.
    // A progress frame: only these two objects change, as the store does it.
    const now = r.store.getSnapshot()
    const moved = [{ ...a, speed: 1 }, { ...b, speed: 9000 }]
    act(() => r.store.set({ ...now, downloads: moved, byId: new Map(moved.map((d) => [d.id, d])) }))
    await new Promise((res) => setTimeout(res, 1300))
    expect(order()).toEqual(['row-1', 'row-2'])
    fireEvent.pointerLeave(grid)
    await waitFor(() => expect(order()).toEqual(['row-2', 'row-1']), { timeout: 2500 })
  }, 8000)
})

describe('ten live rows hold still under a resting pointer (GUI-025)', () => {
  it('speeds change every tick for over a second: row 4 stays the same download, then the list re-sorts once the pointer leaves', async () => {
    localStorage.setItem('voltget.table.v1', JSON.stringify({ sort: { column: 'speed', dir: 'desc' } }))
    const rows = Array.from({ length: 10 }, (_, i) => item({ id: i + 1, name: `f${i + 1}.bin`, state: 'downloading', speed: 1000 - i * 10 }))
    const r = await renderWith(<MainWindow />, { view: view(rows) })
    const order = (): string[] => Array.from(document.querySelectorAll('.tbody .row')).map((row) => row.id)
    const start = order()
    expect(start).toEqual(rows.map((d) => `row-${d.id}`))
    const grid = screen.getByRole('grid')
    const under = document.querySelectorAll('.tbody .row')[3] as HTMLElement
    fireEvent.pointerEnter(grid)
    fireEvent.pointerMove(under)
    // Seven ticks over 1.4 s, each reversing who is fastest.
    for (let tick = 0; tick < 7; tick++) {
      const now = r.store.getSnapshot()
      const moved = now.downloads.map((d) => ({ ...d, speed: tick % 2 === 0 ? 10 + d.id * 100 : 2000 - d.id * 100 }))
      act(() => r.store.set({ ...now, downloads: moved, byId: new Map(moved.map((d) => [d.id, d])) }))
      await new Promise((res) => setTimeout(res, 200))
      expect(order()[3], `tick ${tick}`).toBe('row-4')
      expect(order()).toEqual(start)
    }
    // Last tick: fastest is the highest id. Leaving lets the order follow.
    fireEvent.pointerLeave(grid)
    await waitFor(() => expect(order()).toEqual(rows.map((d) => `row-${d.id}`).reverse()), { timeout: 2500 })
  }, 10_000)
})

describe('a chime the system kept silent is said once (GUI-044)', () => {
  it('a chime Windows would not play gives one notice', async () => {
    // The shell plays the chime (chime.rs); it answers false when Windows refused.
    ipc.handlers.set('play_chime', () => false)
    const r = await renderWith(<MainWindow />, { view: view([item({ id: 1, state: 'downloading' })]), prefs: { soundOnDone: true, showCompletionWindow: true } })
    act(() => [...r.store.completed].forEach((cb) => cb(1)))
    expect(await screen.findByText(/did not let VoltGet play the completion sound/, {}, { timeout: 2000 })).toBeTruthy()
    expect(ipc.called('play_chime')).toHaveLength(1)
  })
})

describe('overlays and High Contrast (GUI-037, GUI-035)', () => {
  it('toasts and the browser card are lifted above a shown Inspector', () => {
    expect(CSS).toMatch(/\.app:has\(\.inspector:not\(\.is-empty\)\) \.toasts/)
    expect(CSS).toMatch(/\.app:has\(\.inspector:not\(\.is-empty\)\) \.bs-card/)
  })
  it('menus, dialogs and toasts have an edge under forced colours', () => {
    const block = CSS.slice(CSS.indexOf('the surfaces that floated on a shadow alone'))
    expect(block).toMatch(/\.menu,\s*\.dialog,\s*\.toast,/)
    expect(block).toMatch(/border: 1px solid CanvasText/)
  })
})

describe('Phase 3 follow-ups (P4-F3, P4-F4)', () => {
  it('a refused certificate is said as one, not as a failed connection', async () => {
    const t = makeI18n('en', await loadMessages('en')).t
    const err = (security?: 'warning' | 'critical') => ({ kind: 'rejected', code: 'tls_failed', message: 'x', retryable: false, security }) as never
    expect(downloadError(err('critical'), t).text).toMatch(/security certificate could not be trusted/)
    expect(downloadError(err(), t).text).toBe('A secure connection to the server could not be made.')
  })

  it('a store taken back from its previous save says nothing was lost', async () => {
    ipc.handlers.set('store_recovery', () => ({ unreadable_store: true, newer_contract: null, unreadable_downloads: 0, backup: null, restored_from_previous_save: true, notes: [] }))
    await renderWith(<MainWindow />, { view: view([]) })
    expect(await screen.findByText(/took it from the list's previous save\. Nothing was lost\./)).toBeTruthy()
  })
})
