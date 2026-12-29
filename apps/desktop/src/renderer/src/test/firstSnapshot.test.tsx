// SPDX-License-Identifier: AGPL-3.0-only
/**
 * A first snapshot that fails (V1 master register GUI-029): the list says so
 * with Retry instead of "Loading…" forever, and the store asks again by
 * itself until the Core answers.
 */
import { afterEach, describe, expect, it, vi } from 'vitest'
import { fireEvent, screen, waitFor } from '@testing-library/react'
import { ipc } from './setup'
import { FakeStore, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import { CoreStore } from '../tauri/store'
import { EXPECTED_CONTRACT_VERSION } from '../tauri/contract'

afterEach(() => {
  vi.useRealTimers()
})

describe('the download list before the Core has answered', () => {
  it('a failed first read says so, with Retry, instead of Loading… forever', async () => {
    const store = new FakeStore(view([], { ready: false, error: 'the Core is busy' }))
    const resync = vi.spyOn(store, 'resync')
    await renderWith(<MainWindow />, { store: store as never })
    const alert = await screen.findByRole('alert')
    expect(alert.textContent).toContain('VoltGet couldn’t read the download list.')
    expect(screen.queryByText('Loading…')).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }))
    expect(resync).toHaveBeenCalled()
  })

  it('with the real store: the alert and Retry come within 2 s, and Retry, once the Core answers, shows the list', async () => {
    let answer = false
    ipc.handlers.set('contract_version', () => EXPECTED_CONTRACT_VERSION)
    ipc.handlers.set('get_snapshot', () => {
      if (!answer) throw new Error('the Core is busy')
      return {
        contract_version: EXPECTED_CONTRACT_VERSION,
        downloads: [{ id: 7, url: 'https://e.x/back.iso', file_name: 'back.iso', destination: 'C:\\dl\\back.iso', state: 'completed', total_bytes: 100, downloaded_bytes: 100, speed_bps: 0, eta_seconds: null, created_at_unix: 1, error: null, queue_id: 1, waiting: null, category: 'other', priority: 'normal' }],
        interfaces: [],
        settings: { global_limit_bps: null, global_upload_limit_bps: null, acceleration: 'automatic', metered_networks: 'ask', download_dir: null, category_folders: false, max_connections_per_download: null, proxy: null },
        aggregate_speed_bps: 0,
        queues: [{ id: 1, name: 'Main', max_active: 3, limit_bps: null, running: true, order: [] }],
        schedule: [],
        categories: [],
        default_download_dir: 'C:\\dl'
      }
    })
    const store = new CoreStore()
    const started = Date.now()
    await renderWith(<MainWindow />, { store })
    void store.start({ progress: false })
    const alert = await screen.findByRole('alert', {}, { timeout: 2000 })
    expect(Date.now() - started).toBeLessThan(2000)
    expect(alert.textContent).toContain('VoltGet couldn’t read the download list.')
    expect(store.getSnapshot().ready).toBe(false)
    answer = true
    // Retry asks the real store at once; its own back-off asking again later
    // is not what is tested here.
    const resync = vi.spyOn(store, 'resync')
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }))
    expect(resync).toHaveBeenCalledTimes(1)
    expect(await screen.findByText('back.iso')).toBeTruthy()
    await waitFor(() => expect(store.getSnapshot().ready).toBe(true))
    expect(store.getSnapshot().error).toBeNull()
    expect(screen.queryByText('VoltGet couldn’t read the download list.')).toBeNull()
    store.dispose()
  })

  it('the store asks again by itself, waiting longer each time, until it gets the list', async () => {
    vi.useFakeTimers()
    let n = 0
    ipc.handlers.set('get_snapshot', () => {
      n++
      if (n < 3) throw new Error('busy')
      return { downloads: [], queues: [], categories: [], settings: {}, default_dir: 'C:\\dl' }
    })
    const store = new CoreStore()
    await store.resync()
    expect(n).toBe(1)
    expect(store.getSnapshot().ready).toBe(false)
    expect(store.getSnapshot().error).toBe('busy')
    await vi.advanceTimersByTimeAsync(999)
    expect(n).toBe(1)
    await vi.advanceTimersByTimeAsync(1)
    expect(n).toBe(2)
    // Then 2 s.
    await vi.advanceTimersByTimeAsync(1999)
    expect(n).toBe(2)
    await vi.advanceTimersByTimeAsync(1)
    expect(n).toBe(3)
    // Answered: no more asking.
    await vi.advanceTimersByTimeAsync(60_000)
    expect(n).toBe(3)
    store.dispose()
  })
})
