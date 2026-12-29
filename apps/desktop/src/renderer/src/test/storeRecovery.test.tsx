// SPDX-License-Identifier: AGPL-3.0-only
/**
 * A job store the Core had to recover is said once, in the user's words, and
 * a normal start says nothing.
 */
import { describe, expect, it } from 'vitest'
import { screen, waitFor } from '@testing-library/react'
import { ipc } from './setup'
import { renderWith } from './harness'
import { MainWindow } from '../main/MainWindow'
import type { StoreRecovery } from '../tauri/contract'

const recovery = (r: Partial<StoreRecovery>): StoreRecovery => ({
  unreadable_store: false,
  newer_contract: null,
  unreadable_downloads: 0,
  backup: 'C:\state\voltget-jobs.json.recovered-1.bak',
  notes: ['download 3: `state` could not be read; it was reset'],
  ...r
})

describe('store recovery notice', () => {
  it('names downloads set aside, and not the diagnostic notes', async () => {
    ipc.handlers.set('store_recovery', () => recovery({ unreadable_downloads: 2 }))
    await renderWith(<MainWindow />)
    await waitFor(() => expect(screen.getByText(/could not be read and were set aside: 2/)).toBeTruthy())
    expect(screen.queryByText(/`state`/)).toBeNull()
  })

  it('says when the whole list could not be read', async () => {
    ipc.handlers.set('store_recovery', () => recovery({ unreadable_store: true }))
    await renderWith(<MainWindow />)
    await waitFor(() => expect(screen.getByText(/started with an empty list/)).toBeTruthy())
  })

  it('says nothing on a normal start', async () => {
    await renderWith(<MainWindow />)
    await waitFor(() => expect(ipc.called('store_recovery').length).toBe(1))
    expect(screen.queryByText(/A copy of the original/)).toBeNull()
  })
})
