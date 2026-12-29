// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Copy a link, Ctrl+N, Enter (V1 master register GUI-119): Add Download starts
 * with the link the clipboard monitor just offered — only that, only once,
 * only for a while — and never reads the clipboard itself.
 */
import { act, cleanup, fireEvent, screen, waitFor } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import { ipc } from './setup'
import { renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import { AddWindow } from '../windows/AddWindow'
import { EV_CLIPBOARD_CANDIDATE, RECENT_LINK_MS, rememberCandidate, takeRecentLink } from '../tauri/clipboard'

afterEach(() => {
  takeRecentLink()
})

describe('the link Add Download starts with', () => {
  it('is the one direct link just offered, taken once', () => {
    rememberCandidate({ links: [{ url: 'https://example.com/a.zip', kind: 'direct' }] }, 1000)
    expect(takeRecentLink(2000)).toBe('https://example.com/a.zip')
    expect(takeRecentLink(2000)).toBeNull()
  })

  it('is nothing for several links, a magnet, or an old offer', () => {
    rememberCandidate({ links: [{ url: 'https://a/1', kind: 'direct' }, { url: 'https://a/2', kind: 'direct' }] }, 0)
    expect(takeRecentLink(1)).toBeNull()
    rememberCandidate({ links: [{ url: 'magnet:?xt=urn:btih:ab', kind: 'magnet' }] }, 0)
    expect(takeRecentLink(1)).toBeNull()
    rememberCandidate({ links: [{ url: 'https://example.com/a.zip', kind: 'direct' }] }, 0)
    expect(takeRecentLink(RECENT_LINK_MS + 1)).toBeNull()
  })

  it('copied link, then Ctrl+N: Add Download opens with it', async () => {
    await renderWith(<MainWindow />, { view: view([]) })
    await waitFor(() => expect(ipc.listeners.get(EV_CLIPBOARD_CANDIDATE)?.size).toBeGreaterThan(0))
    act(() => ipc.emit(EV_CLIPBOARD_CANDIDATE, { links: [{ url: 'https://example.com/a.zip', kind: 'direct' }] }))
    fireEvent.keyDown(window, { key: 'n', ctrlKey: true })
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'add', args: { url: 'https://example.com/a.zip' } } }))
    // Taken: the next Add starts empty.
    fireEvent.keyDown(window, { key: 'n', ctrlKey: true })
    await waitFor(() => expect(ipc.called('open_window')).toHaveLength(2))
    // No link to start with: the window opens empty (the shell is sent no args).
    expect((ipc.called('open_window').at(-1) as { request: { args?: unknown } }).request.args ?? null).toBeNull()
  })

  it('with nothing offered, Add Download asks the shell once what the clipboard holds now, and starts with a direct link (W2)', async () => {
    await renderWith(<MainWindow />, { view: view([]) })
    ipc.handlers.set('clipboard_link_now', () => 'https://example.com/copied.zip')
    fireEvent.keyDown(window, { key: 'n', ctrlKey: true })
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'add', args: { url: 'https://example.com/copied.zip' } } }))
    expect(ipc.called('clipboard_link_now')).toHaveLength(1)
    // Nothing valid on the clipboard: the window opens as it always did.
    ipc.handlers.set('clipboard_link_now', () => null)
    fireEvent.keyDown(window, { key: 'n', ctrlKey: true })
    await waitFor(() => expect(ipc.called('open_window')).toHaveLength(2))
    expect((ipc.called('open_window').at(-1) as { request: { args?: unknown } }).request.args ?? null).toBeNull()
    expect(ipc.called('clipboard_link_now')).toHaveLength(2)
    // The monitor's offer comes first, and the clipboard is not read for it.
    act(() => ipc.emit(EV_CLIPBOARD_CANDIDATE, { links: [{ url: 'https://example.com/offered.zip', kind: 'direct' }] }))
    fireEvent.keyDown(window, { key: 'n', ctrlKey: true })
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'add', args: { url: 'https://example.com/offered.zip' } } }))
    expect(ipc.called('clipboard_link_now')).toHaveLength(2)
  })
})

describe('copy a link, Ctrl+N, Enter (GUI-119)', () => {
  afterEach(() => {
    delete window.__VOLTGET_WINDOW__
  })

  it('the whole chain: the copied link is downloaded, with nothing else typed', async () => {
    ipc.handlers.set('create_download', () => 3)
    await renderWith(<MainWindow />, { view: view([]) })
    await waitFor(() => expect(ipc.listeners.get(EV_CLIPBOARD_CANDIDATE)?.size).toBeGreaterThan(0))
    act(() => ipc.emit(EV_CLIPBOARD_CANDIDATE, { links: [{ url: 'https://example.com/copied.zip', kind: 'direct' }] }))
    fireEvent.keyDown(window, { key: 'n', ctrlKey: true })
    await waitFor(() => expect(ipc.called('open_window')).toHaveLength(1))
    const { request } = ipc.called('open_window')[0] as { request: { kind: string; args: { url: string } } }
    expect(request).toMatchObject({ kind: 'add', args: { url: 'https://example.com/copied.zip' } })
    // The window the shell opens with those args: Enter starts it.
    cleanup()
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: request.args }
    await renderWith(<AddWindow />, { view: view([]) })
    const url = screen.getByLabelText('URL') as HTMLInputElement
    expect(url.value).toBe('https://example.com/copied.zip')
    fireEvent.keyDown(url, { key: 'Enter' })
    await waitFor(() => expect(ipc.called('create_download')).toHaveLength(1))
    expect(ipc.called('create_download')[0]).toMatchObject({ request: { url: 'https://example.com/copied.zip' } })
  })
})

