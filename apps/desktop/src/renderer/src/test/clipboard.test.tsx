// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The Clipboard Monitor, as the user meets it.
 *
 * The parsing is tested where it lives — `voltget-clipboard` decides what
 * counts as a link, from any text, on any platform. These tests are about the
 * half that only exists here: that a candidate becomes one small notice and
 * nothing else, that ignoring it does nothing, that Download opens the right
 * window pre-filled, that VoltGet's own copies do not come back as offers,
 * and that the notice never brings VoltGet forward.
 */

import { describe, expect, it, vi } from 'vitest'
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
// The clipboard monitor is on Options › Browser & Clipboard (audit §19.3).
import { ClipboardSection as GeneralPanel } from '../windows/OptionsPanels'
import { copyText, EV_CLIPBOARD_CANDIDATE, type ClipboardCandidate, type ClipboardKind } from '../tauri/clipboard'
import { linkLabel, shorten } from '../main/useClipboardPrompt'

const link = (url: string, kind: ClipboardKind = 'direct'): ClipboardCandidate['links'][number] => ({ url, kind })
const MAGNET = `magnet:?xt=urn:btih:${'a'.repeat(40)}&dn=Sintel.2010.mkv`

/** The main window, with the clipboard listener registered. */
async function main(): Promise<void> {
  await renderWith(<MainWindow />, { view: view([item({ id: 1, name: 'ubuntu.iso' })]) })
  await screen.findByText('ubuntu.iso')
  await waitFor(() => expect(ipc.listeners.get(EV_CLIPBOARD_CANDIDATE)?.size).toBeGreaterThan(0))
}

/**
 * Deliver a candidate and let it land. The prompt asks the window whether it
 * is on screen before it chooses a surface, so a copy settles a promise
 * before anything appears.
 */
const copied = async (...links: ClipboardCandidate['links']): Promise<void> => {
  await act(async () => {
    ipc.emit(EV_CLIPBOARD_CANDIDATE, { links })
    await Promise.resolve()
    await Promise.resolve()
  })
}

const toasts = (): HTMLElement[] => [...document.querySelectorAll('.toast')] as HTMLElement[]
const toast = (): HTMLElement => {
  const [one, ...rest] = toasts()
  expect(rest, 'one copy is one notice').toHaveLength(0)
  return one
}
const press = (label: string): void => {
  fireEvent.click(within(toast()).getByRole('button', { name: label }))
}
const opened = (): Record<string, unknown> | undefined => ipc.called('open_window').at(-1)?.request as Record<string, unknown> | undefined

describe('a copied link is offered, never taken', () => {
  it('an http link becomes one notice naming the file, and nothing else happens', async () => {
    await main()
    await copied(link('http://example.com/setup.exe'))
    expect(await screen.findByText(/setup\.exe/)).toBeTruthy()
    // Nothing was created, nothing was opened, and VoltGet did not come
    // forward: the whole of the response so far is a notice in the corner.
    expect(ipc.called('create_download')).toHaveLength(0)
    expect(ipc.called('open_window')).toHaveLength(0)
    expect(ipc.called('show_main_window')).toHaveLength(0)
  })

  it('Download opens Add Download with the link already in it', async () => {
    await main()
    await copied(link('https://example.com/ubuntu-24.04.iso'))
    await screen.findByText(/ubuntu-24\.04\.iso/)
    press('Download')
    await waitFor(() => expect(opened()).toMatchObject({ kind: 'add', args: { url: 'https://example.com/ubuntu-24.04.iso' } }))
    // Opening the window is not creating a download; the user still has to
    // press Download there.
    expect(ipc.called('create_download')).toHaveLength(0)
  })

  it('a magnet goes to Add Torrent, not to Add Download', async () => {
    await main()
    await copied(link(MAGNET, 'magnet'))
    expect(await screen.findByText(/Sintel\.2010\.mkv/)).toBeTruthy()
    press('Download')
    await waitFor(() => expect(opened()).toMatchObject({ kind: 'torrent', args: { magnet: MAGNET } }))
  })

  it('several links go to Batch Download, all of them — the first is never chosen for the user', async () => {
    await main()
    await copied(link('https://example.com/a.zip'), link('https://example.com/b.zip'), link('https://example.com/c.zip'))
    expect(await screen.findByText('3 links copied')).toBeTruthy()
    press('Download')
    await waitFor(() =>
      expect(opened()).toMatchObject({ kind: 'batch', args: { text: 'https://example.com/a.zip\nhttps://example.com/b.zip\nhttps://example.com/c.zip' } })
    )
  })

  it('Dismiss closes the notice and does nothing else', async () => {
    await main()
    await copied(link('https://example.com/a.zip'))
    await screen.findByText(/a\.zip/)
    press('Dismiss')
    await waitFor(() => expect(toasts()).toHaveLength(0))
    expect(ipc.called('open_window')).toHaveLength(0)
    expect(ipc.called('create_download')).toHaveLength(0)
  })

  it('ignoring it is an answer: the notice goes by itself and leaves nothing behind', async () => {
    // Real time still advances, so rendering and the listener's own
    // promises settle; only the toast's clock is ours to move.
    vi.useFakeTimers({ shouldAdvanceTime: true })
    try {
      await main()
      await copied(link('https://example.com/a.zip'))
      expect(toasts()).toHaveLength(1)
      act(() => void vi.advanceTimersByTime(11_000))
      expect(toasts()).toHaveLength(0)
      expect(ipc.called('open_window')).toHaveLength(0)
      expect(ipc.called('create_download')).toHaveLength(0)
    } finally {
      vi.useRealTimers()
    }
  })

  it('an empty candidate is not a notice', async () => {
    await main()
    await copied()
    expect(toasts()).toHaveLength(0)
  })
})

describe('repeats', () => {
  it('Windows repeating one copy, or a second link arriving, leaves one notice — not a pile', async () => {
    await main()
    await copied(link('https://example.com/a.zip'))
    await copied(link('https://example.com/a.zip'))
    await copied(link('https://example.com/a.zip'))
    expect(toasts()).toHaveLength(1)

    await copied(link('https://example.com/b.zip'))
    const only = toast()
    expect(only.textContent).toContain('b.zip')
    expect(only.textContent).not.toContain('a.zip')
  })

  it('the same link copied again later is offered again', async () => {
    await main()
    await copied(link('https://example.com/a.zip'))
    press('Dismiss')
    await waitFor(() => expect(toasts()).toHaveLength(0))

    await copied(link('https://example.com/a.zip'))
    expect(await screen.findByText(/a\.zip/)).toBeTruthy()
  })
})

describe("VoltGet's own copies", () => {
  it('tell the monitor first, with the exact text, then write it', async () => {
    const order: string[] = []
    ipc.handlers.set('clipboard_self_copy', () => {
      order.push('told')
      return null
    })
    vi.mocked(navigator.clipboard.writeText).mockImplementation(async () => void order.push('wrote'))

    await copyText('https://example.com/a.zip')

    expect(ipc.called('clipboard_self_copy')).toEqual([{ text: 'https://example.com/a.zip' }])
    expect(navigator.clipboard.writeText).toHaveBeenCalledWith('https://example.com/a.zip')
    // Order matters: the clipboard change is posted as the write happens, so
    // a suppression registered afterwards loses to its own notification.
    expect(order).toEqual(['told', 'wrote'])
  })

  it('still copy when the shell cannot be told', async () => {
    ipc.handlers.set('clipboard_self_copy', () => {
      throw new Error('no such command')
    })
    await expect(copyText('C:\\Downloads\\a.zip')).resolves.toBeUndefined()
    expect(navigator.clipboard.writeText).toHaveBeenCalledWith('C:\\Downloads\\a.zip')
  })

  it('Copy URL and Copy File Path both go through it', async () => {
    await main()
    fireEvent.contextMenu(within(screen.getByRole('grid')).getByText('ubuntu.iso'))
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Copy URL' }))
    await waitFor(() => expect(ipc.called('clipboard_self_copy')).toHaveLength(1))
    expect(ipc.called('clipboard_self_copy')[0]).toEqual({ text: 'https://example.com/file-1.zip' })

    fireEvent.contextMenu(within(screen.getByRole('grid')).getByText('ubuntu.iso'))
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Copy File Path' }))
    await waitFor(() => expect(ipc.called('clipboard_self_copy')).toHaveLength(2))
  })
})

describe('what the notice shows', () => {
  it('names the file, keeps the whole link in the tooltip, and carries nothing else', async () => {
    await main()
    const url = 'https://files.example.com/downloads/2024/quarterly-report-final-v2.pdf?token=abc'
    await copied(link(url))
    const box = toast()
    expect(box.textContent).toContain('quarterly-report-final-v2.pdf')
    // The link itself is available to check, and the text it was copied
    // from — which may have been a password manager's export — is not here.
    expect(box.getAttribute('title')).toBe(url)
  })

  it('a long name loses its middle, not its extension', () => {
    const long = `${'a'.repeat(120)}.iso`
    const label = linkLabel({ url: `https://example.com/${long}`, kind: 'direct' })
    expect(label.length).toBeLessThanOrEqual(44)
    expect(label.endsWith('.iso')).toBe(true)
    expect(label).toContain('\u2026')
    expect(shorten('short.zip')).toBe('short.zip')
  })

  it('a percent-encoded name is shown decoded', () => {
    expect(linkLabel({ url: 'https://example.com/My%20Report%20(2024).pdf', kind: 'direct' })).toBe('My Report (2024).pdf')
  })

  it('but not when decoding would hide what the name really is', () => {
    // %E2%80%AE is a right-to-left override: decoded, "exe.txt" can be made
    // to read as "txt.exe". The raw form is shown instead.
    const label = linkLabel({ url: 'https://example.com/invoice%E2%80%AEfdp.exe', kind: 'direct' })
    expect(label).toContain('%E2%80%AE')
    expect(label).not.toContain('\u202e')
  })

  it('a link with no file name falls back to the host', () => {
    expect(linkLabel({ url: 'https://downloads.example.com/', kind: 'direct' })).toBe('downloads.example.com')
  })

  it('in Arabic, the link is isolated so the line cannot reorder it', async () => {
    await renderWith(<MainWindow />, { view: view([]), locale: 'ar' })
    await waitFor(() => expect(ipc.listeners.get(EV_CLIPBOARD_CANDIDATE)?.size).toBeGreaterThan(0))
    await copied(link('https://example.com/ubuntu.iso'))
    const text = toast().textContent ?? ''
    // The Latin run is wrapped in an isolate, and the Arabic around it is
    // the translation, not an English fallback.
    expect(text).toContain('\u2066ubuntu.iso\u2069')
    expect(text).not.toContain('Link copied')
    expect(text).toMatch(/[\u0600-\u06ff]/)
  })

  it('a magnet with no name still says what it is', () => {
    const label = linkLabel({ url: `magnet:?xt=urn:btih:${'b'.repeat(40)}`, kind: 'magnet' })
    expect(label).toContain('magnet:')
  })
})

describe('the setting', () => {
  it('is in Options › Browser & Clipboard, on by default, and each change is stored', async () => {
    await renderWith(<GeneralPanel />)
    const box = screen.getByRole('checkbox', { name: /Monitor clipboard for download links/ }) as HTMLInputElement
    expect(box.checked).toBe(true)

    fireEvent.click(box)
    await waitFor(() => expect(ipc.called('ui_prefs_set')).toHaveLength(1))
    expect(ipc.called('ui_prefs_set')[0]).toEqual({ patch: { clipboardMonitor: false } })
    expect(box.checked).toBe(false)

    fireEvent.click(box)
    await waitFor(() => expect(ipc.called('ui_prefs_set')).toHaveLength(2))
    expect(ipc.called('ui_prefs_set')[1]).toEqual({ patch: { clipboardMonitor: true } })
  })

  it('reads as off when it was turned off', async () => {
    await renderWith(<GeneralPanel />, { prefs: { clipboardMonitor: false } })
    expect((screen.getByRole('checkbox', { name: /Monitor clipboard for download links/ }) as HTMLInputElement).checked).toBe(false)
  })
})
