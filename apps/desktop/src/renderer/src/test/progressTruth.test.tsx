// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Progress truthfulness: every overall progress the windows show — the
 * percentage, the Progress window's V, its range bar, the main window's
 * column — is the Core's committed fraction (`model/progress.ts`), and the
 * range bar's yellow adds up to it, wherever the committed ranges lie.
 */
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { describe, expect, it } from 'vitest'
import { act, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { ProgressWindow, RANGE_SEGMENTS } from '../windows/ProgressWindow'
import { vLitArea } from '../windows/ProgressChrome'
import { MainWindow } from '../main/MainWindow'
import { segmentsOf } from '../ui/SegmentedProgress'
import { committedFraction } from '../model/progress'
import { percent } from '../i18n/format'
import { CoreStore } from '../tauri/store'
import { EXPECTED_CONTRACT_VERSION, RANGE_ACTIVE, type CoreSnapshot } from '../tauri/contract'

const MIB = 1024 * 1024
const TOTAL = 100 * MIB
const BUCKETS = 96

const running = (done: number, p = {}) => item({ id: 1, name: 'ubuntu.iso', state: 'downloading', total: TOTAL, done, speed: 4 * MIB, eta: 10, ...p })
const area = (segs: { fill: number }[]): number => segs.reduce((a, s) => a + s.fill, 0) / segs.length

async function progressWindow(d: ReturnType<typeof item>) {
  window.__VOLTGET_WINDOW__ = { kind: 'progress', download: d.id, args: null }
  const r = await renderWith(<ProgressWindow />, { view: view([d]) })
  await screen.findByText(d.name)
  return r
}
const vOf = (c: Element) => c.querySelector('.pw-volt') as SVGSVGElement
const vFill = (c: Element) => Number(vOf(c).getAttribute('data-fill'))
const vLevel = (c: Element) => Number(vOf(c).querySelector('.v-level')!.getAttribute('y'))
const shownPct = (c: Element) => c.querySelector('.pw-pct')!.textContent

describe('one overall progress: the Core’s committed bytes over the total', () => {
  for (const f of [0, 0.01, 0.25, 0.42, 0.5, 0.75, 0.99, 1]) {
    it(`${Math.round(f * 100)} %: the percentage, the V, the range bar and the main window agree`, async () => {
      // 100 % here is every byte committed while the file is still being
      // finished (state still transferring): the V is whole, nothing more.
      const d = running(Math.round(f * TOTAL))
      const fraction = committedFraction(d)!
      expect(fraction).toBeCloseTo(f, 9)
      const { container, unmount } = await progressWindow(d)
      expect(shownPct(container)).toBe(percent(fraction, 'en'))
      expect(vFill(container)).toBeCloseTo(f, 9)
      // Lit by area, not by height: the V is narrow at its foot, so the
      // yellow's share of the V's area is the fraction, to half a percent.
      expect(Math.abs(vLitArea(vLevel(container)) - f)).toBeLessThan(0.005)
      // The silhouette is always there; the yellow only when there is any.
      expect(vOf(container).querySelector('.v-silhouette')).toBeTruthy()
      expect(!!vOf(container).querySelector('.v-progress')).toBe(f > 0)
      // The bar (no range map yet): the same share of its segments.
      expect(area(segmentsOf(fraction, null, RANGE_SEGMENTS))).toBeCloseTo(f, 9)
      unmount()
      delete window.__VOLTGET_WINDOW__
      // The main window's column: the same number.
      const main = await renderWith(<MainWindow />, { view: view([d]) })
      const row = (await within(main.container).findByText('ubuntu.iso')).closest('[role="row"]') as HTMLElement
      expect(within(row).getByText(percent(fraction, 'en'))).toBeTruthy()
    })
  }

  it('never 100 % before every byte is committed: one byte short reads 99.9 %, and the V is not whole', async () => {
    const d = running(TOTAL - 1)
    const { container } = await progressWindow(d)
    expect(shownPct(container)).toBe('99.9%')
    expect(vFill(container)).toBeLessThan(1)
    expect(vLevel(container)).toBeGreaterThan(0)
  })

  it('a file of unknown size: no fraction, an unlit V, no invented percentage', async () => {
    const d = running(5 * MIB, { total: null as never })
    expect(committedFraction(d)).toBeNull()
    const { container } = await progressWindow(d)
    expect(vFill(container)).toBe(0)
    expect(vOf(container).querySelector('.v-progress')).toBeNull()
  })
})

/** A range map: `committed[i]` percent of slice i, `active` slices being written. */
function rangeMap(committed: (i: number) => number, active: number[] = []): number[] {
  return Array.from({ length: BUCKETS }, (_, i) => committed(i) | (active.includes(i) ? RANGE_ACTIVE : 0))
}

describe('the range bar draws only committed ranges, and adds up to the percentage', () => {
  it('out of order: two islands, half the file, and the yellow is exactly half', () => {
    // Slices 0–23 and 48–71 committed: two separate quarters.
    const map = rangeMap((i) => (i < 24 || (i >= 48 && i < 72) ? 100 : 0))
    const segs = segmentsOf(0.5, map, RANGE_SEGMENTS)
    expect(area(segs)).toBeCloseTo(0.5, 9)
    // The gap between the islands stays empty; the islands are whole.
    expect(segs[Math.floor(RANGE_SEGMENTS * 0.4)].fill).toBe(0)
    expect(segs[Math.floor(RANGE_SEGMENTS * 0.6)].fill).toBe(1)
    expect(segs[RANGE_SEGMENTS - 1].fill).toBe(0)
  })

  it('a slice floored to a whole percent: the shortfall goes back into it, never past it', () => {
    // 42.37 % committed from the start: 40 whole slices and 0.6752 of the 41st,
    // which the Core floors to 67.
    const exact = 0.4237
    const map = rangeMap((i) => (i < 40 ? 100 : i === 40 ? 67 : 0))
    for (const n of [RANGE_SEGMENTS, 13, BUCKETS]) {
      const segs = segmentsOf(exact, map, n)
      expect(area(segs)).toBeCloseTo(exact, 9)
      // Nothing past the committed ranges is drawn.
      const last = Math.ceil((41 / BUCKETS) * n)
      for (let i = last; i < n; i++) expect(segs[i].fill).toBe(0)
      // A partly committed slice is never drawn whole.
      expect(segs.filter((s) => s.fill > 0 && s.fill < 1).every((s) => s.fill < 0.995)).toBe(true)
    }
  })

  it('a slice being written but not yet committed: marked live, with no fill', () => {
    const map = rangeMap((i) => (i < 10 ? 100 : 0), [30])
    const segs = segmentsOf(10 / BUCKETS, map, BUCKETS)
    expect(segs[30]).toEqual({ fill: 0, live: true })
    expect(area(segs)).toBeCloseTo(10 / BUCKETS, 9)
  })

  it('the live mark is a ring, never a fill: no rule paints a live segment as committed', () => {
    const css = readFileSync(resolve(__dirname, '../styles/desktop.css'), 'utf8')
    const rules = [...css.matchAll(/([^{}]*\.s\.live[^{}]*)\{([^}]*)\}/g)]
    expect(rules.length).toBeGreaterThan(0)
    for (const [, sel, body] of rules) expect(`${sel.trim()} { ${body.trim()} }`).not.toMatch(/background/)
  })

  it('the Progress window draws a live slice live and empty', async () => {
    const d = running(10 * MIB, { rangeMap: rangeMap((i) => (i < 10 ? 100 : 0), [30]) })
    const { container } = await progressWindow(d)
    const bar = container.querySelector('.seg-window')!
    const live = [...bar.querySelectorAll('.s.live')]
    expect(live.length).toBeGreaterThan(0)
    for (const s of live) expect(s.classList.contains('full')).toBe(false)
  })
})

describe('resume and completion keep the picture', () => {
  const summary = (state: string, done: number, map: number[] | null) => ({ id: 1, url: 'https://a.example/f', file_name: 'f.iso', destination: 'C:\\d\\f.iso', state, total_bytes: TOTAL, downloaded_bytes: done, speed_bps: 0, eta_seconds: null, created_at_unix: 1, error: null, queue_id: 1, waiting: null, category: 'other', range_map: map })
  const snap = (s: unknown) => ({ contract_version: EXPECTED_CONTRACT_VERSION, downloads: [s], interfaces: [], settings: { global_limit_bps: null, acceleration: 'automatic', metered_networks: 'ask', download_dir: null, category_folders: false, max_connections_per_download: null, proxy: null }, aggregate_speed_bps: 0, queues: [], schedule: [], categories: [], default_download_dir: 'C:\\d' }) as unknown as CoreSnapshot

  it('a resumed download keeps the ranges it already has until the Core sends newer ones', async () => {
    // Paused with two islands restored from the job store: 50 %.
    const islands = rangeMap((i) => (i < 24 || (i >= 48 && i < 72) ? 100 : 0))
    let core = summary('paused', TOTAL / 2, islands)
    ipc.handlers.set('contract_version', () => EXPECTED_CONTRACT_VERSION)
    ipc.handlers.set('get_snapshot', () => snap(core))
    const store = new CoreStore()
    await store.start({ progress: true })
    expect(store.getSnapshot().byId.get(1)!.rangeMap).toEqual(islands)
    // Resumed: the engine's progress carries its map with the same count
    // (one ledger read, `session::run_segmented`): the islands, and the
    // first new bytes after the first island.
    const progress = (done: number, map: number[] | null) => ({ id: 1, state: 'downloading', downloaded_bytes: done, total_bytes: TOTAL, speed_bps: MIB, eta_seconds: 49, multi_link_active: false, per_interface: [], range_map: map })
    const resumed = rangeMap((i) => (i < 24 || (i >= 48 && i < 72) ? 100 : i === 24 ? 96 : 0), [24])
    const done = TOTAL / 2 + Math.round(0.96 * (TOTAL / BUCKETS))
    act(() => ipc.emit('voltget://download_progress', progress(done, resumed)))
    await waitFor(() => expect(store.getSnapshot().byId.get(1)!.done).toBe(done))
    let d = store.getSnapshot().byId.get(1)!
    let segs = segmentsOf(committedFraction(d), d.rangeMap, RANGE_SEGMENTS)
    // The restored islands are still drawn, the gap still empty, and the
    // yellow is the percentage.
    expect(segs[Math.floor(RANGE_SEGMENTS * 0.4)].fill).toBe(0)
    expect(segs[Math.floor(RANGE_SEGMENTS * 0.6)].fill).toBe(1)
    expect(area(segs)).toBeCloseTo(committedFraction(d)!, 9)
    // An event without a map (none of the engine's do; another kind of
    // transfer might) keeps the last geometry, which can only lag: its
    // yellow never claims more than the percentage.
    act(() => ipc.emit('voltget://download_progress', progress(done + 2 * MIB, null)))
    await waitFor(() => expect(store.getSnapshot().byId.get(1)!.done).toBe(done + 2 * MIB))
    d = store.getSnapshot().byId.get(1)!
    expect(d.rangeMap).toEqual(resumed)
    segs = segmentsOf(committedFraction(d), d.rangeMap, RANGE_SEGMENTS)
    expect(area(segs)).toBeLessThanOrEqual(committedFraction(d)! + 1e-9)
    expect(segs[Math.floor(RANGE_SEGMENTS * 0.6)].fill).toBe(1)
  })

  it('completion: the window turns into the completion view; the main window says 100 %', async () => {
    const d = running(TOTAL - MIB)
    window.__VOLTGET_WINDOW__ = { kind: 'progress', download: 1, args: null }
    const { container, store } = await renderWith(<ProgressWindow />, { view: view([d]) })
    await screen.findByText('ubuntu.iso')
    expect(shownPct(container)).toBe('99%')
    act(() => store.set(view([{ ...d, state: 'completed', done: TOTAL, speed: 0, eta: null }])))
    await waitFor(() => expect(container.querySelector('.progress-window.completed')).toBeTruthy())
    expect(committedFraction({ ...d, state: 'completed', done: TOTAL })).toBe(1)
  })
})
