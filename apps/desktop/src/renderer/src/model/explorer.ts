// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The Cloud File Explorer's logic, apart from React: how a folder's items
 * are sorted and filtered, how selection follows the mouse and the keyboard
 * (click, Ctrl+click, Shift+click, arrows with and without Shift and Ctrl,
 * Select All), which names can be used, and what a batch of transfers adds
 * up to.
 *
 * Items are keyed by their path joined with "/": a segment can never hold a
 * "/" (the Core refuses one), so the key is unique within an account.
 */

import type { RemoteItem, RemotePath, TransferSummary } from '../tauri/explorer'

export const keyOf = (path: RemotePath): string => path.join('/')
export const parentOf = (path: RemotePath): RemotePath => path.slice(0, -1)
export const samePath = (a: RemotePath, b: RemotePath): boolean => a.length === b.length && a.every((s, i) => s === b[i])
/** `inner` is `outer` or below it. */
export const within = (inner: RemotePath, outer: RemotePath): boolean => inner.length >= outer.length && outer.every((s, i) => s === inner[i])

// ── names ──────────────────────────────────────────────────────────────────

export type NameProblem = 'empty' | 'dots' | 'slash' | 'control' | 'long' | 'taken'

/** The Core's rule for one segment of a remote path, said before asking it. */
export function nameProblem(name: string, siblings: readonly string[] = [], current?: string): NameProblem | null {
  const n = name.trim()
  if (!n) return 'empty'
  if (n === '.' || n === '..') return 'dots'
  if (/[\\/]/.test(n)) return 'slash'
  // eslint-disable-next-line no-control-regex
  if (/[\u0000-\u001f\u007f-\u009f]/.test(n)) return 'control'
  if (new TextEncoder().encode(n).length > 255) return 'long'
  // Servers differ on case; the server has the last word, but a name that
  // is plainly taken is said at once.
  if (n !== current && siblings.some((s) => s === n)) return 'taken'
  return null
}

/** Where a rename's text selection ends: before the extension of a file. */
export function stemEnd(name: string, folder: boolean): number {
  if (folder) return name.length
  const i = name.lastIndexOf('.')
  return i > 0 ? i : name.length
}

// ── sorting and filtering ─────────────────────────────────────────────────

export type SortKey = 'name' | 'size' | 'modified' | 'type'
export interface Sort {
  key: SortKey
  desc: boolean
}

export const extension = (name: string): string => {
  const i = name.lastIndexOf('.')
  return i > 0 ? name.slice(i + 1).toLowerCase() : ''
}

const collators = new Map<string, Intl.Collator>()
function collator(locale: string): Intl.Collator {
  let c = collators.get(locale)
  if (!c) collators.set(locale, (c = new Intl.Collator(locale, { numeric: true, sensitivity: 'base' })))
  return c
}

/** Folders first, then by the key; names break ties, in natural order ("file 2" before "file 10"). */
export function sortItems(items: readonly RemoteItem[], sort: Sort, locale: string): RemoteItem[] {
  const c = collator(locale)
  const dir = sort.desc ? -1 : 1
  const by = (a: RemoteItem, b: RemoteItem): number => {
    switch (sort.key) {
      case 'size':
        return (a.size ?? -1) - (b.size ?? -1)
      case 'modified':
        return (a.modified_unix ?? 0) - (b.modified_unix ?? 0)
      case 'type':
        return c.compare(a.folder ? '' : extension(a.name), b.folder ? '' : extension(b.name))
      default:
        return 0
    }
  }
  return [...items].sort((a, b) => {
    if (a.folder !== b.folder) return a.folder ? -1 : 1
    const k = by(a, b) * dir
    if (k !== 0) return k
    return c.compare(a.name, b.name) * (sort.key === 'name' ? dir : 1)
  })
}

/** The items whose names hold `query`, ignoring case and accents as the locale does. */
export function filterItems(items: readonly RemoteItem[], query: string, locale: string): RemoteItem[] {
  const q = query.trim().toLocaleLowerCase(locale).normalize('NFC')
  if (!q) return [...items]
  return items.filter((i) => i.name.toLocaleLowerCase(locale).normalize('NFC').includes(q))
}

// ── selection ──────────────────────────────────────────────────────────────

export interface Selection {
  keys: ReadonlySet<string>
  /** Where a Shift range starts. */
  anchor: string | null
  /** The row the keyboard is on. */
  focus: string | null
}

export const NO_SELECTION: Selection = { keys: new Set(), anchor: null, focus: null }

function range(order: readonly string[], a: string, b: string): string[] {
  const i = order.indexOf(a)
  const j = order.indexOf(b)
  if (i < 0 || j < 0) return [b]
  const [lo, hi] = i <= j ? [i, j] : [j, i]
  return order.slice(lo, hi + 1)
}

/** A click on a row, with the keys held. */
export function clickSelect(sel: Selection, order: readonly string[], key: string, mods: { ctrl?: boolean; shift?: boolean }): Selection {
  if (mods.shift) {
    const anchor = sel.anchor && order.includes(sel.anchor) ? sel.anchor : key
    const span = range(order, anchor, key)
    const keys = mods.ctrl ? new Set([...sel.keys, ...span]) : new Set(span)
    return { keys, anchor, focus: key }
  }
  if (mods.ctrl) {
    const keys = new Set(sel.keys)
    if (keys.has(key)) keys.delete(key)
    else keys.add(key)
    return { keys, anchor: key, focus: key }
  }
  return { keys: new Set([key]), anchor: key, focus: key }
}

/** A row's checkbox: adds or removes that row alone. */
export function toggleSelect(sel: Selection, key: string): Selection {
  const keys = new Set(sel.keys)
  if (keys.has(key)) keys.delete(key)
  else keys.add(key)
  return { keys, anchor: key, focus: key }
}

export type Step = 'up' | 'down' | 'pageUp' | 'pageDown' | 'home' | 'end'

/**
 * The keyboard moving through the list. Plain: the new row alone is
 * selected. Shift: from the anchor to the new row. Ctrl: the focus moves and
 * the selection stays (Space then toggles the row).
 */
export function stepSelect(sel: Selection, order: readonly string[], step: Step, page: number, mods: { ctrl?: boolean; shift?: boolean }): Selection {
  if (order.length === 0) return NO_SELECTION
  const at = sel.focus ? order.indexOf(sel.focus) : -1
  const last = order.length - 1
  let i: number
  switch (step) {
    case 'up':
      i = at < 0 ? last : Math.max(0, at - 1)
      break
    case 'down':
      i = at < 0 ? 0 : Math.min(last, at + 1)
      break
    case 'pageUp':
      i = Math.max(0, (at < 0 ? 0 : at) - Math.max(1, page))
      break
    case 'pageDown':
      i = Math.min(last, (at < 0 ? 0 : at) + Math.max(1, page))
      break
    case 'home':
      i = 0
      break
    default:
      i = last
  }
  const key = order[i]
  if (mods.shift) {
    const anchor = sel.anchor && order.includes(sel.anchor) ? sel.anchor : (sel.focus ?? key)
    const span = range(order, anchor, key)
    return { keys: mods.ctrl ? new Set([...sel.keys, ...span]) : new Set(span), anchor, focus: key }
  }
  if (mods.ctrl) return { ...sel, focus: key }
  return { keys: new Set([key]), anchor: key, focus: key }
}

export const selectAll = (order: readonly string[], sel: Selection): Selection => ({ keys: new Set(order), anchor: sel.anchor ?? order[0] ?? null, focus: sel.focus ?? order[0] ?? null })

/** After the list changed (a refresh, a filter): only rows still there stay selected. */
export function pruneSelection(sel: Selection, order: readonly string[]): Selection {
  const present = new Set(order)
  const keys = new Set([...sel.keys].filter((k) => present.has(k)))
  return { keys, anchor: sel.anchor && present.has(sel.anchor) ? sel.anchor : null, focus: sel.focus && present.has(sel.focus) ? sel.focus : (order[0] ?? null) }
}

// ── transfers ──────────────────────────────────────────────────────────────

export interface Totals {
  active: number
  failed: number
  total: number
  done: number
  speed: number
  /** Seconds, when it can be told. */
  eta: number | null
}

/** What the transfers running and waiting add up to. */
export function totals(rows: readonly { size: number | null; done: number; speed: number; active: boolean; failed: boolean }[]): Totals {
  let active = 0
  let failed = 0
  let total = 0
  let done = 0
  let speed = 0
  for (const r of rows) {
    if (r.failed) failed++
    if (!r.active) continue
    active++
    total += r.size ?? 0
    done += Math.min(r.done, r.size ?? r.done)
    speed += r.speed
  }
  const left = Math.max(0, total - done)
  return { active, failed, total, done, speed, eta: speed > 0 && left > 0 ? Math.ceil(left / speed) : null }
}

/** An upload's numbers in the same shape as a download's. */
export const uploadRow = (u: TransferSummary): { size: number; done: number; speed: number; active: boolean; failed: boolean } => ({
  size: u.size,
  done: u.sent,
  speed: u.speed_bps ?? 0,
  active: u.state === 'queued' || u.state === 'running' || u.state === 'verifying' || u.state === 'retrying',
  failed: u.state === 'failed'
})

// ── what a file is ─────────────────────────────────────────────────────────

const KINDS: Record<string, string> = {}
for (const [cat, exts] of Object.entries({
  archives: 'zip rar 7z tar gz tgz bz2 xz zst cab',
  video: 'mp4 mkv avi mov webm m4v wmv flv ts m2ts',
  audio: 'mp3 flac wav m4a aac ogg opus wma',
  documents: 'pdf doc docx odt rtf txt md xls xlsx ods csv ppt pptx odp epub',
  images: 'jpg jpeg png gif webp bmp tif tiff heic svg raw cr2 nef',
  applications: 'exe msi msix appx iso img dmg vhd vhdx apk'
})) {
  for (const e of exts.split(' ')) KINDS[e] = cat
}

/** The category `FileKindIcon` draws for a remote file's name. */
export const kindOf = (name: string): string => KINDS[extension(name)] ?? 'other'

/** At most `keep` crumbs: the first, an ellipsis, and the last ones. */
export function crumbs(path: RemotePath, keep = 4): { path: RemotePath; label: string | null }[] {
  const all = path.map((s, i) => ({ path: path.slice(0, i + 1), label: s as string | null }))
  if (all.length <= keep) return all
  return [all[0], { path: all[all.length - keep + 1].path.slice(0, -1), label: null }, ...all.slice(all.length - keep + 1)]
}
