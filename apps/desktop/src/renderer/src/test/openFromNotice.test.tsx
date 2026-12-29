// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Open from a desktop notice on a file still being scanned, with the main
 * window hidden to the tray (GUI-052.1, W2). Hidden that way, the page still
 * says it is visible (WebView2 is not told; measured in the real app), so
 * the shell's word (`voltget://shell_hidden`) is what makes Open bring the
 * main window back with the message. One test in its own file: the shell's
 * word is followed once per page, as in the app (the test setup clears
 * listeners between tests).
 */
import { describe, expect, it } from 'vitest'
import { act, screen, waitFor } from '@testing-library/react'
import { ipc } from './setup'
import { renderWith } from './harness'
import { useOpenDownload } from '../app/useOpenDownload'
import { EV_SHELL_HIDDEN } from '../ui/usePoll'

describe('Open on a file still being scanned (GUI-052.1)', () => {
  it('on screen: says so where it is and moves no window; hidden to the tray (the page still saying visible): shows the main window first, with the message', async () => {
    ipc.handlers.set('open_download', () => Promise.reject({ kind: 'scan_pending', message: 'scanning' }))
    let open: ((id: number) => Promise<boolean>) | null = null
    function Opener(): null {
      open = useOpenDownload()
      return null
    }
    await renderWith(<Opener />)
    await waitFor(() => expect(ipc.listeners.get(EV_SHELL_HIDDEN)?.size ?? 0).toBeGreaterThan(0))

    // Shown: the line, and no window moved.
    act(() => ipc.emit(EV_SHELL_HIDDEN, false))
    await act(async () => void (await open!(5)))
    expect(ipc.called('show_main_window')).toEqual([])
    expect(await screen.findByText(/still being scanned|scan/i)).toBeTruthy()

    // Hidden to the tray by the shell; the page itself still says visible.
    act(() => ipc.emit(EV_SHELL_HIDDEN, true))
    expect(document.hidden).toBe(false)
    await act(async () => void (await open!(4)))
    expect(ipc.called('show_main_window')).toHaveLength(1)
    act(() => ipc.emit(EV_SHELL_HIDDEN, false))
  })
})
