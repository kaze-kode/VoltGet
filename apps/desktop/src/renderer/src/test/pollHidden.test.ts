// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Polling stops when the shell hides the window to the tray (GUI-070, W2).
 * The page's own visibility never changes for a window hidden that way, so
 * the shell's word (`voltget://shell_hidden`) is what stops and restarts it.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { act } from '@testing-library/react'
import { ipc } from './setup'
import { EV_SHELL_HIDDEN, pollWhileShown, windowHidden } from '../ui/usePoll'

describe('pollWhileShown and the shell hiding the window (GUI-070)', () => {
  beforeEach(() => vi.useFakeTimers())
  afterEach(() => {
    act(() => ipc.emit(EV_SHELL_HIDDEN, false))
    vi.useRealTimers()
  })

  it('reads at once and every interval while shown; nothing after the shell hid it; at once when it shows it again', async () => {
    const read = vi.fn()
    const stop = pollWhileShown(read, 1000)
    await Promise.resolve()
    expect(read).toHaveBeenCalledTimes(1)
    vi.advanceTimersByTime(2000)
    expect(read).toHaveBeenCalledTimes(3)
    // Hidden to the tray: the page still says it is visible.
    expect(document.hidden).toBe(false)
    act(() => ipc.emit(EV_SHELL_HIDDEN, true))
    expect(windowHidden()).toBe(true)
    vi.advanceTimersByTime(5000)
    expect(read).toHaveBeenCalledTimes(3)
    // Shown again: one read now, then the interval.
    act(() => ipc.emit(EV_SHELL_HIDDEN, false))
    expect(read).toHaveBeenCalledTimes(4)
    vi.advanceTimersByTime(1000)
    expect(read).toHaveBeenCalledTimes(5)
    stop()
    vi.advanceTimersByTime(3000)
    expect(read).toHaveBeenCalledTimes(5)
  })
})
