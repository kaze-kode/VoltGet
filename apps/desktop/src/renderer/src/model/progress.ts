// SPDX-License-Identifier: AGPL-3.0-only
import { bytes } from '../i18n/format'
/**
 * A download's overall progress, as every view shows it: the Progress
 * window's percentage, its title, its V and its range bar; the main
 * window's progress column; the Inspector; Properties.
 *
 * One rule, from the Core's own count: the unique, useful bytes it has
 * committed (`downloaded_bytes`, never bytes in flight, duplicated or
 * discarded) over the file's size. Nothing here estimates or animates a
 * value, so no two views can disagree, and nothing reads 100 % before every
 * byte is committed.
 */

import type { DownloadItem } from '../tauri/store'

/**
 * Committed bytes over the total, 0..1. A file of unknown size has no
 * fraction until it has finished (then 1); `null` says "unknown", never 0.
 */
export function committedFraction(d: Pick<DownloadItem, 'done' | 'total' | 'state'> & { mediaPhase?: DownloadItem['mediaPhase'] }): number | null {
  // Converting to MP3 has its own measure: how much of it is encoded.
  if (d.state === 'verifying' && d.mediaPhase?.phase === 'converting' && d.mediaPhase.fraction !== null) return Math.max(0, Math.min(1, d.mediaPhase.fraction))
  if (d.total && d.total > 0) return Math.max(0, Math.min(1, d.done / d.total))
  return d.state === 'completed' ? 1 : null
}

/**
 * A download's total size in words, marked "≈" while it is an estimate (a
 * stream's size reckoned from its segments so far): never an estimate shown
 * as a size the server stated. A finished download's size is its real one.
 */
export function totalBytes(d: Pick<DownloadItem, 'total' | 'state'> & { totalIsEstimate?: boolean }, locale: string): string {
  if (d.total === null || d.total === undefined) return ''
  return (d.totalIsEstimate && d.state !== 'completed' ? '≈ ' : '') + bytes(d.total, locale)
}
