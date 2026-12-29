// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Owner Override 05, the desktop side of "Download with VoltGet" in the
 * browser: the link arrives (bridge → main window only), VoltGet's own Add
 * Download window opens with it — and with what the browser would have sent
 * for it — and nothing is created until the user confirms. A link that turns
 * out to be a web page is said to be one before anything is saved.
 *
 * Mocked at the IPC boundary (setup.ts): the bridge's half is tested in Rust
 * (voltget-browser-bridge tests/bridge.rs), the extension's in node
 * (extensions/tests/menus.test.js).
 */

import { afterEach, describe, expect, it } from 'vitest'
import { act, fireEvent, screen, waitFor } from '@testing-library/react'
import { ipc } from './setup'
import { renderWith, view } from './harness'
import { AddWindow, isWebPage } from '../windows/AddWindow'
import { BrowserPrompts, reviewLinks } from '../main/BrowserPrompts'
import { makeI18n, loadMessages } from '../i18n'

const LINK = 'https://cdn.example.com/files/setup-1.2.exe'
const FROM = { url: LINK, referrer: 'https://www.example.com/releases/', cookie: 'sid=SECRET', user_agent: 'Mozilla/5.0 Chrome/153', file_name: null }

afterEach(() => {
  delete window.__VOLTGET_WINDOW__
  delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
})

describe('a link from the browser menu', () => {
  it('opens Add Download with the link and what the browser would send for it; several open Add Batch', async () => {
    const t = makeI18n('en', await loadMessages('en')).t
    await reviewLinks([FROM], t)
    expect(ipc.called('open_window').at(-1)).toMatchObject({
      request: { kind: 'add', args: { url: LINK, referrer: FROM.referrer, cookie: 'sid=SECRET', user_agent: FROM.user_agent, name: null } }
    })
    await reviewLinks([FROM, { ...FROM, url: 'https://cdn.example.com/b.zip' }], t)
    expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'batch', args: { text: `${LINK}\nhttps://cdn.example.com/b.zip` } } })
    expect(ipc.called('create_download')).toEqual([])
  })

  it('the main window acts on the bridge’s event, and creates nothing itself', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    ipc.handlers.set('browser_pending_pairings', () => [])
    ipc.handlers.set('browser_held_downloads', () => [])
    await renderWith(<BrowserPrompts />)
    await waitFor(() => expect(ipc.listeners.get('voltget://browser_review')?.size).toBe(1))
    act(() => ipc.emit('voltget://browser_review', [FROM]))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'add', args: { url: LINK } } }))
    expect(ipc.called('create_download')).toEqual([])
  })

  it('the Add Download window is filled in from it; the user confirms, and the request carries the browser’s', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { url: LINK, referrer: FROM.referrer, cookie: 'sid=SECRET', user_agent: FROM.user_agent, name: null } }
    ipc.handlers.set('probe_url', () => ({ final_url: LINK, file_name: 'setup-1.2.exe', size: 2048, content_type: 'application/x-msdownload', range_capable: true, category: 'applications' }))
    ipc.handlers.set('create_download', () => 9)
    await renderWith(<AddWindow />, { view: view([]) })
    expect((screen.getByLabelText('URL') as HTMLInputElement).value).toBe(LINK)
    await screen.findByText('2.00 KB', {}, { timeout: 3000 })
    // Not a page: no warning.
    expect(document.querySelector('.add-page-note')).toBeNull()
    expect(ipc.called('create_download')).toEqual([])
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    await waitFor(() => expect(ipc.called('create_download').length).toBe(1))
    const req = (ipc.called('create_download')[0] as { request: Record<string, unknown> }).request
    expect(req).toMatchObject({ url: LINK, referer: FROM.referrer, cookie: 'sid=SECRET', user_agent: FROM.user_agent })
    // The dialog's probe asked as the download does, so a signed-in link's
    // name and size are the file's (GUI-006).
    expect(ipc.called('probe_url')[0]).toEqual({ url: LINK, context: { referrer: FROM.referrer, cookie: 'sid=SECRET', user_agent: FROM.user_agent } })
  })

  it('a web page is said to be one before anything is saved', async () => {
    const page = 'https://www.example.com/releases/'
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { url: page, referrer: null, cookie: null, user_agent: null, name: null } }
    ipc.handlers.set('probe_url', () => ({ final_url: page, file_name: 'releases.html', size: 5120, content_type: 'text/html; charset=utf-8', range_capable: false, category: 'other' }))
    await renderWith(<AddWindow />, { view: view([]) })
    const note = await screen.findByText('This link opens a web page, not a file. Downloading it saves the page itself.', {}, { timeout: 3000 })
    expect(note.closest('[role=status]')).toBeTruthy()
    expect(ipc.called('create_download')).toEqual([])
  })

  it('in Arabic too', async () => {
    const page = 'https://www.example.com/'
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { url: page } }
    ipc.handlers.set('probe_url', () => ({ final_url: page, file_name: 'index.html', size: 10, content_type: 'application/xhtml+xml', range_capable: false, category: 'other' }))
    await renderWith(<AddWindow />, { view: view([]), locale: 'ar' })
    expect(await screen.findByText('يفتح هذا الرابط صفحة ويب وليس ملفًا. تنزيله يحفظ الصفحة نفسها.', {}, { timeout: 3000 })).toBeTruthy()
  })

  it('what counts as a page', () => {
    expect(isWebPage('text/html')).toBe(true)
    expect(isWebPage('TEXT/HTML; charset=utf-8')).toBe(true)
    expect(isWebPage('application/xhtml+xml')).toBe(true)
    expect(isWebPage('application/zip')).toBe(false)
    expect(isWebPage('text/htmlx')).toBe(false)
    expect(isWebPage(null)).toBe(false)
  })
})
