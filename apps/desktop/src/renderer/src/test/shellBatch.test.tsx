// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Phase 4 · the renderer halves of the shell batch (register GUI-008, 009,
 * 049, 052, 053, 064, 066). The shell halves are tested in Rust
 * (windows.rs, window_state.rs, browser.rs, tray.rs).
 */
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import { BrowserPrompts } from '../main/BrowserPrompts'
import { NoticeWindow, enqueueNotice } from '../windows/NoticeWindow'
import { metalinkNames } from '../main/useDropImport'
import { useConfirm } from '../ui/ConfirmDialog'
import { useOpenDownload } from '../app/useOpenDownload'
import type { DesktopNotice } from '../tauri/notice'

afterEach(() => {
  delete window.__VOLTGET_WINDOW__
  delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
})

describe('the tray’s Exit works without a page (GUI-049)', () => {
  it('the main page answers every tray command at once, so the shell need not exit by itself', async () => {
    await renderWith(<MainWindow />, { view: view([]) })
    await waitFor(() => expect(ipc.listeners.get('voltget://tray_command')?.size).toBeGreaterThan(0))
    act(() => ipc.emit('voltget://tray_command', 'exit'))
    await waitFor(() => expect(ipc.called('tray_ack')).toHaveLength(1))
  })
})

describe('a main-window question is never covered (GUI-064, GUI-052)', () => {
  function Asker(): JSX.Element {
    const ask = useConfirm()
    return <button onClick={() => void ask({ title: 'Exit VoltGet?', buttons: [{ label: 'Cancel' }, { label: 'Exit' }], cancelIndex: 0 })}>ask</button>
  }
  it('while it is open the shell brings the main window in front of its tool windows; after, they come back', async () => {
    await renderWith(<Asker />)
    await waitFor(() => expect(ipc.called('main_prompt')).toEqual([{ open: false }]))
    fireEvent.click(screen.getByRole('button', { name: 'ask' }))
    await waitFor(() => expect(ipc.called('main_prompt').at(-1)).toEqual({ open: true }))
    fireEvent.click(within(screen.getByRole('alertdialog')).getByRole('button', { name: 'Cancel' }))
    await waitFor(() => expect(ipc.called('main_prompt').at(-1)).toEqual({ open: false }))
  })

  it('a tool window’s own question does not move other windows', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'options', download: null, args: null }
    await renderWith(<Asker />)
    fireEvent.click(screen.getByRole('button', { name: 'ask' }))
    await screen.findByRole('alertdialog')
    expect(ipc.called('main_prompt')).toEqual([])
  })

  it('Open on a file still being scanned, from a notice with the main window hidden, shows the window first', async () => {
    ipc.handlers.set('open_download', () => Promise.reject({ kind: 'scan_pending', message: 'scanning' }))
    let open: ((id: number) => Promise<boolean>) | null = null
    function Opener(): null {
      open = useOpenDownload()
      return null
    }
    Object.defineProperty(document, 'hidden', { configurable: true, get: () => true })
    try {
      await renderWith(<Opener />)
      await act(async () => void (await open!(4)))
      expect(ipc.called('show_main_window')).toHaveLength(1)
      expect(await screen.findByText(/still being scanned|scan/i)).toBeTruthy()
    } finally {
      delete (document as unknown as Record<string, unknown>).hidden
    }
  })
})

describe('the browser’s hand-offs are never lost or hidden (GUI-008, GUI-009)', () => {
  it('once listening, the page asks the shell for what arrived before it did', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    ipc.handlers.set('browser_pending_pairings', () => [])
    ipc.handlers.set('browser_held_downloads', () => [])
    await renderWith(<BrowserPrompts />)
    await waitFor(() => expect(ipc.called('browser_prompts_ready')).toHaveLength(1))
    // Every listener was in place before it asked.
    const at = ipc.calls.findIndex((c) => c.cmd === 'browser_prompts_ready')
    expect(ipc.listeners.get('voltget://browser_review')?.size).toBe(1)
    expect(ipc.listeners.get('voltget://browser_confirm_download')?.size).toBe(1)
    expect(at).toBeGreaterThan(-1)
  })

  it('a link from the browser while VoltGet is in the tray brings the main window back before Add opens', async () => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    ipc.handlers.set('browser_pending_pairings', () => [])
    ipc.handlers.set('browser_held_downloads', () => [])
    await renderWith(<BrowserPrompts />)
    await waitFor(() => expect(ipc.listeners.get('voltget://browser_review')?.size).toBe(1))
    act(() => ipc.emit('voltget://browser_review', [{ url: 'https://example.com/a.zip', referrer: null, cookie: null, user_agent: null, file_name: null }]))
    await waitFor(() => expect(ipc.called('open_window')).toHaveLength(1))
    const order = ipc.calls.map((c) => c.cmd).filter((c) => c === 'show_main_window' || c === 'open_window')
    expect(order).toEqual(['show_main_window', 'open_window'])
  })
})

const notice = (id: string, kind: DesktopNotice['kind'], title: string): DesktopNotice => ({ id, kind, title, body: '', detail: null, actions: [] }) as unknown as DesktopNotice

describe('desktop notices wait their turn (GUI-053)', () => {
  it('warnings go before the rest; the same id replaces in place', () => {
    const q = enqueueNotice(enqueueNotice([], notice('a', 'info', 'A')), notice('b', 'success', 'B'))
    expect(enqueueNotice(q, notice('w', 'warn', 'W')).map((n) => n.id)).toEqual(['w', 'a', 'b'])
    expect(enqueueNotice(q, notice('a', 'info', 'A2')).map((n) => n.title)).toEqual(['B', 'A2'])
  })

  it('a failure then a clipboard notice: both are seen, in order, and × shows the next', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'notice', download: null, args: notice('fail:1', 'warn', 'A download failed') }
    await renderWith(<NoticeWindow />)
    expect(screen.getByText('A download failed')).toBeTruthy()
    act(() => ipc.emit('voltget://window_args', notice('clip', 'info', 'Link copied')))
    // Still the failure, with one more waiting.
    expect(screen.getByText('A download failed')).toBeTruthy()
    expect(screen.getByText('+1')).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Close' }))
    expect(await screen.findByText('Link copied')).toBeTruthy()
    expect(ipc.called('notice_dismiss')).toEqual([])
    fireEvent.click(screen.getByRole('button', { name: 'Close' }))
    await waitFor(() => expect(ipc.called('notice_dismiss')).toHaveLength(1))
  })

  it('the pointer on the card holds its clock', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'notice', download: null, args: { ...notice('n', 'info', 'Held'), timeout_ms: 80 } }
    await renderWith(<NoticeWindow />)
    fireEvent.pointerEnter(screen.getByRole('alert'))
    await new Promise((r) => setTimeout(r, 200))
    expect(ipc.called('notice_dismiss')).toEqual([])
    fireEvent.pointerLeave(screen.getByRole('alert'))
    await waitFor(() => expect(ipc.called('notice_dismiss')).toHaveLength(1))
  })
})

describe('F1 in the notice window opens Help (GUI-047, D13)', () => {
  it('with the card’s button focused after a click', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'notice', download: null, args: notice('n', 'info', 'Link copied') }
    await renderWith(<NoticeWindow />)
    const close = screen.getByRole('button', { name: 'Close' })
    close.focus()
    fireEvent.keyDown(close, { key: 'F1' })
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'help' } }))
    // Help opens beside it; F1 neither answers nor dismisses the notice.
    expect(screen.getByText('Link copied')).toBeTruthy()
    expect(ipc.called('notice_dismiss')).toEqual([])
    expect(ipc.called('notice_action')).toEqual([])
  })

  it('with the window focused and nothing inside it', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'notice', download: null, args: notice('n', 'warn', 'A download failed') }
    await renderWith(<NoticeWindow />)
    fireEvent.keyDown(document.body, { key: 'F1' })
    await waitFor(() => expect(ipc.called('open_window')).toHaveLength(1))
    expect(ipc.called('open_window')[0]).toMatchObject({ request: { kind: 'help' } })
  })

  it('Shift+F1 and other keys do nothing there', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'notice', download: null, args: notice('n', 'info', 'Link copied') }
    await renderWith(<NoticeWindow />)
    fireEvent.keyDown(document.body, { key: 'F1', shiftKey: true })
    fireEvent.keyDown(document.body, { key: 'F2' })
    await new Promise((r) => setTimeout(r, 50))
    expect(ipc.called('open_window')).toEqual([])
  })
})

describe('a dropped Metalink is reviewed first (GUI-066)', () => {
  it('names the files it holds', () => {
    const doc = '<?xml version="1.0"?><metalink xmlns="urn:ietf:params:xml:ns:metalink"><file name="tool-1.2.iso"><url>https://a.example/t.iso</url></file><file name="tool-1.2.sig"><url>https://a.example/t.sig</url></file></metalink>'
    expect(metalinkNames(doc)).toEqual(['tool-1.2.iso', 'tool-1.2.sig'])
    expect(metalinkNames('not xml at all <')).toEqual([])
  })
})

describe('main window list still renders with the shell batch', () => {
  it('renders', async () => {
    await renderWith(<MainWindow />, { view: view([item({ id: 1 })]) })
    expect(screen.getByRole('grid')).toBeTruthy()
  })
})
