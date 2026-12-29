// SPDX-License-Identifier: AGPL-3.0-only
/**
 * A live stream's capture (MP3 Phase J): while it runs it shows what it has
 * kept and never a percentage or a time left; Stop and Keep is offered only
 * then, and asks the Core to finish with what was kept; afterwards
 * Properties says what was kept, what was missed and why it ended.
 */
import { describe, expect, it } from 'vitest'
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { ProgressWindow } from '../windows/ProgressWindow'
import { PropertiesWindow } from '../windows/PropertiesWindow'
import { MainWindow } from '../main/MainWindow'
import { committedFraction } from '../model/progress'
import { CoreStore } from '../tauri/store'
import { EXPECTED_CONTRACT_VERSION, type CoreCaptureSummary, type CoreSnapshot } from '../tauri/contract'

const MIB = 1024 * 1024

const capture = (p: Partial<CoreCaptureSummary> = {}): CoreCaptureSummary => ({ captured_secs: 65, segments: 13, ...p })

const live = (p = {}) =>
  item({
    id: 1,
    name: 'channel.ts',
    protocol: 'media',
    url: 'https://live.example.com/channel/index.m3u8',
    state: 'downloading',
    total: null,
    done: 12 * MIB,
    speed: MIB,
    eta: null,
    capture: capture(),
    ...p
  })

async function progressWindow(d: ReturnType<typeof item>) {
  window.__VOLTGET_WINDOW__ = { kind: 'progress', download: d.id, args: null }
  const r = await renderWith(<ProgressWindow />, { view: view([d]) })
  await screen.findByText(d.name)
  return r
}

describe('a live capture while it runs', () => {
  it('shows what it has kept, no percentage and no time left', async () => {
    const d = live()
    expect(committedFraction(d)).toBeNull()
    const { container } = await progressWindow(d)
    expect(container.querySelector('.pw-pct')!.textContent).toBe('—')
    // Numbers are isolated for right-to-left text: read the line whole.
    expect(container.querySelector('.pw-eta')!.textContent).toBe('Live · 1 min 5 sec captured')
    expect(screen.queryByText(/left/i)).toBeNull()
  })

  it('offers Stop and Keep, which asks the Core to finish with what was kept', async () => {
    await progressWindow(live())
    fireEvent.click(screen.getByRole('button', { name: 'Stop and Keep' }))
    await waitFor(() => expect(ipc.called('stop_capture')).toEqual([{ id: 1 }]))
    // Neither a pause nor a cancel.
    expect(ipc.called('pause_download')).toEqual([])
    expect(ipc.called('cancel_download')).toEqual([])
  })

  it('is Live in the main window, where a time left would be', async () => {
    const { container } = await renderWith(<MainWindow />, { view: view([live()]) })
    const row = (await within(container).findByText('channel.ts')).closest('[role="row"]') as HTMLElement
    expect(within(row).getByText('Live')).toBeTruthy()
  })
})

describe('Stop and Keep is offered only where it means something', () => {
  it('not for a download that has an end, nor a capture that ended or is paused', async () => {
    for (const d of [
      item({ id: 1, name: 'file.iso', state: 'downloading', total: 100 * MIB, done: MIB, speed: MIB, eta: 99 }),
      live({ state: 'paused', speed: 0 }),
      live({ capture: capture({ end: 'ended' }) })
    ]) {
      const { unmount } = await progressWindow(d)
      expect(screen.queryByRole('button', { name: 'Stop and Keep' })).toBeNull()
      unmount()
    }
  })
})

describe('a finished capture in Properties', () => {
  it('says what was kept, what was missed, how often it was continued and why it ended', async () => {
    const d = live({
      state: 'completed',
      total: 13 * MIB,
      done: 13 * MIB,
      speed: 0,
      capture: capture({ captured_secs: 8, segments: 8, missed_segments: 1, failed_segments: 2, resumes: 1, end: 'ended' })
    })
    ipc.handlers.set('get_download', () => ({
      summary: d,
      final_url: null,
      content_type: null,
      range_capable: false,
      segmentation_note: null,
      validator: null,
      resumed_bytes: 0,
      sha256: null,
      per_interface: [],
      multi_link_active: false,
      multi_link_reason: null
    }))
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 1, args: null }
    await renderWith(<PropertiesWindow />, { view: view([d]) })
    fireEvent.click(await screen.findByRole('tab', { name: 'Origin' }))
    const panel = await screen.findByRole('tabpanel')
    expect(
      within(panel).getByText(
        '8 sec kept · 1 segment no longer offered · 2 segments could not be fetched · continued once after a pause · the stream ended'
      )
    ).toBeTruthy()
  })
})

describe('the store follows a capture', () => {
  it('drops a total the moment a download turns out to be a live capture, and keeps its record', async () => {
    // Before the stream was read, an estimate may have been shown.
    const summary = { id: 1, url: 'https://live.example.com/c.m3u8', file_name: 'c.ts', destination: 'C:/d/c.ts', state: 'downloading', total_bytes: 50 * MIB, downloaded_bytes: 0, speed_bps: 0, eta_seconds: null, created_at_unix: 1, error: null, queue_id: 1, waiting: null, category: 'other', media: 'stream' }
    const snapshot = { contract_version: EXPECTED_CONTRACT_VERSION, downloads: [summary], interfaces: [], settings: { global_limit_bps: null, acceleration: 'automatic', metered_networks: 'ask', download_dir: null, category_folders: false, max_connections_per_download: null, proxy: null }, aggregate_speed_bps: 0, queues: [], schedule: [], categories: [], default_download_dir: 'C:/d' } as unknown as CoreSnapshot
    ipc.handlers.set('contract_version', () => EXPECTED_CONTRACT_VERSION)
    ipc.handlers.set('get_snapshot', () => snapshot)
    const store = new CoreStore()
    await store.start({ progress: true })
    expect(store.getSnapshot().byId.get(1)!.total).toBe(50 * MIB)
    const kept = capture({ captured_secs: 12, segments: 6 })
    act(() => ipc.emit('voltget://download_progress', { id: 1, state: 'downloading', downloaded_bytes: 3 * MIB, total_bytes: null, speed_bps: MIB, eta_seconds: null, multi_link_active: false, per_interface: [], capture: kept }))
    await waitFor(() => expect(store.getSnapshot().byId.get(1)!.done).toBe(3 * MIB))
    const d = store.getSnapshot().byId.get(1)!
    expect(d.total).toBeNull()
    expect(committedFraction(d)).toBeNull()
    expect(d.capture).toEqual(kept)
    // An event without a record keeps the last one.
    act(() => ipc.emit('voltget://download_progress', { id: 1, state: 'downloading', downloaded_bytes: 4 * MIB, total_bytes: null, speed_bps: MIB, eta_seconds: null, multi_link_active: false, per_interface: [] }))
    await waitFor(() => expect(store.getSnapshot().byId.get(1)!.done).toBe(4 * MIB))
    expect(store.getSnapshot().byId.get(1)!.capture).toEqual(kept)
  })
})
