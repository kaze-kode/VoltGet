// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Table selection with Windows list semantics: click selects one, Ctrl+click
 * toggles, Shift+click and Shift+arrows extend from the anchor, Ctrl+A selects
 * every visible row. Pure, so the rules are tested without a DOM.
 */

export interface Selection {
  ids: ReadonlySet<number>
  /** Where a Shift range starts. */
  anchor: number | null
  /** The row with keyboard focus. */
  focus: number | null
}

export const EMPTY_SELECTION: Selection = { ids: new Set(), anchor: null, focus: null }

export interface Mods {
  ctrl?: boolean
  shift?: boolean
}

function range(order: readonly number[], a: number, b: number): number[] {
  const i = order.indexOf(a)
  const j = order.indexOf(b)
  if (i < 0 || j < 0) return [b]
  return order.slice(Math.min(i, j), Math.max(i, j) + 1)
}

export function click(sel: Selection, id: number, mods: Mods, order: readonly number[]): Selection {
  if (mods.shift && sel.anchor !== null) {
    const r = range(order, sel.anchor, id)
    const ids = mods.ctrl ? new Set([...sel.ids, ...r]) : new Set(r)
    return { ids, anchor: sel.anchor, focus: id }
  }
  if (mods.ctrl) {
    const ids = new Set(sel.ids)
    if (ids.has(id)) ids.delete(id)
    else ids.add(id)
    return { ids, anchor: id, focus: id }
  }
  return { ids: new Set([id]), anchor: id, focus: id }
}

/**
 * Ctrl+Space: the focused row in or out of the selection, as Ctrl+click does
 * (Ctrl+arrows move the focus without selecting, so rows far apart can be
 * chosen from the keyboard).
 */
export function toggleFocused(sel: Selection): Selection {
  if (sel.focus === null) return sel
  const ids = new Set(sel.ids)
  if (ids.has(sel.focus)) ids.delete(sel.focus)
  else ids.add(sel.focus)
  return { ids, anchor: sel.focus, focus: sel.focus }
}

/** A right-click keeps a selection it lands in, and otherwise selects the row. */
export function contextClick(sel: Selection, id: number): Selection {
  return sel.ids.has(id) ? { ...sel, focus: id } : { ids: new Set([id]), anchor: id, focus: id }
}

export type NavKey = 'ArrowUp' | 'ArrowDown' | 'Home' | 'End' | 'PageUp' | 'PageDown'

export function navigate(sel: Selection, key: NavKey, mods: Mods, order: readonly number[], page: number): Selection {
  if (!order.length) return EMPTY_SELECTION
  const at = sel.focus !== null ? order.indexOf(sel.focus) : -1
  let next: number
  switch (key) {
    case 'ArrowUp':
      next = at < 0 ? 0 : Math.max(0, at - 1)
      break
    case 'ArrowDown':
      next = at < 0 ? 0 : Math.min(order.length - 1, at + 1)
      break
    case 'Home':
      next = 0
      break
    case 'End':
      next = order.length - 1
      break
    case 'PageUp':
      next = Math.max(0, (at < 0 ? 0 : at) - page)
      break
    case 'PageDown':
      next = Math.min(order.length - 1, (at < 0 ? 0 : at) + page)
      break
  }
  const id = order[next]
  if (mods.shift) {
    const anchor = sel.anchor ?? id
    return { ids: new Set(range(order, anchor, id)), anchor, focus: id }
  }
  if (mods.ctrl) return { ...sel, focus: id }
  return { ids: new Set([id]), anchor: id, focus: id }
}

export function selectAll(order: readonly number[]): Selection {
  return { ids: new Set(order), anchor: order[0] ?? null, focus: order[order.length - 1] ?? null }
}

/** Drop ids that are no longer listed (removed, or filtered out of view). */
export function prune(sel: Selection, present: ReadonlySet<number>): Selection {
  let changed = false
  const ids = new Set<number>()
  for (const id of sel.ids) {
    if (present.has(id)) ids.add(id)
    else changed = true
  }
  const anchor = sel.anchor !== null && present.has(sel.anchor) ? sel.anchor : null
  const focus = sel.focus !== null && present.has(sel.focus) ? sel.focus : null
  if (!changed && anchor === sel.anchor && focus === sel.focus) return sel
  return { ids, anchor, focus }
}
