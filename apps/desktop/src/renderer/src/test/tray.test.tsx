// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The tray, and what VoltGet says while its window is not on screen.
 *
 * The tray icon itself belongs to the shell; what the frontend owns is the
 * menu's contents and the commands that come back from it. These tests are
 * about that boundary: that the menu shows the real state rather than a copy
 * of it, that the one setting the tray can change is the same setting
 * Options changes, and that a notice appears on the desktop only when there
 * is no window to put it in.
 */

import { describe, expect, it } from 'vitest'
import { act, fireEvent, screen, waitFor } from '@testing-library/react'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { ipc, windowApi } from './setup'
import { item, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
// The clipboard monitor is on Options › Browser & Clipboard (audit §19.3).
import { ClipboardSection as GeneralPanel } from '../windows/OptionsPanels'
import { EV_CLIPBOARD_CANDIDATE, type ClipboardCandidate, type ClipboardKind } from '../tauri/clipboard'
import type { TrayMenuSpec } from '../tauri/native'
import { ALL_COMMANDS } from '../model/commands'

const shell = (rel: string): string => readFileSync(join(__dirname, '..', '..', '..', '..', rel), 'utf8')

const link = (url: string, kind: ClipboardKind = 'direct'): ClipboardCandidate['links'][number] => ({ url, kind })
const MAGNET = `magnet:?xt=urn:btih:${'b'.repeat(40)}&dn=Some.Film.mkv`

const library = [
  item({ id: 1, name: 'ubuntu.iso', state: 'downloading', done: 400, speed: 1_000_000 }),
  item({ id: 2, name: 'paused.zip', state: 'paused', done: 100 })
]

const trayMenu = (): TrayMenuSpec | undefined => ipc.called('set_tray_menu').at(-1)?.spec as TrayMenuSpec | undefined
const notices = (): Record<string, unknown>[] => ipc.called('notice_show').map((a) => a.notice as Record<string, unknown>)
const toasts = (): HTMLElement[] => [...document.querySelectorAll('.toast')] as HTMLElement[]

async function main(downloads = library): Promise<void> {
  // The shell answers whether it showed the notice; the default mock would
  // answer null, which reads as "suppressed".
  if (!ipc.handlers.has('notice_show')) ipc.handlers.set('notice_show', () => true)
  await renderWith(<MainWindow />, { view: view(downloads) })
  await screen.findByText('ubuntu.iso')
  await waitFor(() => expect(ipc.called('set_tray_menu').length).toBeGreaterThan(0))
}

/** Deliver a clipboard candidate and let the prompt choose its surface. */
const copied = async (...links: ClipboardCandidate['links']): Promise<void> => {
  await act(async () => {
    ipc.emit(EV_CLIPBOARD_CANDIDATE, { links })
    await Promise.resolve()
    await Promise.resolve()
  })
}

/** Put the main window in the notification area, as the close button does. */
const hide = (): void => {
  windowApi.isVisible.mockResolvedValue(false)
}

describe('the tray menu is the application, not a copy of it', () => {
  it('is short: open, add, pause or resume, the clipboard switch, exit', async () => {
    await main()
    expect(Object.keys(trayMenu()!.labels).sort()).toEqual(['add', 'clipboard', 'exit', 'open', 'pause_all', 'resume_all', 'torrent'])
    const labels = trayMenu()!.labels
    expect(labels.add).toBe('Add URL…')
    expect(labels.torrent).toBe('Add Torrent…')
    expect(labels.clipboard).toBe('Clipboard Monitor')
    expect(labels.exit).toBe('Exit VoltGet')
    // Nothing the shell would have to lay out as a submenu.
    expect(trayMenu()).not.toHaveProperty('queues')
    expect(trayMenu()).not.toHaveProperty('limits')
  })

  it('offers Pause All and Resume All only when there is something to pause or resume', async () => {
    await main()
    // One downloading and one paused: both apply.
    expect(trayMenu()).toMatchObject({ can_pause: true, can_resume: true })

    ipc.calls = []
    await renderWith(<MainWindow />, { view: view([item({ id: 3, name: 'done.zip', state: 'completed', done: 1000 })]) })
    await waitFor(() => expect(trayMenu()).toBeTruthy())
    expect(trayMenu()).toMatchObject({ can_pause: false, can_resume: false })
  })

  it('shows the clipboard setting, and a change in Options moves it', async () => {
    await main()
    expect(trayMenu()!.clipboard_on).toBe(true)

    ipc.calls = []
    await renderWith(<GeneralPanel />)
    fireEvent.click(screen.getByRole('checkbox', { name: /Monitor clipboard for download links/ }))
    await waitFor(() => expect(ipc.called('ui_prefs_set')).toHaveLength(1))
    // The preference the tray reads is the one Options wrote.
    expect(ipc.called('ui_prefs_set')[0]).toEqual({ patch: { clipboardMonitor: false } })
  })

  it('the tray toggle writes that same setting, rather than keeping its own', async () => {
    await main()
    act(() => ipc.emit('voltget://tray_command', 'clipboard'))
    await waitFor(() => expect(ipc.called('ui_prefs_set')).toHaveLength(1))
    expect(ipc.called('ui_prefs_set')[0]).toEqual({ patch: { clipboardMonitor: false } })
    // And the menu is rebuilt with the new state.
    await waitFor(() => expect(trayMenu()!.clipboard_on).toBe(false))
  })

  it('Add Torrent from the tray opens the torrent window', async () => {
    await main()
    act(() => ipc.emit('voltget://tray_command', 'torrent'))
    await waitFor(() => expect(ipc.called('open_window').at(-1)?.request).toMatchObject({ kind: 'torrent' }))
  })

  it('Open VoltGet is the application’s own command', async () => {
    await main()
    act(() => ipc.emit('voltget://tray_command', 'open'))
    await waitFor(() => expect(ipc.called('show_main_window')).toHaveLength(1))
  })

  /**
   * The tray can only send what the main window can run. Every fixed id in
   * `tray.rs` is either a command in the registry or the one setting the
   * tray changes; a new menu item that nothing handles is a dead item.
   */
  it('every id the tray can emit is one the main window handles', () => {
    const src = shell('src-tauri/src/tray.rs')
    // Every spelling: `with_id("x", …)`, the `item("x", …)` helper, and the
    // `("x", enabled)` pairs the pause-or-resume choice returns.
    const ids = [...src.matchAll(/(?:with_id|\bitem)\("([a-z_]+)"|\("([a-z_]+)", (?:true|false)\)/g)].map((m) => m[1] ?? m[2])
    const handled = new Set([...ALL_COMMANDS.map((c) => c.tray).filter(Boolean), 'clipboard'])
    expect(new Set(ids)).toEqual(new Set(['open', 'add', 'torrent', 'pause_all', 'resume_all', 'clipboard', 'exit']))
    for (const id of ids) expect(handled.has(id), id).toBe(true)
  })

  /** One process, one icon: a second install would be a second icon. */
  it('the shell installs the tray exactly once, at startup', () => {
    const src = shell('src-tauri/src/lib.rs')
    expect(src.match(/tray::install\(/g) ?? []).toHaveLength(1)
    expect(src).toContain('clipboard::install(app.handle());')
  })
})

describe('where a notice goes', () => {
  it('a copied link with the window on screen is a toast, and nothing on the desktop', async () => {
    await main()
    await copied(link('https://example.com/in-window.zip'))
    expect(await screen.findByText(/in-window\.zip/)).toBeTruthy()
    expect(notices()).toHaveLength(0)
  })

  it('the same link with the window in the tray is a desktop notice, and nothing in the window', async () => {
    await main()
    hide()
    await copied(link('https://example.com/hidden.zip'))
    await waitFor(() => expect(notices()).toHaveLength(1))
    expect(notices()[0]).toMatchObject({
      id: expect.stringMatching(/^clip:/),
      title: 'Download link copied',
      body: 'hidden.zip',
      kind: 'info',
      actions: [{ id: 'download', label: 'Download' }]
    })
    // Never both for one copy.
    expect(toasts()).toHaveLength(0)
  })

  it('a magnet says so, and several links say how many', async () => {
    await main()
    hide()
    await copied(link(MAGNET, 'magnet'))
    await waitFor(() => expect(notices()).toHaveLength(1))
    expect(notices()[0]).toMatchObject({ title: 'Magnet link copied', body: 'Some.Film.mkv' })

    await copied(link('https://example.com/a.zip'), link('https://example.com/b.zip'))
    await waitFor(() => expect(notices()).toHaveLength(2))
    expect(notices()[1]).toMatchObject({ title: '2 links copied', body: '' })
  })

  it('each copy is its own event, and every notice that can still be seen can be acted on', async () => {
    await main()
    hide()
    await copied(link('https://example.com/a.zip'))
    await copied(link('https://example.com/b.zip'))
    await waitFor(() => expect(notices()).toHaveLength(2))
    const [first, second] = notices().map((n) => n.id as string)
    expect(first).not.toBe(second)
    // A Windows toast stays in the notification centre after the next one
    // arrives, so the first is still clickable and opens its own link.
    act(() => ipc.emit('voltget://notice_action', { id: second, action: 'download' }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)?.request).toMatchObject({ kind: 'add', args: { url: 'https://example.com/b.zip' } }))
    act(() => ipc.emit('voltget://notice_action', { id: first, action: 'download' }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)?.request).toMatchObject({ kind: 'add', args: { url: 'https://example.com/a.zip' } }))
    // A notice acts once: a second click on the same one does nothing.
    const opened = ipc.called('open_window').length
    act(() => ipc.emit('voltget://notice_action', { id: first, action: 'download' }))
    await new Promise((r) => setTimeout(r, 30))
    expect(ipc.called('open_window')).toHaveLength(opened)
  })

  it('ignoring a notice creates nothing', async () => {
    await main()
    hide()
    await copied(link('https://example.com/ignored.zip'))
    await waitFor(() => expect(notices()).toHaveLength(1))
    expect(ipc.called('open_window')).toHaveLength(0)
    expect(ipc.called('create_download')).toHaveLength(0)
  })

  it('choosing Download on the notice opens Add Download with that link', async () => {
    await main()
    hide()
    await copied(link('https://example.com/from-notice.bin'))
    await waitFor(() => expect(notices()).toHaveLength(1))

    act(() => ipc.emit('voltget://notice_action', { id: notices().at(-1)!.id, action: 'download' }))
    await waitFor(() =>
      expect(ipc.called('open_window').at(-1)?.request).toMatchObject({ kind: 'add', args: { url: 'https://example.com/from-notice.bin' } })
    )
    expect(ipc.called('create_download')).toHaveLength(0)
  })

  it('a magnet chosen from a notice goes to Add Torrent', async () => {
    await main()
    hide()
    await copied(link(MAGNET, 'magnet'))
    await waitFor(() => expect(notices()).toHaveLength(1))
    act(() => ipc.emit('voltget://notice_action', { id: notices().at(-1)!.id, action: 'download' }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)?.request).toMatchObject({ kind: 'torrent', args: { magnet: MAGNET } }))
  })

  it('an action for a notice Windows suppressed opens nothing', async () => {
    // Quiet hours: the shell says it showed nothing.
    ipc.handlers.set('notice_show', () => false)
    await main()
    hide()
    await copied(link('https://example.com/quiet.zip'))
    await waitFor(() => expect(notices()).toHaveLength(1))

    act(() => ipc.emit('voltget://notice_action', { id: notices().at(-1)!.id, action: 'download' }))
    await new Promise((r) => setTimeout(r, 30))
    expect(ipc.called('open_window')).toHaveLength(0)
  })
})

/**
 * Forms already use `.notice` for an inline message, and that rule comes
 * later in the sheet: a desktop notice wearing the same class was drawn as
 * a tinted inline row with its close button between the text and the
 * action. Found on a real desktop, kept from coming back here.
 */
it('the desktop notice does not wear the inline notice’s class', () => {
  const src = shell('src/renderer/src/windows/NoticeWindow.tsx')
  const classes = [...src.matchAll(/className=\{?['"]([^'"]+)['"]/g)].flatMap((m) => m[1].trim().split(/\s+/))
  expect(classes).toContain('desk-notice')
  expect(classes.filter((c) => c === 'notice' || c.startsWith('notice-'))).toEqual([])
})

describe('the close button explains itself, once', () => {
  it('says where the window went the first time, and never again', async () => {
    await main()
    act(() => ipc.emit('voltget://hidden_to_tray', null))
    await waitFor(() => expect(notices()).toHaveLength(1))
    expect(notices()[0]).toMatchObject({ id: 'close-to-tray', title: 'VoltGet is still running' })
    // Only the fact that it was said is remembered.
    expect(ipc.called('ui_prefs_set').at(-1)).toEqual({ patch: { closeToTrayNoticeShown: true } })

    act(() => ipc.emit('voltget://hidden_to_tray', null))
    await new Promise((r) => setTimeout(r, 30))
    expect(notices()).toHaveLength(1)
  })

  it('and says nothing at all when it has been said before', async () => {
    await renderWith(<MainWindow />, { view: view(library), prefs: { closeToTrayNoticeShown: true } })
    await screen.findByText('ubuntu.iso')
    act(() => ipc.emit('voltget://hidden_to_tray', null))
    await new Promise((r) => setTimeout(r, 30))
    expect(notices()).toHaveLength(0)
  })
})
