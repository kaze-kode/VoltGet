// SPDX-License-Identifier: AGPL-3.0-only
/**
 * VoltGet's segmented progress: the file drawn as a row of segments.
 *
 *   ▮▮▮▮▮▮▯▯▯▯▯▯▯   (the table: thirteen segments)
 *   ▮▮▮▮▮▮▮▮▮▮▮▮▮▮▮▮▮▮▯▯▮▯▯▯▯▯▯…   (the Progress window: one per slice)
 *
 * With the Core's range map (`DownloadItem.rangeMap`) each segment is what
 * the ledger says about its part of the file: committed (Volt yellow),
 * partly committed (the same yellow, filled as far as it goes), being
 * written by a connection now (brighter), or not yet fetched (neutral).
 * Without one (a download that has not reported since VoltGet started, a
 * stream) the segments are filled from the byte count alone, from the start:
 * an honest simple bar, never an invented pattern of islands.
 */

import { memo } from 'react'
import { shownFraction } from '../i18n/format'
import { RANGE_ACTIVE } from '../tauri/contract'

export type SegmentMode = 'normal' | 'indeterminate' | 'remote' | 'extract' | 'error'

export interface SegmentedProgressProps {
  /** Done over total, 0..1; null when the total is unknown. */
  fraction: number | null
  /** The Core's range map, when it has one. */
  map?: number[] | null
  /** How many segments to draw. */
  segments: number
  mode?: SegmentMode
  /** A transfer is running: slices being written now are drawn as such. */
  live?: boolean
  className?: string
  label: string
  /** What the value reads as (the percentage shown beside the bar): announced instead of the bare number. */
  valueText?: string
}

/**
 * The bar's value for assistive technology, 0–100 with one decimal, by the
 * same rule as the percentage shown (`shownFraction`): 99.95 % is 99.9, and
 * 100 only when whole. Undefined when the total is unknown.
 */
export function ariaValue(fraction: number | null): number | undefined {
  if (fraction === null || !Number.isFinite(fraction)) return undefined
  return Math.round(shownFraction(fraction, 1) * 1000) / 10
}

/** A partly committed slice is never drawn as a whole one (`full` is ≥ 0.995). */
const PARTIAL_MAX = 0.99

/**
 * Each segment's fill (0..1) and whether a connection writes into it now.
 *
 * With a map, the segments are the map's slices redrawn at another width by
 * area: a segment holds exactly the committed share of the file under it, so
 * the yellow adds up to what the slices say, wherever it lies (out of order
 * included). A slice says "being written" by a flag; that never adds fill.
 *
 * The Core floors each slice to a whole percent, so the map can read up to
 * one percent of a slice short wherever a slice is partly committed. With
 * the Core's fraction (`fraction`, the same committed bytes) that shortfall
 * is put back where it is — in the partly committed slices — so the bar's
 * yellow equals the percentage, and a partial slice never turns full.
 */
export function segmentsOf(fraction: number | null, map: number[] | null | undefined, n: number): { fill: number; live: boolean }[] {
  const out: { fill: number; live: boolean }[] = []
  if (map && map.length) {
    const m = map.length
    const partial: boolean[] = []
    for (let i = 0; i < n; i++) {
      const lo = (i * m) / n
      const hi = ((i + 1) * m) / n
      let sum = 0
      let live = false
      let part = false
      for (let j = Math.floor(lo); j < Math.min(m, Math.ceil(hi)); j++) {
        const w = Math.min(hi, j + 1) - Math.max(lo, j)
        if (w <= 0) continue
        const v = Math.min(100, map[j] & 0x7f)
        sum += w * v
        if (map[j] & RANGE_ACTIVE) live = true
        if (v > 0 && v < 100) part = true
      }
      // Whole slices make a whole segment, whatever the float arithmetic says.
      const fill = sum / ((hi - lo) * 100)
      out.push({ fill: fill > 1 - 1e-9 ? 1 : fill, live })
      partial.push(part)
    }
    if (fraction !== null && Number.isFinite(fraction)) {
      const missing = Math.max(0, Math.min(1, fraction)) * n - out.reduce((a, s) => a + s.fill, 0)
      const room = out.map((s, i) => (partial[i] ? Math.max(0, PARTIAL_MAX - s.fill) : 0))
      const total = room.reduce((a, r) => a + r, 0)
      if (missing > 1e-9 && total > 0) {
        const share = Math.min(1, missing / total)
        out.forEach((s, i) => (s.fill += room[i] * share))
      }
    }
    return out
  }
  const f = Math.max(0, Math.min(1, fraction ?? 0))
  for (let i = 0; i < n; i++) out.push({ fill: Math.max(0, Math.min(1, f * n - i)), live: false })
  return out
}

export const SegmentedProgress = memo(function SegmentedProgress({ fraction, map, segments, mode = 'normal', live = true, className, label, valueText }: SegmentedProgressProps): JSX.Element {
  const value = mode === 'indeterminate' ? undefined : ariaValue(fraction)
  const segs = mode === 'indeterminate' ? [] : segmentsOf(fraction, mode === 'normal' || mode === 'error' ? map : null, segments)
  return (
    <span
      className={`seg seg-${mode}` + (className ? ' ' + className : '')}
      role="progressbar"
      aria-label={label}
      aria-valuemin={0}
      aria-valuemax={100}
      aria-valuenow={value}
      aria-valuetext={value === undefined ? undefined : valueText}
    >
      {mode === 'indeterminate'
        ? Array.from({ length: segments }, (_, i) => <i key={i} className="s" />)
        : segs.map((s, i) => (
            <i
              key={i}
              className={'s' + (s.fill >= 0.995 ? ' full' : s.fill > 0.005 ? ' part' : '') + (live && s.live ? ' live' : '')}
              style={s.fill > 0.005 && s.fill < 0.995 ? ({ '--f': `${Math.round(s.fill * 100)}%` } as React.CSSProperties) : undefined}
            />
          ))}
    </span>
  )
})
