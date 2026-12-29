// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Video Intelligence, the desktop side of a video choice from the browser:
 * the VoltGet tab's Download (or a choice from its menu, or the context menu
 * on a video) reaches the main window, Add Download opens in its
 * confirmation view with exactly what was chosen, and nothing is created
 * until the user starts it. Closing it lets the held request go.
 *
 * Mocked at the IPC boundary (setup.ts): the bridge's half is tested in
 * Rust (voltget-browser-bridge), the extension's in node (extensions/tests).
 */

import { afterEach, describe, expect, it } from 'vitest'
import { act, cleanup, fireEvent, screen, waitFor } from '@testing-library/react'
import { ipc } from './setup'
import { renderWith, view } from './harness'
import { AddWindow } from '../windows/AddWindow'
import { BrowserPrompts } from '../main/BrowserPrompts'
import { STATUS, statusOf } from '../model/status'
import { committedFraction, totalBytes } from '../model/progress'

const CONFIRM = '0123456789abcdef0123456789abcdef'
const VIEW = {
  confirm_id: CONFIRM,
  items: [{ title: 'أغنية جميلة — Live at the Hall', file_name: null, host: 'www.youtube.com', choice: '1080p60 · H.264 · AAC', size_bytes: 245_000_000, size_exact: false, disk_bytes: 490_000_000, media: true }],
  browser: 'Google Chrome',
  private: false
}

afterEach(() => {
  delete window.__VOLTGET_WINDOW__
  delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
})

describe('a video choice from the browser', () => {
  it('the main window opens Add Download in its confirmation view, and creates nothing itself', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    ipc.handlers.set('browser_pending_pairings', () => [])
    ipc.handlers.set('browser_held_downloads', () => [])
    await renderWith(<BrowserPrompts />)
    await waitFor(() => expect(ipc.listeners.get('voltget://browser_confirm_download')?.size).toBe(1))
    act(() => ipc.emit('voltget://browser_confirm_download', VIEW))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'add', args: { confirm_id: CONFIRM } } }))
    expect(ipc.called('create_download')).toEqual([])
    expect(ipc.called('browser_confirm_download')).toEqual([])
  })

  it('shows exactly what was chosen — an estimated size marked as such — and starts only on Download Now', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { confirm_id: CONFIRM } }
    ipc.handlers.set('browser_pending_confirmation', () => VIEW)
    ipc.handlers.set('browser_confirm_download', () => [42])
    await renderWith(<AddWindow />, { view: view([]) })
    expect(await screen.findByText('أغنية جميلة — Live at the Hall')).toBeTruthy()
    expect(screen.getByText('1080p60 · H.264 · AAC')).toBeTruthy()
    expect(screen.getByText(/^≈ /)).toBeTruthy()
    // F18: combining needs room for the tracks and the file made from them.
    expect(screen.getByText(/^Needs about .+ free while it downloads and finishes\.$/)).toBeTruthy()
    expect(screen.getByText('www.youtube.com')).toBeTruthy()
    // Nothing yet: no download, no confirmation sent.
    expect(ipc.called('browser_confirm_download')).toEqual([])
    expect(ipc.called('create_download')).toEqual([])
    fireEvent.change(screen.getByLabelText('Save as'), { target: { value: 'Concert' } })
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    await waitFor(() => expect(ipc.called('browser_confirm_download').length).toBe(1))
    expect(ipc.called('browser_confirm_download')[0]).toMatchObject({ confirmId: CONFIRM, fileName: 'Concert', destinationDir: null, start: true })
    // Started: closing the window does not dismiss what was started.
    cleanup()
    expect(ipc.called('browser_dismiss_download')).toEqual([])
  })

  it('Download Later adds it without starting; closing without either lets the held request go', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { confirm_id: CONFIRM } }
    ipc.handlers.set('browser_pending_confirmation', () => VIEW)
    ipc.handlers.set('browser_confirm_download', () => [43])
    await renderWith(<AddWindow />, { view: view([]) })
    await screen.findByText('1080p60 · H.264 · AAC')
    fireEvent.click(screen.getByRole('button', { name: 'Download Later' }))
    await waitFor(() => expect(ipc.called('browser_confirm_download')[0]).toMatchObject({ start: false }))
    cleanup()

    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { confirm_id: CONFIRM } }
    await renderWith(<AddWindow />, { view: view([]) })
    await screen.findByText('1080p60 · H.264 · AAC')
    cleanup()
    expect(ipc.called('browser_dismiss_download')).toEqual([{ confirmId: CONFIRM }])
  })

  it('an expired request says so, and offers nothing to start', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { confirm_id: CONFIRM } }
    ipc.handlers.set('browser_pending_confirmation', () => null)
    await renderWith(<AddWindow />, { view: view([]) })
    expect(await screen.findByText('This request has expired. Send it again from the browser.')).toBeTruthy()
    expect((screen.getByRole('button', { name: 'Download Now' }) as HTMLButtonElement).disabled).toBe(true)
  })
})

describe('finishing a media download', () => {
  const base = { held: false, retrying: false, waiting: null, state: 'verifying' as const }
  it('says which step it is on, and converting has its own measure', () => {
    expect(statusOf({ ...base, mediaPhase: { phase: 'merging', fraction: null } })).toBe('merging')
    expect(statusOf({ ...base, mediaPhase: { phase: 'converting', fraction: 0.4 } })).toBe('converting')
    expect(statusOf({ ...base, mediaPhase: { phase: 'verifying', fraction: null } })).toBe('checkingFile')
    expect(statusOf(base)).toBe('verifying')
    expect(STATUS.converting.label).toBe('media.phase.converting')
    expect(committedFraction({ done: 100, total: 100, state: 'verifying', mediaPhase: { phase: 'converting', fraction: 0.4 } })).toBeCloseTo(0.4)
    expect(committedFraction({ done: 100, total: 100, state: 'verifying', mediaPhase: { phase: 'merging', fraction: null } })).toBe(1)
  })

  it('an estimated total is marked; an exact one, or a finished download, is not', () => {
    expect(totalBytes({ total: 2_000_000, state: 'downloading', totalIsEstimate: true }, 'en')).toMatch(/^≈ /)
    expect(totalBytes({ total: 2_000_000, state: 'downloading', totalIsEstimate: false }, 'en')).not.toMatch(/≈/)
    expect(totalBytes({ total: 2_000_000, state: 'completed', totalIsEstimate: true }, 'en')).not.toMatch(/≈/)
  })
})
