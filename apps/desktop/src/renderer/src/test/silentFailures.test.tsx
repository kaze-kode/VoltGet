// SPDX-License-Identifier: AGPL-3.0-only
/**
 * No action fails silently (V1 master register GUI-039): each of the actions
 * the audit listed, with its IPC call refused, shows a warning that says so.
 * The Network Inspector's Refresh is in feedback.test.tsx.
 */
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import { BrowserPrompts } from '../main/BrowserPrompts'
import { UpdateDialog } from '../main/UpdateDialog'
import { useOpenDownload } from '../app/useOpenDownload'
import { EV_CLIPBOARD_CANDIDATE } from '../tauri/clipboard'

afterEach(() => {
  delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
})

const refused = (): never => {
  throw { kind: 'engine', message: 'the shell refused it' }
}
const warned = async (): Promise<HTMLElement> => waitFor(() => {
  const w = document.querySelector('.toast.warn') as HTMLElement | null
  expect(w, 'no warning was shown').toBeTruthy()
  return w as HTMLElement
})

describe('no silent failures (GUI-039)', () => {
  it('Open Windows Security from a threat notice that cannot open says so', async () => {
    ipc.handlers.set('open_download', () => {
      throw { kind: 'threat_detected', message: 'threat' }
    })
    ipc.handlers.set('open_windows_security', refused)
    function Opener(): JSX.Element {
      const open = useOpenDownload()
      return <button onClick={() => void open(1, 'setup.exe')}>go</button>
    }
    await renderWith(<Opener />)
    fireEvent.click(screen.getByRole('button', { name: 'go' }))
    fireEvent.click(await screen.findByRole('button', { name: 'Open Windows Security' }))
    await waitFor(() => expect(ipc.called('open_windows_security')).toHaveLength(1))
    await waitFor(() => expect([...document.querySelectorAll('.toast.warn')].some((w) => !w.textContent?.includes('reported a threat'))).toBe(true))
  })

  it('a link from the browser that cannot be shown for review says so', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    ipc.handlers.set('browser_pending_pairings', () => [])
    ipc.handlers.set('browser_held_downloads', () => [])
    ipc.handlers.set('open_window', refused)
    await renderWith(<BrowserPrompts />, { prefs: { quickDownloadSites: [] } })
    await waitFor(() => expect(ipc.listeners.get('voltget://browser_review')?.size).toBe(1))
    act(() => ipc.emit('voltget://browser_review', [{ url: 'https://files.example/a.zip', referrer: null, cookie: null, user_agent: null, file_name: null }]))
    await waitFor(() => expect(ipc.called('open_window').length).toBeGreaterThan(0))
    await warned()
  })

  it('a video choice from the browser that cannot be shown says so', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    ipc.handlers.set('browser_pending_pairings', () => [])
    ipc.handlers.set('browser_held_downloads', () => [])
    ipc.handlers.set('open_window', refused)
    await renderWith(<BrowserPrompts />, { prefs: { quickDownloadSites: [] } })
    await waitFor(() => expect(ipc.listeners.get('voltget://browser_confirm_download')?.size).toBe(1))
    act(() => ipc.emit('voltget://browser_confirm_download', { confirm_id: 'c'.repeat(32), items: [], browser: 'Google Chrome', private: false }))
    await waitFor(() => expect(ipc.called('open_window').length).toBeGreaterThan(0))
    await warned()
  })

  it('Download on a copied-link notice that cannot open Add Download says so', async () => {
    ipc.handlers.set('open_window', refused)
    await renderWith(<MainWindow />, { view: view([item({ id: 1, name: 'ubuntu.iso' })]) })
    await screen.findByText('ubuntu.iso')
    await waitFor(() => expect(ipc.listeners.get(EV_CLIPBOARD_CANDIDATE)?.size).toBeGreaterThan(0))
    await act(async () => {
      ipc.emit(EV_CLIPBOARD_CANDIDATE, { links: [{ url: 'https://example.com/ubuntu-24.04.iso', kind: 'direct' }] })
      await Promise.resolve()
      await Promise.resolve()
    })
    const notice = (await screen.findByText(/ubuntu-24\.04\.iso/)).closest('.toast') as HTMLElement
    fireEvent.click(within(notice).getByRole('button', { name: 'Download' }))
    await waitFor(() => expect(ipc.called('open_window').length).toBeGreaterThan(0))
    await warned()
  })

  it('Install in the update dialog that is refused says so', async () => {
    ipc.handlers.set('update_install', refused)
    ipc.handlers.set('update_active_work', () => ({ downloads: 0, torrents: 0, debrid: 0, extractions: 0, scans: 0 }))
    const release = { version: '1.1.0', published: '2026-10-01T12:00:00Z', notes: 'Faster.', size: 1024 }
    const status = {
      state: 'ready',
      configured: true,
      current_version: '1.0.0',
      release,
      received: 1024,
      total: 1024,
      fault: null,
      security: false,
      last_checked_unix: null,
      auto_check: true,
      dismissed: false,
      waiting_for_idle: false,
      just_updated: false,
      manual: false,
      notice: null,
      seq: 1
    }
    await renderWith(<UpdateDialog status={status as never} onClose={() => undefined} />)
    const install = (await screen.findByRole('button', { name: 'Install now' })) as HTMLButtonElement
    await waitFor(() => expect(install.disabled).toBe(false))
    fireEvent.click(install)
    await waitFor(() => expect(ipc.called('update_install').length).toBe(1))
    await warned()
  })

  it('Details in the Inspector that cannot open Properties says so', async () => {
    ipc.handlers.set('open_window', refused)
    await renderWith(<MainWindow />, { view: view([item({ id: 1, name: 'ubuntu.iso', state: 'completed' })]) })
    await screen.findByText('ubuntu.iso')
    fireEvent.keyDown(screen.getByRole('grid'), { key: 'a', ctrlKey: true })
    const region = await screen.findByRole('region', { name: 'Selected download' })
    fireEvent.click(within(region).getByRole('button', { name: /Properties/ }))
    await waitFor(() => expect(ipc.called('open_window').length).toBeGreaterThan(0))
    await warned()
  })
})
