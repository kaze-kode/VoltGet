// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Errors that can be read and are never swallowed (V1 master register
 * GUI-038, GUI-039).
 */
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { ipc } from './setup'
import { renderWith, view } from './harness'
import { useToast } from '../ui/Toasts'
import { NetworkWindow } from '../windows/NetworkWindow'

afterEach(() => {
  vi.useRealTimers()
})

function Pusher({ kind }: { kind: 'ok' | 'warn' }): JSX.Element {
  const toast = useToast()
  return <button onClick={() => toast('It did not work.', kind, undefined, 'engine said: refused (code 7)')}>push</button>
}

describe('error toasts (GUI-038)', () => {
  it('stay 8 s, wait while pointed at, and give their reason by keyboard', async () => {
    vi.useFakeTimers()
    await renderWith(<Pusher kind="warn" />)
    fireEvent.click(screen.getByRole('button', { name: 'push' }))
    const toast = screen.getByText('It did not work.').closest('.toast') as HTMLElement
    // The reason is a disclosure inside it, not only a tooltip.
    const details = within(toast).getByText('Details')
    expect(details.tagName).toBe('SUMMARY')
    expect(toast.textContent).toContain('engine said: refused (code 7)')
    await act(async () => vi.advanceTimersByTimeAsync(5000))
    expect(screen.queryByText('It did not work.')).toBeTruthy()
    // Pointed at: it waits however long.
    fireEvent.mouseEnter(toast)
    await act(async () => vi.advanceTimersByTimeAsync(30_000))
    expect(screen.queryByText('It did not work.')).toBeTruthy()
    // Left: a full 8 s again, then gone.
    fireEvent.mouseLeave(toast)
    await act(async () => vi.advanceTimersByTimeAsync(7_900))
    expect(screen.queryByText('It did not work.')).toBeTruthy()
    await act(async () => vi.advanceTimersByTimeAsync(200))
    expect(screen.queryByText('It did not work.')).toBeNull()
  })

  it('wait while their Details have keyboard focus, then a full 8 s once it leaves', async () => {
    vi.useFakeTimers()
    await renderWith(<Pusher kind="warn" />)
    fireEvent.click(screen.getByRole('button', { name: 'push' }))
    const toast = screen.getByText('It did not work.').closest('.toast') as HTMLElement
    const summary = within(toast).getByText('Details')
    act(() => summary.focus())
    expect(document.activeElement).toBe(summary)
    // Focused: it waits however long.
    await act(async () => vi.advanceTimersByTimeAsync(30_000))
    expect(screen.queryByText('It did not work.')).toBeTruthy()
    // Focus leaves: a full 8 s again, then gone.
    act(() => summary.blur())
    await act(async () => vi.advanceTimersByTimeAsync(7_900))
    expect(screen.queryByText('It did not work.')).toBeTruthy()
    await act(async () => vi.advanceTimersByTimeAsync(200))
    expect(screen.queryByText('It did not work.')).toBeNull()
  })

  it('a success toast still goes quickly', async () => {
    vi.useFakeTimers()
    await renderWith(<Pusher kind="ok" />)
    fireEvent.click(screen.getByRole('button', { name: 'push' }))
    await act(async () => vi.advanceTimersByTimeAsync(3000))
    expect(screen.queryByText('It did not work.')).toBeNull()
  })
})

describe('no silent failures (GUI-039)', () => {
  it('Network Inspector: a Refresh that cannot read the adapters says so', async () => {
    ipc.handlers.set('list_interfaces', () => {
      throw { kind: 'engine', message: 'adapters unavailable' }
    })
    await renderWith(<NetworkWindow />, { view: view([]) })
    await waitFor(() => expect(document.querySelector('.toast.warn')).toBeTruthy())
  })
})
