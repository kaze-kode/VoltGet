// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The column registry: every column of the transfer table, defined once.
 *
 * A column owns its title, width limits, alignment, default visibility, how
 * its value reads as text (auto-size, tooltips), how it sorts, and how its
 * cell renders. The table knows none of that; it lays out whatever this
 * registry lists. A column that needs a capability (`needs`) is offered only
 * when some protocol in this build has it, and stays blank on rows whose
 * protocol lacks it — so the torrent phase makes Peers seen, Peers and Ratio
 * appear by giving a protocol those capabilities and the data, not by
 * touching the table.
 *
 * The layout the user chose (order, visibility, widths, sort) is persisted
 * per column id, below.
 */

import type { ReactNode } from 'react'
import type { MessageKey, T } from '../i18n'
import { bytes, dateTime, duration, percent, ratio, speed } from '../i18n/format'
import type { DownloadItem } from '../tauri/store'
import { downloadError } from '../app/errors'
import { FileKindIcon } from '../ui/FileKindIcon'
import { SegmentedProgress, type SegmentMode } from '../ui/SegmentedProgress'
import { SourceLabel } from '../ui/SourceLabel'
import { fileType, hasPriority, isRunning, PRIORITY_LABEL, shareRatio } from './downloads'
import { committedFraction } from './progress'
import { sourceText } from './source'
import { extractPercent, presentation, progressMode, securityOf, STATUS, transferStatusOf } from './status'
import { anyProtocolHas, hasCapability, PROTOCOLS, type Capability } from './transfer'
import { totalBytes } from './progress'

export type ColumnId =
  | 'name'
  | 'size'
  | 'progress'
  | 'status'
  | 'speed'
  | 'eta'
  | 'connections'
  | 'queue'
  | 'source'
  | 'added'
  | 'downloaded'
  | 'category'
  | 'network'
  | 'protocol'
  | 'destination'
  | 'fileType'
  | 'priority'
  | 'seeds'
  | 'peers'
  | 'ratio'

/** What a cell needs besides its row: names and settings from the Core. */
export interface CellContext {
  t: T
  locale: string
  queueName: (id: number) => string
  categoryName: (id: string) => string
  /** The connection ceiling in force, for the Connections tooltip. */
  ceiling: number
  singleConnection: boolean
}

export interface SortContext {
  queueName: (id: number) => string
  categoryName: (id: string) => string
  locale: string
}

export type SortKey = number | string

export interface ColumnDef {
  id: ColumnId
  title: MessageKey
  /** The full name, when the title is abbreviated to fit. */
  tip?: MessageKey
  /** Default width, CSS pixels. */
  width: number
  min: number
  max: number
  /** Numbers align to the end (and read LTR inside RTL text). */
  numeric?: boolean
  defaultVisible: boolean
  /** Offered only when a protocol has this capability; blank on rows without it. */
  needs?: Capability
  /** The value as plain text: tooltips, auto-size, and the default cell. */
  text: (d: DownloadItem, ctx: CellContext) => string
  sort: (d: DownloadItem, ctx: SortContext) => SortKey
  /** A cell richer than its text. */
  render?: (d: DownloadItem, ctx: CellContext) => ReactNode
  /** URLs and paths stay left to right in an RTL layout. */
  ltr?: boolean
  /** Extra room auto-size leaves beside the text (an icon). */
  pad?: number
  /** Its sort key moves with live progress (speed, bytes), so sorting by it re-sorts every frame. */
  live?: boolean
  /**
   * In a window too narrow for every column shown, the order in which it
   * steps aside (lowest first) so the essential ones stay readable. Absent:
   * it never does (Name, Progress, Status, Speed).
   */
  yields?: number
}

// ── cells ──────────────────────────────────────────────────────────────────

/** Segments in a table row's progress: the approved design's thirteen. */
export const TABLE_SEGMENTS = 13

/** "15 min 12 sec", from the Core's ETA (useful-byte speed), or empty. */
export const etaText = (d: DownloadItem, t: T, locale: string): string =>
  isRunning(d) && d.capture && !d.capture.end ? t('progress.live') : isRunning(d) && d.eta !== null ? duration(d.eta, t, locale) : ''

function statusTitle(d: DownloadItem, ctx: CellContext): string | undefined {
  if (d.error && (d.state === 'failed' || d.state === 'cancelled')) {
    const e = downloadError(d.error, ctx.t)
    return e.detail ? `${e.text}\n${e.detail}` : e.text
  }
  // Waiting to try again: when, which retry, and what went wrong last.
  if (d.waiting === 'retrying' || d.waiting === 'offline') {
    const when =
      d.waiting === 'offline' || d.retry?.next_at_unix_ms == null
        ? ctx.t('status.waitingReason.offline')
        : ctx.t('status.waitingReason.retryAt', { attempt: d.retry?.attempt ?? 1, time: dateTime(d.retry.next_at_unix_ms, ctx.locale) })
    return d.error ? `${when}
${downloadError(d.error, ctx.t).text}` : when
  }
  if (d.waiting === 'scheduled' && d.waitingUntil) return ctx.t('status.waitingReason.scheduledAt', { time: dateTime(d.waitingUntil, ctx.locale) })
  if (d.waiting === 'quota') {
    return d.waitingUntil ? ctx.t('status.waitingReason.quotaUntil', { time: dateTime(d.waitingUntil, ctx.locale) }) : ctx.t('status.waitingReason.quota')
  }
  if (d.waiting === 'credentials') {
    const why = ctx.t('status.waitingReason.credentials')
    return d.error ? `${why}\n${downloadError(d.error, ctx.t).text}` : why
  }
  // A magnet asking the swarm for its details: how many peers it has found,
  // so a search getting nowhere reads differently from one about to succeed.
  if (d.torrent && !d.debrid && transferStatusOf(d) === 'fetchingMetadata') {
    return `${ctx.t(STATUS.fetchingMetadata.label)} · ${ctx.t('torrent.peerCount', { connected: d.torrent.peers_connected, known: d.torrent.peers_known })}`
  }
  if (d.waiting === 'excluded_route') return ctx.t('status.waitingReason.excludedRoute')
  if (d.waiting === 'queue_full') return ctx.t('status.waitingReason.queueFull')
  if (d.waiting === 'queue_stopped') return ctx.t('status.waitingReason.queueStopped')
  if (d.waiting === 'global_limit') return ctx.t('status.waitingReason.globalLimit')
  if (d.meteredAvailable) return ctx.t('status.meteredAvailable')
  return undefined
}

/** The Core's committed fraction (`model/progress.ts`), 0 while it is unknown. */
const fraction = (d: DownloadItem): number => committedFraction(d) ?? 0

// ── the registry ───────────────────────────────────────────────────────────

/**
 * The width the default column set has to fit into.
 *
 * Derived rather than eyeballed. The main window opens at the width the
 * shell configures, the sidebar takes a fixed column of it, and the table
 * holds a scrollbar's width in reserve so that a list long enough to scroll
 * vertically does not push the last column off the edge. Each of these three
 * numbers lives in a different file and is owned by that file; `model.test`
 * reads all three and fails if one of them moves, which is the only way this
 * stays true rather than being true on the day it was measured.
 *
 * The default widths below add up to exactly `DEFAULT_TABLE_WIDTH`, and
 * `name` takes whatever is left over at any other size.
 */
export const DEFAULT_WINDOW_WIDTH = 1180 // src-tauri/tauri.conf.json — app.windows[main].width
export const SIDEBAR_WIDTH = 206 // styles/tokens.css — --sidebar-w
export const SCROLLBAR_WIDTH = 12 // styles/desktop.css — ::-webkit-scrollbar
export const DEFAULT_TABLE_WIDTH = DEFAULT_WINDOW_WIDTH - SIDEBAR_WIDTH - SCROLLBAR_WIDTH

// Columns shown beyond the defaults step aside before any default does.
const col = (c: Omit<ColumnDef, 'max'> & { max?: number }): ColumnDef => ({ max: 1200, ...(c.defaultVisible ? {} : { yields: 0 }), ...c })

export const COLUMNS: readonly ColumnDef[] = [
  col({
    id: 'name',
    title: 'column.name',
    // The flexible one: every other column is compact and this takes the
    // rest, so a wider window grows the name instead of leaving a gap.
    width: 224,
    min: 140,
    defaultVisible: true,
    pad: 48,
    text: (d) => d.name,
    sort: (d) => d.name,
    render: (d) => (
      <div className="cell name" title={d.name}>
        <span className="file-icon" aria-hidden="true"><FileKindIcon name={d.name} category={d.categoryId} /></span>
        <bdi className="truncate">{d.name}</bdi>
      </div>
    )
  }),
  col({ id: 'size', title: 'column.size', width: 84, min: 80, numeric: true, defaultVisible: true, yields: 2, text: (d, c) => (d.total ? totalBytes(d, c.locale) : '—'), sort: (d) => d.total ?? -1 }),
  col({
    id: 'progress',
    title: 'column.progress',
    live: true,
    width: 130,
    // Thirteen segments and their gaps, the percentage beside them.
    min: 128,
    defaultVisible: true,
    text: (d, c) => (d.total ? percent(fraction(d), c.locale) : ''),
    sort: (d) => fraction(d),
    render: (d, c) => {
      const mode = progressMode(d)
      // While a debrid provider is fetching something, the bar is its
      // progress and not the download's — which is zero, and would read as
      // stuck. The status column says whose progress it is.
      const remote = mode === 'remote'
      // And once a finished download is being extracted, the bar is the
      // extraction's — the download's own is full and would say nothing.
      // A third look, so the two are never mistaken for each other.
      const extract = mode === 'extract'
      const f = remote ? d.remotePercent ?? 0 : extract ? extractPercent(d) ?? 0 : fraction(d)
      const known = mode !== 'indeterminate'
      // A scan in progress or without a verdict does not make a finished
      // bar look broken; a threat does. Every other status draws committed
      // ranges in the one Volt yellow, finished or paused alike.
      const seg: SegmentMode = !known ? 'indeterminate' : remote ? 'remote' : extract ? 'extract' : securityOf(d) === 'threat' ? 'error' : 'normal'
      const shown = remote || extract || d.total || d.state === 'completed'
      return (
        <div className="cell progress">
          <SegmentedProgress
            fraction={known ? f : null}
            map={remote || extract ? null : d.rangeMap}
            segments={TABLE_SEGMENTS}
            mode={seg}
            live={isRunning(d)}
            label={remote ? c.t('status.preparingRemotely') : extract ? c.t('status.extracting') : c.t('column.progress')}
            valueText={shown ? percent(f, c.locale) : undefined}
          />
          <span className="pct num">{shown ? percent(f, c.locale) : '—'}</span>
        </div>
      )
    }
  }),
  col({
    id: 'status',
    title: 'column.status',
    // Room for the icon and "Waiting to retry", the longest common status;
    // "Downloading" still fits the minimum, which narrower saved widths grow to.
    width: 138,
    min: 116,
    defaultVisible: true,
    pad: 34,
    // Transfer first, then what the scan says: "Completed · Not verified",
    // never "Not verified" in Completed's place.
    text: (d, c) => {
      const sec = securityOf(d)
      const main = c.t(STATUS[transferStatusOf(d)].label)
      return sec ? `${main} · ${c.t(STATUS[sec].label)}` : main
    },
    sort: (d) => presentation(d).order,
    render: (d, c) => {
      const s = STATUS[transferStatusOf(d)]
      const sec = securityOf(d)
      const Icon = s.icon
      const Sec = sec ? STATUS[sec].icon : null
      return (
        <div className={'cell status tone-' + s.tone} data-status={s.key} title={statusTitle(d, c) ?? (sec ? `${c.t(s.label)} · ${c.t(STATUS[sec].label)}` : undefined)}>
          <Icon className="st-icon" size={16} aria-hidden="true" />
          <span className="truncate">{c.t(s.label)}</span>
          {sec && Sec && (
            <span className={'sec-badge tone-' + STATUS[sec].tone}>
              <Sec size={14} aria-hidden="true" />
              <span className="truncate">{c.t(STATUS[sec].label)}</span>
            </span>
          )}
          {d.meteredAvailable && <span className="note" aria-hidden="true">•</span>}
        </div>
      )
    }
  }),
  col({ id: 'speed', title: 'column.speed', live: true, width: 90, min: 80, numeric: true, defaultVisible: true, text: (d, c) => (isRunning(d) ? speed(d.speed, c.locale) : '—'), sort: (d) => d.speed }),
  col({ id: 'eta', title: 'column.eta', live: true, width: 104, min: 80, numeric: true, defaultVisible: true, yields: 3, text: (d, c) => etaText(d, c.t, c.locale) || '—', sort: (d) => d.eta ?? Number.MAX_SAFE_INTEGER }),
  col({
    id: 'connections',
    title: 'column.connections',
    tip: 'column.connectionsFull',
    live: true,
    width: 56,
    min: 46,
    numeric: true,
    defaultVisible: false,
    needs: 'connections',
    text: (d) => (isRunning(d) && d.boost ? String(d.boost.active_connections) : ''),
    sort: (d) => d.boost?.active_connections ?? 0,
    render: (d, c) => {
      const running = isRunning(d)
      const title = c.singleConnection ? c.t('column.connectionsTip.single') : c.t('column.connectionsTip.adaptive', { limit: c.ceiling })
      return (
        <div className="cell num end" title={running ? title : undefined}>
          {running && d.boost ? d.boost.active_connections : ''}
        </div>
      )
    }
  }),
  // A fresh list shows what the approved design shows — name, size,
  // progress, status, speed, time left and source; connections, queue and
  // the rest are a right-click away.
  col({ id: 'queue', title: 'column.queue', width: 62, min: 58, defaultVisible: false, text: (d, c) => c.queueName(d.queueId), sort: (d, c) => c.queueName(d.queueId) }),
  // Who serves it and how that source is doing, as the Core presents it
  // (`model/source`): never the address, never a token.
  col({
    id: 'source',
    title: 'column.source',
    width: 192,
    min: 90,
    defaultVisible: true,
    yields: 1,
    live: true,
    text: (d, c) => sourceText(d.sourceView, c.t),
    // By who serves it, then how it is doing: the same order in every language.
    sort: (d) => `${d.sourceView.label ?? `~${d.sourceView.origin}`}\u0000${d.sourceView.health}`,
    render: (d) => (
      <div className="cell source">
        <SourceLabel source={d.sourceView} scoped />
      </div>
    )
  }),
  // The Core numbers downloads in creation order; its timestamps are whole
  // seconds, so a batch would otherwise tie and keep the wrong order.
  col({ id: 'added', title: 'column.added', width: 128, min: 90, defaultVisible: false, text: (d, c) => dateTime(d.addedAt, c.locale), sort: (d) => d.id }),
  col({ id: 'downloaded', title: 'column.downloaded', live: true, width: 96, min: 64, numeric: true, defaultVisible: false, text: (d, c) => (d.done ? bytes(d.done, c.locale) : ''), sort: (d) => d.done }),
  col({ id: 'category', title: 'column.category', width: 100, min: 64, defaultVisible: false, text: (d, c) => c.categoryName(d.categoryId), sort: (d, c) => c.categoryName(d.categoryId) }),
  col({
    id: 'network',
    title: 'column.network',
    live: true,
    width: 140,
    min: 80,
    defaultVisible: false,
    needs: 'multiLink',
    text: (d) => d.sources.filter((s) => s.speed > 0).map((s) => s.name).join(' + '),
    sort: (d) => d.sources.filter((s) => s.speed > 0).length
  }),
  col({ id: 'protocol', title: 'column.protocol', width: 72, min: 52, defaultVisible: false, text: (d, c) => c.t(PROTOCOLS[d.protocol].label), sort: (d) => d.protocol }),
  col({ id: 'destination', title: 'column.destination', width: 240, min: 100, defaultVisible: false, ltr: true, text: (d) => d.destination, sort: (d) => d.destination }),
  col({ id: 'fileType', title: 'column.fileType', width: 64, min: 48, defaultVisible: false, text: (d) => fileType(d.name), sort: (d) => fileType(d.name) }),
  col({
    id: 'priority',
    title: 'priority.label',
    width: 76,
    min: 56,
    defaultVisible: false,
    needs: 'priority',
    text: (d, c) => (hasPriority(d) ? c.t(PRIORITY_LABEL[d.priority]) : ''),
    sort: (d) => (d.priority === 'high' ? 3 : d.priority === 'low' ? 1 : 2)
  }),
  // A torrent's own columns: the peers the swarm has offered at all, and those
  // connected now. The engine knows which connected peers are seeds, but the
  // progress events do not carry it (telemetry contract E-1), so there is no
  // Seeds column until they do. The id stays `seeds` so layouts saved before
  // it was renamed keep their place and width.
  col({ id: 'seeds', title: 'column.peersSeen', live: true, width: 64, min: 44, numeric: true, defaultVisible: false, needs: 'peers', text: (d) => (d.torrent ? String(d.torrent.peers_known) : ''), sort: (d) => d.torrent?.peers_known ?? 0 }),
  col({ id: 'peers', title: 'column.peers', live: true, width: 64, min: 44, numeric: true, defaultVisible: false, needs: 'peers', text: (d) => (d.torrent ? String(d.torrent.peers_connected) : ''), sort: (d) => d.torrent?.peers_connected ?? 0 }),
  col({ id: 'ratio', title: 'column.ratio', live: true, width: 64, min: 44, numeric: true, defaultVisible: false, needs: 'upload', text: (d, c) => (d.torrent ? ratio(shareRatio(d), c.locale) : ''), sort: (d) => shareRatio(d) })
]

/** Columns worth offering in this build: no capability needed, or some protocol has it. */
export const availableColumns = (): ColumnDef[] => COLUMNS.filter((c) => !c.needs || anyProtocolHas(c.needs))

export const columnDef = (id: ColumnId): ColumnDef => COLUMNS.find((c) => c.id === id)!

/** Whether a column says anything about this row. */
export const appliesTo = (c: ColumnDef, d: DownloadItem): boolean => !c.needs || hasCapability(d, c.needs)

/** A cell's text, blank where the column does not apply. */
export function cellText(d: DownloadItem, id: ColumnId, ctx: CellContext): string {
  const c = columnDef(id)
  return appliesTo(c, d) ? c.text(d, ctx) : ''
}

/** The cell's content. */
export function renderCell(d: DownloadItem, c: ColumnDef, ctx: CellContext): ReactNode {
  if (!appliesTo(c, d)) return <div className="cell" />
  if (c.render) return c.render(d, ctx)
  const text = c.text(d, ctx)
  return (
    <div className={'cell' + (c.numeric ? ' num end' : '')} title={text || undefined}>
      <span className="truncate" dir={c.numeric || c.ltr ? 'ltr' : undefined}>{text}</span>
    </div>
  )
}

// ── the persisted layout ───────────────────────────────────────────────────

export type SortDir = 'asc' | 'desc'

export interface TableLayout {
  /** Every available column, in display order. */
  order: ColumnId[]
  hidden: ColumnId[]
  widths: Partial<Record<ColumnId, number>>
  sort: { column: ColumnId; dir: SortDir } | null
  /** Columns this layout has seen, so a column added later gets its default visibility. */
  known: ColumnId[]
}

export const LAYOUT_KEY = 'voltget.table.v1'
/** Column widths written by the previous (dashboard) list. */
export const LEGACY_WIDTHS_KEY = 'voltget.cols.v2'

export function defaultLayout(): TableLayout {
  const cols = availableColumns()
  return {
    order: cols.map((c) => c.id),
    hidden: cols.filter((c) => !c.defaultVisible).map((c) => c.id),
    widths: {},
    sort: { column: 'added', dir: 'desc' },
    known: cols.map((c) => c.id)
  }
}

type Storage = Pick<globalThis.Storage, 'getItem' | 'setItem' | 'removeItem'>

function safeGet(s: Storage, k: string): string | null {
  try {
    return s.getItem(k)
  } catch {
    return null
  }
}

/**
 * Load the layout, repairing whatever is stored. The previous list's column
 * widths (`voltget.cols.v2`: name, size, pct, speed, eta, status) are carried
 * over once, so a user who sized those columns keeps their sizes.
 */
export function loadLayout(storage: Storage): TableLayout {
  const base = defaultLayout()
  let stored: Partial<TableLayout> | null = null
  try {
    stored = JSON.parse(safeGet(storage, LAYOUT_KEY) ?? 'null') as Partial<TableLayout> | null
  } catch {
    stored = null
  }
  if (!stored) {
    const legacy = migrateLegacyWidths(storage)
    return legacy ? { ...base, widths: legacy } : base
  }
  const valid = new Set(base.order)
  const known = new Set((stored.known ?? []).filter((c) => valid.has(c)))
  const order = (stored.order ?? []).filter((c, i, a) => valid.has(c) && a.indexOf(c) === i)
  for (const c of base.order) if (!order.includes(c)) order.push(c)
  const hidden = new Set((stored.hidden ?? []).filter((c) => valid.has(c)))
  // A column this layout has never seen takes its default visibility.
  for (const c of base.order) if (!known.has(c) && base.hidden.includes(c)) hidden.add(c)
  hidden.delete('name')
  const widths: Partial<Record<ColumnId, number>> = {}
  for (const [k, v] of Object.entries(stored.widths ?? {})) {
    const def = COLUMNS.find((c) => c.id === k)
    if (def && valid.has(def.id) && typeof v === 'number' && Number.isFinite(v)) widths[def.id] = Math.max(def.min, Math.min(def.max, Math.round(v)))
  }
  const sort = stored.sort && valid.has(stored.sort.column) && (stored.sort.dir === 'asc' || stored.sort.dir === 'desc') ? stored.sort : base.sort
  return { order, hidden: [...hidden], widths, sort, known: base.order }
}

function migrateLegacyWidths(storage: Storage): Partial<Record<ColumnId, number>> | null {
  let raw: Record<string, unknown>
  try {
    raw = JSON.parse(safeGet(storage, LEGACY_WIDTHS_KEY) ?? 'null') as Record<string, unknown>
  } catch {
    return null
  }
  if (!raw || typeof raw !== 'object') return null
  const map: Record<string, ColumnId> = { name: 'name', size: 'size', pct: 'progress', speed: 'speed', eta: 'eta', status: 'status' }
  const out: Partial<Record<ColumnId, number>> = {}
  for (const [k, v] of Object.entries(raw)) {
    const id = map[k]
    if (id && typeof v === 'number' && Number.isFinite(v)) out[id] = Math.max(columnDef(id).min, Math.round(v))
  }
  // The old list's percentage column was narrow; a progress bar needs room.
  if (out.progress !== undefined) out.progress = Math.max(out.progress, columnDef('progress').width)
  return Object.keys(out).length ? out : null
}

export function saveLayout(storage: Storage, layout: TableLayout): void {
  try {
    storage.setItem(LAYOUT_KEY, JSON.stringify(layout))
  } catch {
    /* storage unavailable: the layout lasts for this session */
  }
}

export const visibleColumns = (l: TableLayout): ColumnDef[] =>
  l.order.filter((c) => !l.hidden.includes(c)).map(columnDef)

export const widthOf = (l: TableLayout, id: ColumnId): number => l.widths[id] ?? columnDef(id).width

/** How far one keyboard step resizes a column from its header (Ctrl+arrow). */
export const RESIZE_STEP = 16
/** One step on a focused resize grip: finer, as a splitter's arrows are. */
export const GRIP_STEP = 4

/** `id` set to `width`, kept within its column's bounds. */
export function withWidth(l: TableLayout, id: ColumnId, width: number): TableLayout {
  const def = columnDef(id)
  return { ...l, widths: { ...l.widths, [id]: Math.max(def.min, Math.min(def.max, Math.round(width))) } }
}

/**
 * `id` moved one place among the visible columns: `by` -1 towards the
 * first, +1 towards the last. What dragging a header does, for the
 * keyboard. The name stays first, as it does for a drag.
 */
export function moveColumn(l: TableLayout, id: ColumnId, by: -1 | 1): TableLayout {
  const shown = visibleColumns(l).map((c) => c.id)
  const at = shown.indexOf(id)
  const past = shown[at + by]
  if (at < 0 || id === 'name' || past === undefined || past === 'name') return l
  const order = l.order.filter((c) => c !== id)
  order.splice(order.indexOf(past) + (by > 0 ? 1 : 0), 0, id)
  return { ...l, order }
}

/**
 * What each visible column is actually drawn at, for a table this wide.
 *
 * `name` is the flexible column and takes whatever the compact ones leave,
 * down to its own minimum:
 *
 * * at the default window size the defaults already add up to the space
 *   available, so nothing is clipped and nothing has to give;
 * * a wider window grows the name rather than leaving a gap at the end;
 * * a window too narrow even for the minimums keeps them and lets the table
 *   scroll sideways, which is the readable failure rather than the tidy one.
 *
 * Once the user has sized the name by hand it stops flexing. Their width is
 * a decision, and re-deriving it on every window change would quietly undo
 * it; if that makes the row wider than the window, the table scrolls.
 */
export function layoutWidths(cols: readonly ColumnDef[], layout: TableLayout, tableWidth: number, headerFloor?: (c: ColumnDef) => number): number[] {
  // The defaults are English widths. A column the user has not sized is drawn
  // at least as wide as its own header in the language in use, so a longer
  // title is not cut off out of the box; the name gives up the difference.
  // A width the user chose is theirs, narrower than its title or not.
  const w = cols.map((c) => {
    if (layout.widths[c.id] !== undefined || c.id === 'name' || !headerFloor) return widthOf(layout, c.id)
    return Math.max(c.width, Math.min(c.max, Math.ceil(headerFloor(c))))
  })
  const flex = cols.findIndex((c) => c.id === 'name')
  if (flex < 0 || layout.widths.name !== undefined) return w
  const rest = (): number => w.reduce((a, b) => a + b, 0) - w[flex]
  // A narrower window: the columns nobody sized give up room first, in
  // proportion and down to their own minimums, before the name is cut
  // below a comfortable width. Only then does the name shrink to its
  // minimum, and only past that does the table scroll.
  const want = Math.max(columnDef('name').min, NAME_COMFORT)
  const short = want - (tableWidth - rest())
  // Never below a column's own header (in the language in use): a title
  // given its room above is not cut again here; the name gives way instead.
  const floorOf = (c: ColumnDef): number => (headerFloor ? Math.max(c.min, Math.min(c.max, Math.ceil(headerFloor(c)))) : c.min)
  if (short > 0) {
    const room = cols.map((c, i) => (i !== flex && layout.widths[c.id] === undefined ? Math.max(0, w[i] - floorOf(c)) : 0))
    const total = room.reduce((a, b) => a + b, 0)
    if (total > 0) {
      const f = Math.min(1, short / total)
      room.forEach((r, i) => {
        // Down, never up: the name gets at least what it was promised.
        if (r > 0) w[i] = Math.max(floorOf(cols[i]), Math.floor(w[i] - r * f))
      })
    }
  }
  w[flex] = Math.max(columnDef('name').min, tableWidth - rest())
  return w
}

/** The name's width below which the other columns give up room for it first. */
export const NAME_COMFORT = 172

/**
 * The columns drawn at this width: the ones the layout shows, less — only
 * while the table is too narrow for all of them at a readable width — those
 * that step aside first (`yields`): extra columns, then Source, Size and
 * Time left. Name, Progress, Status and Speed always stay. A column the user
 * sized by hand is theirs and stays too. Nothing leaves the layout itself,
 * so widening the window brings every one back.
 */
export function fittedColumns(cols: readonly ColumnDef[], layout: TableLayout, tableWidth: number, headerFloor?: (c: ColumnDef) => number): ColumnDef[] {
  // Readable: half-way between a column's default and its minimum, and never
  // narrower than its own header in the language in use (German's are long).
  const room = (c: ColumnDef): number =>
    c.id === 'name' ? NAME_COMFORT : layout.widths[c.id] ?? Math.max((c.width + c.min) / 2, headerFloor ? Math.min(c.max, headerFloor(c)) : 0)
  const need = (list: readonly ColumnDef[]): number => list.reduce((a, c) => a + room(c), 0)
  let list = [...cols]
  const order = cols.filter((c) => c.yields !== undefined && layout.widths[c.id] === undefined).sort((a, b) => a.yields! - b.yields!)
  for (const c of order) {
    if (need(list) <= tableWidth) break
    list = list.filter((x) => x !== c)
  }
  return list
}

// ── sorting ────────────────────────────────────────────────────────────────

/** A stable sort: ties keep the Core's order (creation order). */
export function sortDownloads(list: readonly DownloadItem[], sort: TableLayout['sort'], ctx: SortContext): DownloadItem[] {
  if (!sort) return [...list]
  const collator = new Intl.Collator(ctx.locale, { numeric: true, sensitivity: 'base' })
  const sign = sort.dir === 'asc' ? 1 : -1
  const c = columnDef(sort.column)
  return list
    .map((d, i) => ({ d, i, k: c.sort(d, ctx) }))
    .sort((a, b) => {
      const r = typeof a.k === 'string' || typeof b.k === 'string' ? collator.compare(String(a.k), String(b.k)) : (a.k as number) - (b.k as number)
      return r !== 0 ? r * sign : a.i - b.i
    })
    .map((x) => x.d)
}
