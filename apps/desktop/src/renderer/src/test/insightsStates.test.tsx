// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Insights says what it could not read and can be driven by keyboard
 * (V1 master register GUI-061).
 */
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import { ipc } from './setup'
import { renderWith, view } from './harness'
import { InsightsWindow } from '../windows/InsightsWindow'

afterEach(() => {
  delete window.__VOLTGET_WINDOW__
})

describe('Insights (GUI-061)', () => {
  it('Analytics that cannot be read says so with Retry, and Retry asks again', async () => {
    let n = 0
    ipc.handlers.set('analytics', () => {
      n++
      throw new Error('busy')
    })
    window.__VOLTGET_WINDOW__ = { kind: 'insights', download: null, args: { focus: 'analytics' } }
    await renderWith(<InsightsWindow />, { view: view([]) })
    const alert = await screen.findByRole('alert')
    expect(alert.textContent).toContain('VoltGet couldn’t read this just now.')
    expect(screen.queryByText('Loading…')).toBeNull()
    const before = n
    fireEvent.click(within(alert).getByRole('button', { name: 'Retry' }))
    await waitFor(() => expect(n).toBeGreaterThan(before))
  })

  it('Security that cannot be read says so with Retry, and Retry asks again', async () => {
    let n = 0
    ipc.handlers.set('security_overview', () => {
      n++
      throw new Error('busy')
    })
    window.__VOLTGET_WINDOW__ = { kind: 'insights', download: null, args: { focus: 'security' } }
    await renderWith(<InsightsWindow />, { view: view([]) })
    const alert = await screen.findByRole('alert')
    expect(alert.textContent).toContain('VoltGet couldn’t read this just now.')
    expect(screen.queryByText('Loading…')).toBeNull()
    const before = n
    fireEvent.click(within(alert).getByRole('button', { name: 'Retry' }))
    await waitFor(() => expect(n).toBeGreaterThan(before))
  })

  it('the tabs are one tab stop and move with the arrow keys', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'insights', download: null, args: null }
    await renderWith(<InsightsWindow />, { view: view([]) })
    const tabs = screen.getAllByRole('tab')
    expect(tabs.filter((x) => x.tabIndex === 0)).toHaveLength(1)
    fireEvent.keyDown(tabs[0], { key: 'ArrowRight' })
    await waitFor(() => expect(screen.getAllByRole('tab')[1].getAttribute('aria-selected')).toBe('true'))
    expect(screen.getAllByRole('tab').filter((x) => x.tabIndex === 0)).toHaveLength(1)
  })
})
