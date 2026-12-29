// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Retrying failures that may pass: a waiting row says it is waiting (not
 * failed), when it tries again, and why; Retry Now reaches the Core; the
 * policy is set from Options.
 */
import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import { OptionsWindow } from '../windows/OptionsWindow'
import { presentation, statusOf } from '../model/status'
import { enabled } from '../model/commands'
import type { CoreSettings } from '../tauri/contract'

const at = Date.UTC(2026, 8, 24, 14, 32)
const waiting = item({
  id: 7,
  name: 'flaky.iso',
  state: 'queued',
  waiting: 'retrying',
  retry: { attempt: 2, next_at_unix_ms: at },
  error: { kind: 'rejected', message: 'HTTP 503 — probe', retryable: true }
})
const offline = item({ id: 8, name: 'later.iso', state: 'queued', waiting: 'offline', retry: { attempt: 1, next_at_unix_ms: null } })

describe('retry', () => {
  it('a download waiting to try again is waiting, not failed, and offers Retry Now', () => {
    expect(statusOf(waiting)).toBe('retryWait')
    expect(statusOf(offline)).toBe('offline')
    expect(presentation(waiting).bucket).toBe('queued')
    expect(enabled('retryNow', [waiting], [waiting])).toBe(true)
    expect(enabled('retryNow', [offline], [offline])).toBe(true)
    expect(enabled('retryNow', [item({ id: 9, state: 'downloading' })], [])).toBe(false)
  })

  it('the row says when, and Retry Now asks the Core', async () => {
    await renderWith(<MainWindow />, { view: view([waiting, offline]) })
    const row = within(screen.getByRole('grid')).getByText('flaky.iso').closest('[role="row"]') as HTMLElement
    expect(within(row).getByText('Waiting to retry')).toBeTruthy()
    expect(within(screen.getByRole('grid')).getByText('Waiting for network')).toBeTruthy()
    fireEvent.mouseDown(row, { button: 0 })
    fireEvent.contextMenu(row)
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Retry Now' }))
    await waitFor(() => expect(ipc.called('retry_now')).toEqual([{ id: 7 }]))
  })

  it('Options sets the policy the Core keeps', async () => {
    const settings = {
      global_limit_bps: null,
      acceleration: 'automatic',
      metered_networks: 'ask',
      download_dir: null,
      category_folders: false,
      max_connections_per_download: null,
      proxy: null,
      retry: { enabled: true, max_attempts: 10, indefinite: false }
    } as CoreSettings
    window.__VOLTGET_WINDOW__ = { kind: 'options', download: null, args: { focus: 'connections' } }
    await renderWith(<OptionsWindow />, { view: view([], { settings }) })
    const attempts = screen.getByLabelText('Attempts') as HTMLSelectElement
    expect(attempts.value).toBe('10')
    fireEvent.change(attempts, { target: { value: 'indefinite' } })
    await waitFor(() => expect(ipc.called('set_retry_policy')).toEqual([{ policy: { enabled: true, max_attempts: 10, indefinite: true } }]))
    fireEvent.click(screen.getByRole('checkbox', { name: 'Retry failed downloads automatically' }))
    // The second change builds on the first, not on a snapshot that has not
    // caught up: both stay (GUI-076).
    await waitFor(() => expect(ipc.called('set_retry_policy').at(-1)).toEqual({ policy: { enabled: false, max_attempts: 10, indefinite: true } }))
  })
})
