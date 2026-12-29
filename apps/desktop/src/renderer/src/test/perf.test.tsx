// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Large-library behaviour, measured: a synthetic 10,000-download snapshot
 * through the real CoreStore and the real main window.
 *
 * jsdom is far slower than WebView2 and has no layout, so the ceilings are
 * generous; they exist to catch a regression to work proportional to the
 * library on every progress event, which is what makes a big list stutter.
 * The numbers are printed so a run can be compared with the last.
 */
import { describe, expect, it } from 'vitest'
import { act, screen } from '@testing-library/react'
import { ipc } from './setup'
import { renderWith } from './harness'
import { CoreStore } from '../tauri/store'
import { EXPECTED_CONTRACT_VERSION, type CoreProgress, type CoreSnapshot, type CoreSummary } from '../tauri/contract'
import { MainWindow } from '../main/MainWindow'

const N = 10_000
const ACTIVE = 40

function summary(i: number): CoreSummary {
  const active = i <= ACTIVE
  return {
    id: i,
    url: `https://mirror${i % 20}.example.com/pub/file-${i}.iso`,
    file_name: `file-${i}.iso`,
    destination: `C:\\Downloads\\file-${i}.iso`,
    state: active ? 'downloading' : i % 3 === 0 ? 'paused' : 'completed',
    total_bytes: 1_000_000 + i,
    downloaded_bytes: active ? 1000 : 1_000_000 + i,
    speed_bps: active ? 50_000 : 0,
    eta_seconds: active ? 20 : null,
    created_at_unix: 1_700_000_000 + i,
    error: null,
    queue_id: 1,
    waiting: null,
    category: 'archives',
    priority: 'normal'
  }
}

function snapshot(): CoreSnapshot {
  return {
    contract_version: EXPECTED_CONTRACT_VERSION,
    downloads: Array.from({ length: N }, (_, i) => summary(i + 1)),
    interfaces: [],
    settings: { global_limit_bps: null, global_upload_limit_bps: null, acceleration: 'automatic', metered_networks: 'ask', download_dir: null, category_folders: false, max_connections_per_download: null, proxy: null },
    aggregate_speed_bps: 0,
    queues: [{ id: 1, name: 'Main', max_active: 3, limit_bps: null, running: true, order: [] }],
    schedule: [],
    categories: [{ id: 'archives', name: 'Archives', extensions: ['zip'], mime_prefixes: [], folder: null, builtin: true }],
    default_download_dir: 'C:\\Downloads'
  }
}

const progress = (id: number, done: number): CoreProgress => ({ id, state: 'downloading', downloaded_bytes: done, total_bytes: 1_000_000 + id, speed_bps: 60_000, eta_seconds: 15, multi_link_active: false, per_interface: [] })

const frame = (): Promise<void> => new Promise((r) => setTimeout(r, 20))

async function startStore(): Promise<CoreStore> {
  ipc.handlers.set('contract_version', () => EXPECTED_CONTRACT_VERSION)
  ipc.handlers.set('get_snapshot', () => snapshot())
  const store = new CoreStore()
  await store.start({ progress: true })
  return store
}

describe(`a ${N.toLocaleString('en')}-download library`, () => {
  it('the store absorbs a burst of progress events without work per event proportional to the library', async () => {
    const store = await startStore()
    expect(store.getSnapshot().downloads).toHaveLength(N)
    const before = store.getSnapshot()
    const t = performance.now()
    // One Core telemetry round: every active download reports once.
    for (let k = 0; k < 10; k++) for (let id = 1; id <= ACTIVE; id++) ipc.emit('voltget://download_progress', progress(id, 2000 + k))
    const perEvent = (performance.now() - t) / (10 * ACTIVE)
    await frame()
    const after = store.getSnapshot()
    // Rows that did not change keep their identity: memoised rows skip them.
    expect(after.byId.get(ACTIVE + 1)).toBe(before.byId.get(ACTIVE + 1))
    expect(after.byId.get(1)!.done).toBe(2009)
    console.log(`[perf] store: ${perEvent.toFixed(3)} ms per progress event (${ACTIVE} active, ${N} rows)`)
    expect(perEvent).toBeLessThan(2)
    store.dispose()
  })

  it('the main window renders only the visible rows, and a progress frame is cheap', async () => {
    const store = await startStore()
    const t0 = performance.now()
    await renderWith(<MainWindow />, { store })
    await screen.findByText('file-10000.iso')
    const firstRender = performance.now() - t0
    const rows = document.querySelectorAll('.tbody [role="row"]').length
    // Virtualised: a viewport's worth plus overscan, never the library.
    expect(rows).toBeLessThan(60)

    const frames: number[] = []
    for (let k = 0; k < 8; k++) {
      const t = performance.now()
      await act(async () => {
        for (let id = 1; id <= ACTIVE; id++) ipc.emit('voltget://download_progress', progress(id, 5000 + k))
        await frame()
      })
      frames.push(performance.now() - t - 20)
    }
    frames.sort((a, b) => a - b)
    const median = frames[frames.length >> 1]
    console.log(`[perf] main window: first render ${firstRender.toFixed(0)} ms, ${rows} rows in the DOM, progress frame median ${median.toFixed(1)} ms`)
    expect(median).toBeLessThan(250)
    store.dispose()
  })
})
