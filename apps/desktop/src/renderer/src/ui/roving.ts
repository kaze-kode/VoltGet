// SPDX-License-Identifier: AGPL-3.0-only
/**
 * One tab stop for a group, and the arrow keys inside it: the keyboard model
 * of a toolbar and of a tab list (WAI-ARIA). Tab reaches the group once, at
 * the item last used; the arrows, Home and End move within it. Horizontal
 * arrows follow the reading direction, so in Arabic and Persian the right
 * arrow goes back.
 */

export type Orientation = 'horizontal' | 'vertical'

/** Whether the page reads right to left. */
export function isRtl(): boolean {
  return typeof document !== 'undefined' && document.documentElement.dir === 'rtl'
}

/** Where `key` moves from `i` in a group of `n`, or null for a key that is not a move. */
export function nextIndex(key: string, i: number, n: number, orientation: Orientation, rtl = isRtl()): number | null {
  if (n <= 0) return null
  const forward = orientation === 'vertical' ? 'ArrowDown' : rtl ? 'ArrowLeft' : 'ArrowRight'
  const back = orientation === 'vertical' ? 'ArrowUp' : rtl ? 'ArrowRight' : 'ArrowLeft'
  if (key === forward) return (i + 1) % n
  if (key === back) return (i - 1 + n) % n
  if (key === 'Home') return 0
  if (key === 'End') return n - 1
  return null
}
