// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The notification system: one centre for every source, one surface per
 * event, nothing the lock screen should not show.
 *
 * The rules are pure and tested as such (`notify/model.ts`); the sources are
 * tested through the main window, with the window put on or off screen, the
 * way a user meets them. The desktop notice itself is the shell's
 * (`notice.rs`) and is tested there.
 */

import { afterEach, describe, expect, it, vi } from 'vitest'
import { act, fireEvent, screen, waitFor } from '@testing-library/react'
import { ipc, windowApi } from './setup'
import { item, renderWith, view, type FakeStore } from './harness'
import { MainWindow } from '../main/MainWindow'
import { NotificationsPanel, clockOf, minutesOf } from '../windows/OptionsPanels'
import { EV_CLIPBOARD_CANDIDATE, type ClipboardCandidate } from '../tauri/clipboard'
import { DEFAULT_PREFS, readPrefs, type UiPrefs } from '../tauri/native'
import { Coalescer, RecentIds, inQuietHours, safeName, surfaceFor, type NotificationCategory } from '../notify/model'
import type { DownloadItem } from '../tauri/store'
import type { Locale } from '../i18n'

type Notice = { id: string; title: string; body: string; detail?: string; kind: string; actions?: { id: string; label: string }[] }
const notices = (): Notice[] => ipc.called('notice_show').map((a) => a.notice as Notice)
const toasts = (): string[] => [...document.querySelectorAll('.toast')].map((t) => (t as HTMLElement).innerText ?? t.textContent ?? '')
const hide = (): void => void windowApi.isVisible.mockResolvedValue(false)

const SIGNED = 'https://dl.example-debrid.com/d/ABCDEF123/file.iso?token=s3cr3t&expires=99'

async function main(downloads: DownloadItem[], opts: { prefs?: Partial<UiPrefs>; locale?: Locale } = {}): Promise<FakeStore> {
  if (!ipc.handlers.has('notice_show')) ipc.handlers.set('notice_show', () => true)
  const r = await renderWith(<MainWindow />, { view: view(downloads), prefs: { showCompletionWindow: false, ...opts.prefs }, locale: opts.locale })
  await waitFor(() => expect(ipc.called('set_tray_menu').length).toBeGreaterThan(0))
  return r.store
}

/** Finish downloads as the Core would: the view first, then the event. */
async function finish(store: FakeStore, done: DownloadItem[]): Promise<void> {
  act(() => {
    const byId = new Map(store.getSnapshot().downloads.map((d) => [d.id, d]))
    for (const d of done) byId.set(d.id, d)
    store.set(view([...byId.values()]))
    for (const d of done) store.completed.forEach((cb) => cb(d.id))
  })
}

async function fail(store: FakeStore, failed: DownloadItem[]): Promise<void> {
  act(() => {
    const byId = new Map(store.getSnapshot().downloads.map((d) => [d.id, d]))
    for (const d of failed) byId.set(d.id, d)
    store.set(view([...byId.values()]))
    for (const d of failed) store.emit({ id: d.id, kind: 'failed', error: d.error ?? undefined, at: Date.now() })
  })
}

const running = (id: number, name = `file-${id}.zip`): DownloadItem => item({ id, name, state: 'downloading', done: 10 })
const completed = (d: DownloadItem): DownloadItem => ({ ...d, state: 'completed', done: d.total ?? 0 })
const failed = (d: DownloadItem, message = 'connection reset', kind: 'network' | 'cancelled' = 'network'): DownloadItem => ({
  ...d,
  state: 'failed',
  error: { kind, message, retryable: true }
})

afterEach(() => vi.useRealTimers())

// ── the rules ──────────────────────────────────────────────────────────────

describe('where a notification goes', () => {
  const on = { ...DEFAULT_PREFS }
  const cats: NotificationCategory[] = ['completed', 'failed', 'clipboard', 'extracted', 'extractFailed']

  it('in the window when it is on screen, on the desktop when it is not — never both', () => {
    for (const c of cats) {
      expect(surfaceFor(c, on, true)).toBe('inApp')
      expect(surfaceFor(c, on, false)).toBe('desktop')
    }
  })

  it('the master switch silences the desktop only', () => {
    const off = { ...on, notifications: false }
    for (const c of cats) {
      expect(surfaceFor(c, off, false)).toBe('none')
      expect(surfaceFor(c, off, true)).toBe('inApp')
    }
  })

  it('a category switched off is silent everywhere — except the clipboard toast, which is the monitor itself', () => {
    expect(surfaceFor('completed', { ...on, notifyOnDone: false }, true)).toBe('none')
    expect(surfaceFor('completed', { ...on, notifyOnDone: false }, false)).toBe('none')
    expect(surfaceFor('failed', { ...on, notifyOnFail: false }, false)).toBe('none')
    expect(surfaceFor('extracted', { ...on, notifyOnExtract: false }, false)).toBe('none')
    expect(surfaceFor('extractFailed', { ...on, notifyOnExtractFail: false }, false)).toBe('none')
    expect(surfaceFor('clipboard', { ...on, notifyOnClipboard: false }, false)).toBe('none')
    expect(surfaceFor('clipboard', { ...on, notifyOnClipboard: false }, true)).toBe('inApp')
  })
})

describe('text a notification may show', () => {
  it('drops bidi overrides and controls, so a name reads as it is', () => {
    expect(safeName('invoice\u202efdp.exe')).toBe('invoicefdp.exe')
    expect(safeName('\u2067a\u2069\u200f\u061cb\n\u0007')).toBe('ab')
  })

  it('keeps Arabic, and keeps the extension of a long name', () => {
    expect(safeName('تقرير-٢٠٢٦.pdf')).toBe('تقرير-٢٠٢٦.pdf')
    const long = safeName(`${'a'.repeat(200)}.tar.gz`)
    expect(long.length).toBeLessThanOrEqual(80)
    expect(long.endsWith('.gz')).toBe(true)
  })
})

describe('storms', () => {
  it('events arriving together are handed over as one batch', () => {
    vi.useFakeTimers()
    const batches: number[][] = []
    const c = new Coalescer<number>((b) => batches.push(b), 600)
    for (let i = 0; i < 50; i++) c.add(i)
    vi.advanceTimersByTime(599)
    expect(batches).toEqual([])
    vi.advanceTimersByTime(1)
    expect(batches).toHaveLength(1)
    expect(batches[0]).toHaveLength(50)
    c.add(99)
    c.dispose()
    vi.advanceTimersByTime(1000)
    expect(batches).toHaveLength(1)
  })

  it('one event reported twice is one notification, and the next real one is not suppressed', () => {
    const r = new RecentIds(3000)
    expect(r.fresh('fail:1', 0)).toBe(true)
    expect(r.fresh('fail:1', 100)).toBe(false)
    expect(r.fresh('fail:2', 100)).toBe(true)
    expect(r.fresh('fail:1', 3100)).toBe(true)
  })
})

// ── download completed ─────────────────────────────────────────────────────

describe('a download completes', () => {
  it('while hidden: one desktop notice with the file name, Open and Open Folder, and nothing in the window', async () => {
    const d = running(1, 'ubuntu-24.04.iso')
    const store = await main([d])
    hide()
    await finish(store, [completed(d)])
    await waitFor(() => expect(notices()).toHaveLength(1), { timeout: 2000 })
    expect(notices()[0]).toMatchObject({
      id: 'done:1',
      title: 'Download complete',
      body: 'ubuntu-24.04.iso',
      kind: 'success',
      actions: [
        { id: 'open', label: 'Open' },
        { id: 'openFolder', label: 'Open Folder' }
      ]
    })
    expect(toasts()).toHaveLength(0)
  })

  it('Open and Open Folder run the application’s own commands', async () => {
    const d = running(1)
    const store = await main([d])
    hide()
    await finish(store, [completed(d)])
    await waitFor(() => expect(notices()).toHaveLength(1), { timeout: 2000 })
    act(() => ipc.emit('voltget://notice_action', { id: 'done:1', action: 'openFolder' }))
    await waitFor(() => expect(ipc.called('reveal_download')).toEqual([{ id: 1 }]))
    // The notice is gone once acted on; its action does not run twice.
    act(() => ipc.emit('voltget://notice_action', { id: 'done:1', action: 'open' }))
    await new Promise((r) => setTimeout(r, 30))
    expect(ipc.called('open_download')).toHaveLength(0)
  })

  it('a torrent says so', async () => {
    const d = { ...running(4, 'Some.Film.mkv'), protocol: 'bittorrent' as const }
    const store = await main([d])
    hide()
    await finish(store, [completed(d)])
    await waitFor(() => expect(notices()[0]?.title).toBe('Torrent complete'), { timeout: 2000 })
  })

  it('with completion windows on, the completion window is the notice: nothing else appears', async () => {
    const d = running(1)
    const store = await main([d], { prefs: { showCompletionWindow: true } })
    hide()
    await finish(store, [completed(d)])
    await new Promise((r) => setTimeout(r, 900))
    expect(notices()).toHaveLength(0)
    expect(toasts()).toHaveLength(0)
  })

  it('past the completion windows the shell will open, the rest are one notice', async () => {
    const d = running(7)
    const store = await main([d], { prefs: { showCompletionWindow: true } })
    hide()
    act(() => store.set(view([completed(d)])))
    act(() => ipc.emit('voltget://completion_overflow', 7))
    await waitFor(() => expect(notices()).toHaveLength(1), { timeout: 2000 })
  })

  it('twelve at once are one notice, not twelve', async () => {
    const ds = Array.from({ length: 12 }, (_, i) => running(i + 1))
    const store = await main(ds)
    hide()
    await finish(store, ds.map(completed))
    await waitFor(() => expect(notices()).toHaveLength(1), { timeout: 2000 })
    await new Promise((r) => setTimeout(r, 700))
    expect(notices()).toHaveLength(1)
    expect(notices()[0]).toMatchObject({ title: '12 downloads finished', body: '', actions: [{ id: 'show', label: 'Show' }] })
    act(() => ipc.emit('voltget://notice_action', { id: notices()[0].id, action: 'show' }))
    // "Show" brings back the one running window; it never starts another.
    await waitFor(() => expect(ipc.called('show_main_window')).toHaveLength(1))
  })

  it('while the window is on screen: the toast, and nothing on the desktop', async () => {
    const d = running(1, 'report.pdf')
    const store = await main([d])
    await finish(store, [completed(d)])
    await screen.findByText(/Finished: .?report\.pdf/, {}, { timeout: 2000 })
    expect(notices()).toHaveLength(0)
  })

  it('switched off — master or category — says nothing on the desktop', async () => {
    for (const prefs of [{ notifications: false }, { notifyOnDone: false }]) {
      ipc.calls = []
      const d = running(1)
      const store = await main([d], { prefs })
      hide()
      await finish(store, [completed(d)])
      await new Promise((r) => setTimeout(r, 900))
      expect(notices()).toHaveLength(0)
    }
  })
})

// ── download failed ────────────────────────────────────────────────────────

describe('a download fails', () => {
  it('while hidden: the name, and why in the user’s words — never the Core’s', async () => {
    const d = running(3, 'file.iso')
    const store = await main([d])
    hide()
    await fail(store, [failed(d, `GET ${SIGNED} failed: Authorization: Bearer abc.def.ghi`)])
    await waitFor(() => expect(notices()).toHaveLength(1), { timeout: 2000 })
    const n = notices()[0]
    expect(n).toMatchObject({ id: 'fail:3', title: 'Download failed', body: 'file.iso', kind: 'warn' })
    expect(n.detail).toBeTruthy()
    const all = JSON.stringify(n)
    for (const secret of ['token', 's3cr3t', 'Bearer', 'abc.def.ghi', 'https://', 'example-debrid']) expect(all).not.toContain(secret)
  })

  it('Retry resumes it with the application’s own command', async () => {
    const d = running(3)
    const store = await main([d])
    hide()
    await fail(store, [failed(d)])
    await waitFor(() => expect(notices()).toHaveLength(1), { timeout: 2000 })
    expect(notices()[0].actions?.map((a) => a.id)).toEqual(['retry', 'show'])
    act(() => ipc.emit('voltget://notice_action', { id: 'fail:3', action: 'retry' }))
    await waitFor(() => expect(ipc.called('resume_download')).toEqual([{ id: 3 }]))
  })

  it('a failure its own window is showing is not said again', async () => {
    ipc.handlers.set('download_window_open', () => true)
    const d = running(3)
    const store = await main([d])
    hide()
    await fail(store, [failed(d)])
    await new Promise((r) => setTimeout(r, 900))
    expect(notices()).toHaveLength(0)
    expect(ipc.called('download_window_open')).toEqual([{ id: 3 }])
  })

  it('a cancelled download is not a failure', async () => {
    const d = running(3)
    const store = await main([d])
    hide()
    await fail(store, [failed(d, 'cancelled', 'cancelled')])
    await new Promise((r) => setTimeout(r, 900))
    expect(notices()).toHaveLength(0)
  })

  it('three at once are one notice', async () => {
    const ds = [running(1), running(2), running(3)]
    const store = await main(ds)
    hide()
    await fail(store, ds.map((d) => failed(d)))
    await waitFor(() => expect(notices()).toHaveLength(1), { timeout: 2000 })
    expect(notices()[0]).toMatchObject({ title: '3 downloads failed', actions: [{ id: 'show' }] })
  })

  it('while the window is on screen: a toast, and nothing on the desktop', async () => {
    const d = running(3, 'file.iso')
    const store = await main([d])
    await fail(store, [failed(d)])
    await waitFor(() => expect(toasts().some((t) => /Could not download .?file\.iso/.test(t))).toBe(true), { timeout: 2000 })
    expect(notices()).toHaveLength(0)
  })
})

// ── archive extraction ─────────────────────────────────────────────────────

describe('an archive is extracted', () => {
  const zip = (id: number, state: 'extracting' | 'complete' | 'failed'): DownloadItem =>
    item({ id, name: `set-${id}.zip`, state: 'completed', done: 1000, archive: { state, tasks: 1, current: 1 } })

  it('what was already extracted when VoltGet started is not news', async () => {
    await main([zip(1, 'complete'), zip(2, 'failed')])
    hide()
    await new Promise((r) => setTimeout(r, 300))
    expect(notices()).toHaveLength(0)
  })

  it('finishing while hidden: a notice with Open Folder', async () => {
    const store = await main([zip(1, 'extracting')])
    hide()
    act(() => store.set(view([zip(1, 'complete')])))
    await waitFor(() => expect(notices()).toHaveLength(1))
    expect(notices()[0]).toMatchObject({ id: 'extract:1:complete', title: 'Extraction complete', body: 'set-1.zip', actions: [{ id: 'openFolder' }] })
    act(() => ipc.emit('voltget://notice_action', { id: 'extract:1:complete', action: 'openFolder' }))
    await waitFor(() => expect(ipc.called('reveal_download')).toEqual([{ id: 1 }]))
  })

  it('failing while hidden: a notice that says so', async () => {
    const store = await main([zip(2, 'extracting')])
    hide()
    act(() => store.set(view([zip(2, 'failed')])))
    await waitFor(() => expect(notices()).toHaveLength(1))
    expect(notices()[0]).toMatchObject({ title: 'Extraction failed', kind: 'warn' })
  })

  it('each switch silences only its own kind', async () => {
    const store = await main([zip(1, 'extracting'), zip(2, 'extracting')], { prefs: { notifyOnExtract: false } })
    hide()
    act(() => store.set(view([zip(1, 'complete'), zip(2, 'failed')])))
    await waitFor(() => expect(notices()).toHaveLength(1))
    expect(notices()[0].title).toBe('Extraction failed')
  })
})

// ── the clipboard, through the same centre ─────────────────────────────────

describe('a copied link, on the lock screen', () => {
  const copy = async (links: ClipboardCandidate['links']): Promise<void> => {
    await act(async () => {
      ipc.emit(EV_CLIPBOARD_CANDIDATE, { links })
      await Promise.resolve()
      await Promise.resolve()
    })
  }

  it('shows a file name, never the link or its query', async () => {
    await main([])
    hide()
    await copy([{ url: SIGNED, kind: 'direct' }])
    await waitFor(() => expect(notices()).toHaveLength(1))
    expect(notices()[0].body).toBe('file.iso')
    const all = JSON.stringify(notices()[0])
    for (const secret of ['token', 's3cr3t', 'https://', 'ABCDEF123']) expect(all).not.toContain(secret)
  })

  it('a magnet without a name shows no link at all — trackers can carry a passkey', async () => {
    await main([])
    hide()
    const magnet = `magnet:?xt=urn:btih:${'c'.repeat(40)}&tr=https%3A%2F%2Ftracker.example%2Fannounce%3Fpasskey%3Dp4ss`
    await copy([{ url: magnet, kind: 'magnet' }])
    await waitFor(() => expect(notices()).toHaveLength(1))
    expect(notices()[0]).toMatchObject({ title: 'Magnet link copied', body: '' })
    expect(JSON.stringify(notices()[0])).not.toMatch(/magnet:|passkey|p4ss|btih/)
  })

  it('a link copied in another application, VoltGet open behind it, reaches the desktop', async () => {
    // Shown and not minimized, but not the window in front: the user is in
    // the browser they copied from. A toast in VoltGet would reach nobody.
    await main([])
    windowApi.isFocused.mockResolvedValue(false)
    await copy([{ url: 'https://example.com/files/setup.exe', kind: 'direct' }])
    await waitFor(() => expect(notices()).toHaveLength(1))
    expect(notices()[0]).toMatchObject({ title: 'Download link copied', body: 'setup.exe' })
    expect(notices()[0].actions).toEqual([{ id: 'download', label: 'Download' }])
    expect(screen.queryByText(/setup\.exe/)).toBeNull()
    // In front again: the window's own toast, and no desktop notice.
    windowApi.isFocused.mockResolvedValue(true)
    await copy([{ url: 'https://example.com/files/other.zip', kind: 'direct' }])
    await screen.findByText(/other\.zip/)
    expect(notices()).toHaveLength(1)
  })

  it('a completed download while VoltGet is behind another application is a desktop notice', async () => {
    const d = running(7, 'report.pdf')
    const store = await main([d])
    windowApi.isFocused.mockResolvedValue(false)
    await finish(store, [completed(d)])
    await waitFor(() => expect(notices()).toHaveLength(1), { timeout: 2000 })
    expect(notices()[0].body).toBe('report.pdf')
  })

  it('switched off, a copy while hidden offers nothing; the window’s toast is the monitor’s own', async () => {
    await main([], { prefs: { notifyOnClipboard: false } })
    hide()
    await copy([{ url: 'https://example.com/a.zip', kind: 'direct' }])
    await new Promise((r) => setTimeout(r, 50))
    expect(notices()).toHaveLength(0)
    windowApi.isVisible.mockResolvedValue(true)
    await copy([{ url: 'https://example.com/b.zip', kind: 'direct' }])
    await screen.findByText(/b\.zip/)
  })
})

// ── settings and languages ─────────────────────────────────────────────────

describe('Options › Notifications', () => {
  it('everything is on until turned off, and each switch is stored', async () => {
    await renderWith(<NotificationsPanel />)
    const boxes = screen.getAllByRole('checkbox') as HTMLInputElement[]
    // Desktop notices, quiet hours, and one switch per category (updates
    // included). Every kind of notification is on; quiet hours are off.
    expect(boxes).toHaveLength(10)
    const quiet = screen.getByRole('checkbox', { name: /Quiet hours/ }) as HTMLInputElement
    expect(quiet.checked).toBe(false)
    expect(boxes.filter((b) => b !== quiet).every((b) => b.checked)).toBe(true)
    // Its times wait until it is on.
    expect((screen.getByLabelText('From') as HTMLInputElement).disabled).toBe(true)
    fireEvent.click(screen.getByRole('checkbox', { name: /Show desktop notifications/ }))
    fireEvent.click(screen.getByRole('checkbox', { name: /A download fails/ }))
    await waitFor(() => expect(ipc.called('ui_prefs_set')).toEqual([{ patch: { notifications: false } }, { patch: { notifyOnFail: false } }]))
  })

  it('defaults on, and a stored off is kept', () => {
    for (const k of ['notifications', 'notifyOnDone', 'notifyOnFail', 'notifyOnClipboard', 'notifyOnExtract', 'notifyOnExtractFail', 'notifyOnThreat', 'notifyOnScanFail', 'notifyOnUpdate'] as const) {
      expect(DEFAULT_PREFS[k]).toBe(true)
      expect(readPrefs({})[k]).toBe(true)
      expect(readPrefs({ [k]: false })[k]).toBe(false)
    }
  })
})

describe('in Arabic', () => {
  it('the notice is Arabic, and the file name travels as plain text for the notice to isolate', async () => {
    const d = running(1, 'ubuntu-24.04.iso')
    const store = await main([d], { locale: 'ar' })
    hide()
    await finish(store, [completed(d)])
    await waitFor(() => expect(notices()).toHaveLength(1), { timeout: 2000 })
    expect(notices()[0].title).toBe('اكتمل التنزيل')
    expect(notices()[0].body).toBe('ubuntu-24.04.iso')
    expect(notices()[0].actions?.[0].label).not.toBe('Open')
  })

  it('the toast isolates the name inside the Arabic sentence', async () => {
    const d = running(1, 'report.pdf')
    const store = await main([d], { locale: 'ar' })
    await finish(store, [completed(d)])
    await waitFor(() => expect(toasts().some((t) => t.includes('\u2066report.pdf\u2069'))).toBe(true), { timeout: 2000 })
  })
})

describe('quiet hours', () => {
  const at = (h: number, m = 0) => new Date(2026, 8, 25, h, m)
  const prefs = { ...DEFAULT_PREFS, quietHours: true, quietFrom: 22 * 60, quietTo: 7 * 60 }

  it('hold back the desktop between the two times, through midnight', () => {
    expect(inQuietHours(22 * 60, 7 * 60, at(23))).toBe(true)
    expect(inQuietHours(22 * 60, 7 * 60, at(3))).toBe(true)
    expect(inQuietHours(22 * 60, 7 * 60, at(22, 0))).toBe(true)
    expect(inQuietHours(22 * 60, 7 * 60, at(7, 0))).toBe(false)
    expect(inQuietHours(22 * 60, 7 * 60, at(12))).toBe(false)
    // Within one day.
    expect(inQuietHours(13 * 60, 14 * 60, at(13, 30))).toBe(true)
    expect(inQuietHours(13 * 60, 14 * 60, at(14, 30))).toBe(false)
    // Equal ends are no quiet hours at all, never a silent day.
    expect(inQuietHours(9 * 60, 9 * 60, at(9))).toBe(false)
  })

  it('silence the desktop only: the window, when it is showing, still says it', () => {
    expect(surfaceFor('completed', prefs, false, at(23))).toBe('none')
    expect(surfaceFor('completed', prefs, false, at(12))).toBe('desktop')
    expect(surfaceFor('completed', prefs, true, at(23))).toBe('inApp')
    expect(surfaceFor('completed', { ...prefs, quietHours: false }, false, at(23))).toBe('desktop')
  })

  it('are stored as minutes, and repaired when they are not', () => {
    expect(DEFAULT_PREFS.quietHours).toBe(false)
    expect(readPrefs({ quietFrom: 1320, quietTo: 420 })).toMatchObject({ quietFrom: 1320, quietTo: 420 })
    expect(readPrefs({ quietFrom: 1440, quietTo: -1 })).toMatchObject({ quietFrom: DEFAULT_PREFS.quietFrom, quietTo: DEFAULT_PREFS.quietTo })
    expect(readPrefs({ quietFrom: '22:00' }).quietFrom).toBe(DEFAULT_PREFS.quietFrom)
    expect(clockOf(7 * 60 + 5)).toBe('07:05')
    expect(minutesOf('22:30')).toBe(22 * 60 + 30)
    expect(minutesOf('25:00')).toBe(null)
    expect(minutesOf('')).toBe(null)
  })

  it('are turned on and set in Options', async () => {
    await renderWith(<NotificationsPanel />)
    fireEvent.click(screen.getByRole('checkbox', { name: /Quiet hours/ }))
    await waitFor(() => expect(ipc.called('ui_prefs_set')).toEqual([{ patch: { quietHours: true } }]))
  })
})
