// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The Unified Smart Download Window (GUI-018): after Download Now, the Add
 * window becomes the download's Progress window — the same window, which
 * never closes — and the probe's warm connection and prefetched bytes go to
 * the download rather than being let go as the form goes. Where it cannot
 * (more links wait in Add, or the shell keeps it Add Download), Add says
 * "Starting…" in place until the download's Progress window has opened where
 * Add is, then closes. Stage 8 is untouched: the create still happens at
 * once; Download Later closes at once; a queued start says where it went.
 */
import { act, fireEvent, screen, waitFor } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import { ipc, windowApi } from './setup'
import { item, renderWith, view } from './harness'
import { AddWindow } from '../windows/AddWindow'
import { WindowView } from '../app/windowView'

afterEach(() => {
  delete window.__VOLTGET_WINDOW__
  delete document.documentElement.dataset.window
})

const probeInfo = { final_url: 'https://example.com/u.zip', file_name: 'u.zip', size: 4096, content_type: 'application/zip', range_capable: true, category: 'archives' }

describe('Download Now: the Add window becomes the download’s Progress window (GUI-018)', () => {
  it('turns into the Progress window in place: nothing closes, nothing is handed to another window, the probe is not let go', async () => {
    ipc.handlers.set('probe_url', () => probeInfo)
    ipc.handlers.set('create_download', () => 5)
    ipc.handlers.set('add_becomes_progress', () => true)
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { url: 'https://example.com/u.zip' } }
    const d = item({ id: 5, name: 'u.zip', url: 'https://example.com/u.zip', state: 'downloading', done: 100, total: 4096 })
    const { store } = await renderWith(<WindowView />, { view: view([d]) })
    // The probe answered (after typing settles): it holds a connection and
    // the first bytes for the download.
    await waitFor(() => expect(ipc.called('probe_url')).toHaveLength(1), { timeout: 2000 })
    await act(async () => {
      fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    })
    await waitFor(() => expect(ipc.called('add_becomes_progress')).toEqual([{ id: 5 }]))
    // The same window now shows the download.
    await waitFor(() => expect(window.__VOLTGET_WINDOW__).toMatchObject({ kind: 'progress', download: 5 }))
    expect(document.documentElement.dataset.window).toBe('progress')
    await waitFor(() => expect(screen.queryByRole('button', { name: 'Download Now' })).toBeNull())
    expect(store.progressAsked).toBeGreaterThanOrEqual(1)
    // Not closed, and no second window: no hand-over, no watch, no wait.
    expect(windowApi.close).not.toHaveBeenCalled()
    expect(ipc.called('progress_handover')).toEqual([])
    expect(ipc.called('lifecycle_watch')).toEqual([])
    expect(ipc.called('download_window_open')).toEqual([])
    // The form went, and its probe went to the download with the window.
    expect(ipc.called('release_probe')).toEqual([])
    const order = ipc.calls.map((c) => c.cmd).filter((c) => ['create_download', 'add_becomes_progress'].includes(c))
    expect(order).toEqual(['create_download', 'add_becomes_progress'])
  })

  it('when the shell keeps it Add Download, hands over, says Starting…, and closes only once the Progress window is up', async () => {
    let polls = 0
    ipc.handlers.set('create_download', () => 5)
    ipc.handlers.set('add_becomes_progress', () => false)
    ipc.handlers.set('download_window_open', () => ++polls >= 3)
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { url: 'https://example.com/a.zip' } }
    await renderWith(<AddWindow />, { view: view([]) })
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    expect(await screen.findByText(/Starting the download/)).toBeTruthy()
    await waitFor(() => expect(windowApi.close).toHaveBeenCalledTimes(1), { timeout: 2000 })
    expect(polls).toBeGreaterThanOrEqual(3)
    const order = ipc.calls.map((c) => c.cmd).filter((c) => ['create_download', 'add_becomes_progress', 'progress_handover', 'lifecycle_watch'].includes(c))
    expect(order).toEqual(['create_download', 'add_becomes_progress', 'progress_handover', 'lifecycle_watch'])
    expect(ipc.called('progress_handover')).toEqual([{ id: 5 }])
    expect(window.__VOLTGET_WINDOW__?.kind).toBe('add')
  })

  it('with another link waiting in Add, stays Add Download and hands the download’s window its place', async () => {
    ipc.handlers.set('create_download', () => 9)
    ipc.handlers.set('add_becomes_progress', () => true)
    ipc.handlers.set('download_window_open', () => true)
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { url: 'https://example.com/first.zip' } }
    await renderWith(<AddWindow />, { view: view([]) })
    // The browser sends another link while the first is shown (GUI-010).
    await waitFor(() => expect(ipc.listeners.get('voltget://window_args')?.size ?? 0).toBeGreaterThan(0))
    act(() => ipc.emit('voltget://window_args', { url: 'https://example.com/second.zip' }))
    await screen.findByText(/More from the browser after this one: 1/)
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    await waitFor(() => expect(ipc.called('progress_handover')).toEqual([{ id: 9 }]))
    expect(ipc.called('add_becomes_progress')).toEqual([])
    // The second link is shown next; the window stays open for it.
    await waitFor(() => expect((screen.getByLabelText('URL') as HTMLInputElement).value).toContain('second.zip'))
    expect(windowApi.close).not.toHaveBeenCalled()
  })

  it('with the Progress window turned off, Add closes at once', async () => {
    ipc.handlers.set('create_download', () => 6)
    ipc.handlers.set('download_window_open', () => false)
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { url: 'https://example.com/b.zip' } }
    await renderWith(<AddWindow />, { view: view([]), prefs: { showProgressWindow: false } })
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    await waitFor(() => expect(windowApi.close).toHaveBeenCalledTimes(1))
    expect(ipc.called('download_window_open')).toEqual([])
    expect(ipc.called('add_becomes_progress')).toEqual([])
  })

  it('a start that waits in a full queue says where it went, is watched, and becomes no Progress window', async () => {
    ipc.handlers.set('create_download', () => 8)
    ipc.handlers.set('add_becomes_progress', () => true)
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { url: 'https://example.com/q.zip' } }
    await renderWith(<AddWindow />, { view: view([item({ id: 8, state: 'queued' })]) })
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    await waitFor(() => expect(windowApi.close).toHaveBeenCalledTimes(1), { timeout: 4000 })
    expect(ipc.called('lifecycle_watch')).toEqual([{ id: 8 }])
    expect(ipc.called('add_becomes_progress')).toEqual([])
  })

  it('Download Later neither hands over nor waits', async () => {
    ipc.handlers.set('create_download', () => 7)
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { url: 'https://example.com/c.zip' } }
    await renderWith(<AddWindow />, { view: view([]) })
    fireEvent.click(screen.getByRole('button', { name: 'Download Later' }))
    await waitFor(() => expect(windowApi.close).toHaveBeenCalledTimes(1))
    expect(ipc.called('progress_handover')).toEqual([])
    expect(ipc.called('download_window_open')).toEqual([])
    expect(ipc.called('add_becomes_progress')).toEqual([])
  })
})
