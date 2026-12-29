// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The updater as the windows show it: the dialog through each state,
 * Options, About, the Help menu, notifications, Arabic.
 *
 * Discovery, signatures, staging and installing are the Core's and the
 * shell's (`voltget-update`, `voltget-app-api/tests/update.rs`,
 * `src-tauri/src/updater.rs`). Here their status is played back to see that
 * every window says the same true thing: offline is never "up to date", a
 * rejected update is never installable, release notes are never markup,
 * and a notice never names an address.
 */

import { describe, expect, it } from 'vitest'
import { act, fireEvent, screen, waitFor } from '@testing-library/react'
import { ipc, windowApi } from './setup'
import { renderWith } from './harness'
import { MainWindow } from '../main/MainWindow'
import { UpdateDialog } from '../main/UpdateDialog'
import { GeneralPanel, NotificationsPanel } from '../windows/OptionsPanels'
import { AboutWindow } from '../windows/AboutWindow'
import { retryOf, updateLine } from '../model/updateView'
import { EV_UPDATE, EV_UPDATE_OPEN, type UpdateStatus } from '../tauri/update'
import type { DesktopNotice as Notice } from '../tauri/notice'

let seq = 1

function status(s: Partial<UpdateStatus> = {}): UpdateStatus {
  return {
    state: 'idle',
    configured: true,
    current_version: '1.0.0',
    release: null,
    received: 0,
    total: null,
    fault: null,
    security: false,
    last_checked_unix: null,
    auto_check: true,
    dismissed: false,
    waiting_for_idle: false,
    just_updated: false,
    manual: false,
    notice: null,
    seq: seq++,
    ...s
  }
}

const release = { version: '1.1.0', published: '2026-10-01T12:00:00Z', notes: 'Faster.\nFixes.', size: 12 * 1024 * 1024 }
const available = (s: Partial<UpdateStatus> = {}): UpdateStatus => status({ state: 'available', release, total: release.size, ...s })

/** The Core's status, as the shell answers and then announces it. */
function serve(s: UpdateStatus): void {
  ipc.handlers.set('update_status', () => s)
}

function push(s: UpdateStatus): void {
  act(() => ipc.emit(EV_UPDATE, s))
}

const notices = (): Notice[] => ipc.called('notice_show').map((a) => a.notice as Notice)

describe('what each state means', () => {
  it('offline is "unable to check", never "up to date"', () => {
    expect(updateLine(status({ state: 'failed', fault: 'offline' }))?.key).toBe('update.unableToCheck')
    expect(updateLine(status({ state: 'up_to_date' }))?.key).toBe('update.upToDate')
    expect(updateLine(status({ state: 'idle' }))).toBeNull()
  })

  it('a build with no update source says so', () => {
    expect(updateLine(status({ configured: false }))?.key).toBe('update.notConfigured')
  })

  it('a rejected update can only be checked for again, never retried or installed', () => {
    const rejected = status({ state: 'failed', fault: 'signature_invalid', security: true, release: null })
    expect(retryOf(rejected)).toBe('check')
    expect(updateLine(rejected)).toMatchObject({ key: 'update.rejected.title', tone: 'error' })
    expect(retryOf(status({ state: 'failed', fault: 'offline', release }))).toBe('download')
    expect(retryOf(status({ state: 'failed', fault: 'not_configured' }))).toBeNull()
  })
})

describe('the update dialog', () => {
  it('shows current and new versions, the size and the notes, as text', async () => {
    const hostile = available({ release: { ...release, notes: '<img src=x onerror=alert(1)>\n<b>bold</b>' } })
    await renderWith(<UpdateDialog status={hostile} onClose={() => undefined} />)
    // The versions as people read them (V1.0): 1.1.0 is "1.1".
    expect(screen.getByRole('heading', { name: /^VoltGet .?1\.1.? is available$/ })).toBeTruthy()
    expect(screen.getByText('1.0')).toBeTruthy()
    expect(screen.getByText('12.0 MB')).toBeTruthy()
    // Markup arrives as characters; nothing is rendered from it.
    expect(screen.getByText(/<img src=x onerror=alert\(1\)>/)).toBeTruthy()
    expect(document.querySelector('.update-notes img')).toBeNull()
    expect(document.querySelector('.update-notes b')).toBeNull()
  })

  it('long notes are summarised until asked for', async () => {
    const notes = Array.from({ length: 12 }, (_, i) => `line ${i + 1}`).join('\n')
    await renderWith(<UpdateDialog status={available({ release: { ...release, notes } })} onClose={() => undefined} />)
    expect(screen.queryByText(/line 12/)).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: 'View release notes' }))
    expect(screen.getByText(/line 12/)).toBeTruthy()
  })

  it('Download & Install asks the Core, Later dismisses', async () => {
    let closed = false
    await renderWith(<UpdateDialog status={available()} onClose={() => (closed = true)} />)
    fireEvent.click(screen.getByRole('button', { name: 'Download & Install' }))
    await waitFor(() => expect(ipc.called('update_download')).toHaveLength(1))
    fireEvent.click(screen.getByRole('button', { name: 'Later' }))
    await waitFor(() => expect(ipc.called('update_later')).toHaveLength(1))
    expect(closed).toBe(true)
  })

  it('downloading shows progress and can be cancelled', async () => {
    await renderWith(<UpdateDialog status={status({ state: 'downloading', release, received: 3 * 1024 * 1024, total: release.size })} onClose={() => undefined} />)
    expect(screen.getByRole('progressbar').getAttribute('aria-valuenow')).toBe('25')
    expect(screen.getByText(/3\.00 MB of 12\.0 MB/)).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Cancel download' }))
    await waitFor(() => expect(ipc.called('update_cancel')).toHaveLength(1))
  })

  it('verifying says what it is doing', async () => {
    await renderWith(<UpdateDialog status={status({ state: 'verifying', release })} onClose={() => undefined} />)
    expect(screen.getByText(/Checking the update.s signature/)).toBeTruthy()
  })

  it('ready and idle: Install now', async () => {
    ipc.handlers.set('update_active_work', () => ({ downloads: 0, torrents: 0, debrid: 0, extractions: 0, scans: 0 }))
    await renderWith(<UpdateDialog status={status({ state: 'ready', release })} onClose={() => undefined} />)
    const now = await screen.findByRole('button', { name: 'Install now' })
    await waitFor(() => expect((now as HTMLButtonElement).disabled).toBe(false))
    expect(screen.queryByRole('button', { name: 'Install when transfers finish' })).toBeNull()
    fireEvent.click(now)
    await waitFor(() => expect(ipc.called('update_install')).toEqual([{ when: 'now' }]))
  })

  it('ready while transfers run: the user chooses now, when they finish, or later', async () => {
    ipc.handlers.set('update_active_work', () => ({ downloads: 2, torrents: 1, debrid: 0, extractions: 0, scans: 0 }))
    await renderWith(<UpdateDialog status={status({ state: 'ready', release })} onClose={() => undefined} />)
    expect(await screen.findByText(/Installing now pauses them safely/)).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Install when transfers finish' }))
    await waitFor(() => expect(ipc.called('update_install')).toEqual([{ when: 'when_idle' }]))
  })

  it('an installer that could not start is said, and can be tried again', async () => {
    ipc.handlers.set('update_active_work', () => ({ downloads: 0, torrents: 0, debrid: 0, extractions: 0, scans: 0 }))
    await renderWith(<UpdateDialog status={status({ state: 'ready', release, fault: 'install_failed' })} onClose={() => undefined} />)
    expect(screen.getByRole('alert').textContent).toMatch(/installer couldn't be started/)
    expect(await screen.findByRole('button', { name: 'Install now' })).toBeTruthy()
  })

  it('a signature failure is a hard stop: no install, no retry of that package', async () => {
    await renderWith(<UpdateDialog status={status({ state: 'failed', fault: 'signature_invalid', security: true })} onClose={() => undefined} />)
    expect(screen.getByRole('heading', { name: 'Update rejected' })).toBeTruthy()
    expect(screen.getByRole('alert').textContent).toMatch(/did not pass VoltGet's signature check/)
    for (const name of [/Install/, /Try again/, /Download/]) expect(screen.queryByRole('button', { name })).toBeNull()
    expect(screen.getByRole('button', { name: 'Check again' })).toBeTruthy()
  })

  it('a failed download offers Try again', async () => {
    await renderWith(<UpdateDialog status={status({ state: 'failed', fault: 'offline', release })} onClose={() => undefined} />)
    expect(screen.getByText(/couldn't reach the update server/)).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Try again' }))
    await waitFor(() => expect(ipc.called('update_download')).toHaveLength(1))
  })

  it('up to date is said plainly', async () => {
    await renderWith(<UpdateDialog status={status({ state: 'up_to_date' })} onClose={() => undefined} />)
    expect(screen.getByText('VoltGet is up to date.')).toBeTruthy()
  })
})

describe('Options › Updates', () => {
  it('shows the version, when it last looked, and the switch', async () => {
    serve(status({ state: 'up_to_date', last_checked_unix: 1790000000 }))
    ipc.handlers.set('update_set_auto_check', (a) => status({ auto_check: a.enabled as boolean }))
    await renderWith(<GeneralPanel />)
    expect(await screen.findByText('1.0')).toBeTruthy()
    expect(screen.queryByText('Never')).toBeNull()
    const auto = screen.getByRole('checkbox', { name: 'Automatically check for updates' }) as HTMLInputElement
    expect(auto.checked).toBe(true)
    fireEvent.click(auto)
    await waitFor(() => expect(ipc.called('update_set_auto_check')).toEqual([{ enabled: false }]))
  })

  it('Check for updates gives an explicit answer, including failure', async () => {
    serve(status())
    ipc.handlers.set('update_check', () => status({ state: 'failed', fault: 'offline', manual: true }))
    await renderWith(<GeneralPanel />)
    expect(await screen.findByText('Never')).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Check for updates' }))
    await waitFor(() => expect(ipc.called('update_check')).toHaveLength(1))
    push(status({ state: 'failed', fault: 'offline', manual: true }))
    expect(await screen.findByText(/Unable to check for updates/)).toBeTruthy()
    expect(screen.queryByText(/up to date/)).toBeNull()
    push(status({ state: 'up_to_date', manual: true }))
    expect(await screen.findByText('VoltGet is up to date.')).toBeTruthy()
  })

  it('an update found offers View, which opens the dialog in the main window', async () => {
    serve(available())
    ipc.handlers.set('show_main_window', () => null)
    await renderWith(<GeneralPanel />)
    fireEvent.click(await screen.findByRole('button', { name: 'View' }))
    await waitFor(() => expect(ipc.called(`emitTo:${EV_UPDATE_OPEN}`)).toEqual([{ target: 'main' }]))
  })

  it('a build without updates says so and offers nothing that can only fail', async () => {
    serve(status({ configured: false }))
    await renderWith(<GeneralPanel />)
    expect(await screen.findByText("Updates aren't set up in this build.")).toBeTruthy()
    expect((screen.getByRole('button', { name: 'Check for updates' }) as HTMLButtonElement).disabled).toBe(true)
    expect((screen.getByRole('checkbox', { name: 'Automatically check for updates' }) as HTMLInputElement).disabled).toBe(true)
  })

  it('has its own notification switch', async () => {
    await renderWith(<NotificationsPanel />)
    fireEvent.click(screen.getByRole('checkbox', { name: /An update is available/ }))
    await waitFor(() => expect(ipc.called('ui_prefs_set')).toEqual([{ patch: { notifyOnUpdate: false } }]))
  })
})

describe('About', () => {
  it('shows the version the updater uses, and the same check', async () => {
    serve(status({ current_version: '1.0.0' }))
    ipc.handlers.set('update_check', () => status({ state: 'checking' }))
    await renderWith(<AboutWindow />)
    expect(await screen.findByText('Version 1.0')).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Check for Updates' }))
    await waitFor(() => expect(ipc.called('update_check')).toHaveLength(1))
  })
})

describe('the main window', () => {
  it('Help › Check for Updates… opens the dialog and checks', async () => {
    serve(status())
    ipc.handlers.set('update_check', () => status({ state: 'checking', manual: true }))
    await renderWith(<MainWindow />)
    fireEvent.mouseDown(await screen.findByRole('menuitem', { name: 'Help' }))
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Check for Updates…' }))
    await waitFor(() => expect(ipc.called('update_check')).toHaveLength(1))
    push(status({ state: 'checking', manual: true }))
    expect(await screen.findByRole('dialog')).toBeTruthy()
    push(status({ state: 'up_to_date', manual: true }))
    expect(await screen.findByText('VoltGet is up to date.')).toBeTruthy()
  })

  it('another window can ask for the dialog', async () => {
    serve(available())
    await renderWith(<MainWindow />)
    await waitFor(() => expect(ipc.called('update_status').length).toBeGreaterThan(0))
    act(() => ipc.emit(EV_UPDATE_OPEN, undefined))
    expect(await screen.findByRole('heading', { name: /is available/ })).toBeTruthy()
  })

  it('an update found while VoltGet is hidden is a desktop notice that names no address', async () => {
    ipc.handlers.set('notice_show', () => true)
    serve(status())
    windowApi.isVisible.mockResolvedValue(false)
    await renderWith(<MainWindow />)
    await waitFor(() => expect(ipc.called('update_status').length).toBeGreaterThan(0))
    push(available({ notice: 'available' }))
    await waitFor(() => expect(notices()).toHaveLength(1))
    const n = notices()[0]
    expect(n.title).toBe('Update available')
    expect(n.body).toMatch(/1\.1\.0/)
    expect(JSON.stringify(n)).not.toMatch(/https?:|github|\.exe/)
    expect(n.actions?.map((a) => a.id)).toEqual(['view', 'later'])
    // A passive notice does not bring VoltGet forward.
    expect(ipc.called('show_main_window')).toHaveLength(0)
  })

  it('ready and failed notices, once each', async () => {
    ipc.handlers.set('notice_show', () => true)
    serve(status())
    windowApi.isVisible.mockResolvedValue(false)
    await renderWith(<MainWindow />)
    await waitFor(() => expect(ipc.called('update_status').length).toBeGreaterThan(0))
    const ready = status({ state: 'ready', release, notice: 'ready' })
    push(ready)
    push(ready)
    await waitFor(() => expect(notices()).toHaveLength(1))
    expect(notices()[0].title).toBe('Update ready to install')
    push(status({ state: 'failed', fault: 'signature_invalid', security: true, notice: 'failed' }))
    await waitFor(() => expect(notices()).toHaveLength(2))
    expect(notices()[1].title).toBe('Update rejected')
  })

  it('no notice repeats what the open dialog already shows', async () => {
    ipc.handlers.set('notice_show', () => true)
    serve(available())
    await renderWith(<MainWindow />)
    await waitFor(() => expect(ipc.called('update_status').length).toBeGreaterThan(0))
    act(() => ipc.emit(EV_UPDATE_OPEN, undefined))
    expect(await screen.findByRole('dialog')).toBeTruthy()
    push(status({ state: 'failed', fault: 'signature_invalid', security: true, notice: 'failed' }))
    expect(await screen.findByRole('heading', { name: 'Update rejected' })).toBeTruthy()
    await new Promise((r) => setTimeout(r, 50))
    expect(document.querySelectorAll('.toast')).toHaveLength(0)
    expect(notices()).toHaveLength(0)
  })

  it('the update notice follows its own switch', async () => {
    ipc.handlers.set('notice_show', () => true)
    serve(status())
    windowApi.isVisible.mockResolvedValue(false)
    await renderWith(<MainWindow />, { prefs: { notifyOnUpdate: false } })
    await waitFor(() => expect(ipc.called('update_status').length).toBeGreaterThan(0))
    push(available({ notice: 'available' }))
    await new Promise((r) => setTimeout(r, 50))
    expect(notices()).toHaveLength(0)
  })

  it('after an update, says so once', async () => {
    serve(status({ just_updated: true, current_version: '1.1.0' }))
    await renderWith(<MainWindow />)
    expect(await screen.findByText(/^VoltGet was updated to .?1\.1.?\.$/)).toBeTruthy()
  })
})

describe('in Arabic', () => {
  it('the dialog is Arabic and the versions stay left-to-right', async () => {
    await renderWith(<UpdateDialog status={available()} onClose={() => undefined} />, { locale: 'ar' })
    const title = screen.getByRole('heading', { level: 2 })
    expect(title.textContent).toMatch(/^VoltGet .*متوفر$/)
    // The heading isolates the version; the table cells are LTR elements.
    expect(title.textContent).toContain('\u20661.1\u2069')
    const cell = screen.getByText('1.0')
    expect(cell.closest('[dir="ltr"]')).toBeTruthy()
    expect(screen.getByRole('button', { name: 'تنزيل وتثبيت' })).toBeTruthy()
  })

  it('a rejected update reads as a rejection in Arabic', async () => {
    await renderWith(<UpdateDialog status={status({ state: 'failed', fault: 'signature_invalid', security: true })} onClose={() => undefined} />, { locale: 'ar' })
    expect(screen.getByRole('heading', { name: 'رُفض التحديث' })).toBeTruthy()
  })
})
