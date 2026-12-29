// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The toast provider owns one timer per auto-dismissing notice. Those timers
 * belong to the provider's lifetime: once it unmounts, none may fire, or a
 * dismiss lands on a torn-down tree (under the full suite, after jsdom is
 * gone, as "window is not defined").
 */

import { afterEach, describe, expect, it, vi } from 'vitest'
import { act, render, screen } from '@testing-library/react'
import { ToastProvider, useToastSpec, type ToastSpec } from '../ui/Toasts'

function Shows({ spec }: { spec: ToastSpec }): JSX.Element {
  const show = useToastSpec()
  return <button onClick={() => show(spec)}>show</button>
}

afterEach(() => {
  vi.useRealTimers()
})

describe('ToastProvider timers', () => {
  it('a toast with a duration dismisses itself while mounted', () => {
    vi.useFakeTimers()
    render(
      <ToastProvider>
        <Shows spec={{ text: 'Saved', duration: 1000 }} />
      </ToastProvider>
    )
    act(() => screen.getByText('show').click())
    expect(screen.getByText('Saved')).toBeTruthy()
    act(() => void vi.advanceTimersByTime(1001))
    expect(screen.queryByText('Saved')).toBeNull()
  })

  it('unmounting clears pending dismiss timers, so nothing fires afterwards', () => {
    vi.useFakeTimers()
    const errors = vi.spyOn(console, 'error').mockImplementation(() => undefined)
    const { unmount } = render(
      <ToastProvider>
        <Shows spec={{ text: 'Saved', duration: 1000 }} />
      </ToastProvider>
    )
    act(() => screen.getByText('show').click())
    act(() => screen.getByText('show').click())
    expect(vi.getTimerCount()).toBe(2)

    unmount()
    expect(vi.getTimerCount()).toBe(0)
    expect(() => vi.advanceTimersByTime(5000)).not.toThrow()
    expect(errors).not.toHaveBeenCalled()
  })
})
