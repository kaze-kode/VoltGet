// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The download table: the main window's reason to exist.
 *
 * * Virtualised: only the rows in view (plus a small overscan) are in the
 *   DOM, so ten thousand downloads scroll like ten.
 * * Rows are memoised on their download object; the store replaces only the
 *   object a progress event is about, so a speed update re-renders one row.
 * * Header: click sorts, drag the edge resizes (double-click auto-sizes),
 *   drag a header reorders, right-click chooses columns.
 * * Keyboard, in the list: arrows, Home/End, PageUp/PageDown with Shift and
 *   Ctrl, Ctrl+A, Enter, Delete, Space, the context-menu key and Shift+F10;
 *   Left/Right move from cell to cell (mirrored right to left).
 * * Keyboard, on the header (one tab stop): Left/Right and Home/End move
 *   between columns, Enter/Space sort, Ctrl+Left/Right narrow or widen,
 *   Ctrl+Shift+Left/Right move the column, Ctrl+plus fits it to its
 *   contents, Down goes to the list, Shift+F10 chooses columns — the
 *   keyboard's way to resize. A column's grip is the pointer's: dragged, it
 *   resizes, and the width is stored once, when the drag ends (GUI-042);
 *   once clicked it also takes the arrows, Home/End and Enter.
 * * Rows can be dragged onto a queue in the sidebar.
 */

import { memo, useCallback, useLayoutEffect, useMemo, useRef, useState, type CSSProperties, type ReactNode } from 'react'
import { ArrowDown, ArrowUp } from 'lucide-react'
import { useI18n, type T } from '../i18n'
import { cellText, columnDef, fittedColumns, GRIP_STEP, layoutWidths, moveColumn, renderCell, RESIZE_STEP, visibleColumns, widthOf, withWidth, type CellContext, type ColumnDef, type ColumnId, type TableLayout } from '../model/columns'
import { navigate, toggleFocused, type NavKey, type Selection } from '../model/selection'
import type { DownloadItem } from '../tauri/store'
import { useFontsVersion } from '../ui/useOverflowLevel'

export const ROW_HEIGHT = { normal: 37, compact: 32 } as const
const OVERSCAN = 8
export const DRAG_MIME = 'application/x-voltget-downloads'

export interface TableProps {
  rows: readonly DownloadItem[]
  layout: TableLayout
  onLayout: (l: TableLayout) => void
  /** While a column is dragged wider or narrower: shown, not yet stored. */
  onLayoutLive?: (l: TableLayout) => void
  /** The pointer came over the list, or left it (a live sort holds still meanwhile). */
  onHover?: (inside: boolean) => void
  selection: Selection
  onSelection: (s: Selection) => void
  onRowClick: (id: number, mods: { ctrl: boolean; shift: boolean }) => void
  onRowMenu: (at: { x: number; y: number }, id: number | null) => void
  onHeaderMenu: (at: { x: number; y: number }) => void
  onPrimary: (d: DownloadItem) => void
  /** A key the list did not handle itself: true if it ran a command. */
  onKey: (e: React.KeyboardEvent) => boolean
  ctx: CellContext
  density: 'normal' | 'compact'
  loading: boolean
  /** While loading: why the list could not be read, and how to ask again (GUI-029). */
  loadError?: string | null
  onRetry?: () => void
  empty: ReactNode
}

interface RowProps {
  d: DownloadItem
  index: number
  top: number
  selected: boolean
  focused: boolean
  /** The cell the keyboard is on, in this row only. */
  focusedCol: ColumnId | null
  columns: ColumnDef[]
  template: string
  ctx: CellContext
  onClick: (id: number, mods: { ctrl: boolean; shift: boolean }) => void
  onMenu: (at: { x: number; y: number }, id: number) => void
  onPrimary: (d: DownloadItem) => void
  dragIds: (id: number) => number[]
}

const Row = memo(function Row({ d, index, top, selected, focused, focusedCol, columns, template, ctx, onClick, onMenu, onPrimary, dragIds }: RowProps) {
  // A plain press on a row that is already selected may be the start of a
  // drag of the whole selection (to a queue): as in Explorer, the selection
  // narrows to this row on release, and only if no drag began.
  const pending = useRef(false)
  return (
    <div
      role="row"
      aria-rowindex={index + 2}
      aria-selected={selected}
      id={`row-${d.id}`}
      className={'row' + (selected ? ' selected' : '') + (focused ? ' focused' : '') + (index % 2 ? ' odd' : '')}
      style={{ top, gridTemplateColumns: template } as CSSProperties}
      draggable
      onDragStart={(e) => {
        pending.current = false
        e.dataTransfer.setData(DRAG_MIME, JSON.stringify(dragIds(d.id)))
        e.dataTransfer.effectAllowed = 'move'
      }}
      onMouseDown={(e) => {
        if (e.button !== 0) return
        const mods = { ctrl: e.ctrlKey || e.metaKey, shift: e.shiftKey }
        if (selected && !mods.ctrl && !mods.shift) {
          pending.current = true
          return
        }
        onClick(d.id, mods)
      }}
      onMouseUp={(e) => {
        if (e.button !== 0 || !pending.current) return
        pending.current = false
        onClick(d.id, { ctrl: false, shift: false })
      }}
      // A control inside a row keeps its own double-click.
      onDoubleClick={(e) => {
        if ((e.target as HTMLElement).closest?.('button, input, select, textarea, a, [role="checkbox"]')) return
        onPrimary(d)
      }}
      onContextMenu={(e) => {
        e.preventDefault()
        onMenu({ x: e.clientX, y: e.clientY }, d.id)
      }}
    >
      {columns.map((c, k) => (
        <div role="gridcell" key={c.id} id={`cell-${d.id}-${c.id}`} aria-colindex={k + 1} className={'gc' + (focusedCol === c.id ? ' cell-focused' : '')}>
          {renderCell(d, c, ctx)}
        </div>
      ))}
    </div>
  )
})

let measureCtx: CanvasRenderingContext2D | null = null
function textWidth(text: string, font: string): number {
  measureCtx ??= document.createElement('canvas').getContext('2d')
  if (!measureCtx) return text.length * 7
  measureCtx.font = font
  return measureCtx.measureText(text).width
}

/**
 * The row height in force: CSS decides it (density, and a little more for
 * scripts that need it), and virtualisation must agree with CSS exactly.
 */
function useRowHeight(density: 'normal' | 'compact', locale: string): number {
  const [h, setH] = useState<number>(ROW_HEIGHT[density])
  useLayoutEffect(() => {
    const v = parseFloat(getComputedStyle(document.documentElement).getPropertyValue('--row-h'))
    setH(v > 0 ? v : ROW_HEIGHT[density])
  }, [density, locale])
  return h
}

export function DownloadTable(props: TableProps): JSX.Element {
  const { rows, layout, onLayout, selection, onSelection, ctx, density } = props
  const { t, locale } = useI18n()
  const rowH = useRowHeight(density, locale)
  const scroller = useRef<HTMLDivElement>(null)
  const [viewport, setViewport] = useState({ top: 0, height: 600, width: 1000 })
  // What fits: in a narrow window, the columns that step aside first do.
  const [headerFont, setHeaderFont] = useState('600 12px sans-serif')
  // Measured again once the web font is in: the same font string measures
  // in the fallback font until then (GUI-022).
  const fonts = useFontsVersion()
  const headerFloor = useMemo(() => (c: ColumnDef): number => textWidth(t(c.title), headerFont) + 18, [t, headerFont, fonts]) // eslint-disable-line react-hooks/exhaustive-deps
  const cols = useMemo(() => fittedColumns(visibleColumns(layout), layout, viewport.width, headerFloor), [layout, viewport.width, headerFloor])

  useLayoutEffect(() => {
    const el = scroller.current
    if (!el) return
    const measure = (): void => setViewport((v) => ({ ...v, height: el.clientHeight, width: el.clientWidth }))
    measure()
    const ro = typeof ResizeObserver !== 'undefined' ? new ResizeObserver(measure) : null
    ro?.observe(el)
    return () => ro?.disconnect()
  }, [])

  // A header's own text, in its own font, plus the label's padding and the
  // cell border: the least a column not sized by hand is drawn at. The font
  // is read from a rendered header once there is one, and again when the
  // language or the density changes it.
  useLayoutEffect(() => {
    const label = scroller.current?.querySelector('.th-label')
    if (!label) return
    // Built from its parts: the `font` shorthand can read back empty, and a
    // canvas given an unusable font silently measures in 10 px sans-serif.
    const cs = getComputedStyle(label)
    setHeaderFont(`${cs.fontWeight} ${cs.fontSize} ${cs.fontFamily}`)
  }, [locale, density])
  const widths = useMemo(() => layoutWidths(cols, layout, viewport.width, headerFloor), [cols, layout, viewport.width, headerFloor])
  const template = useMemo(() => widths.map((w) => `${w}px`).join(' '), [widths])
  const totalWidth = widths.reduce((a, b) => a + b, 0)

  const order = useMemo(() => rows.map((r) => r.id), [rows])
  const first = Math.max(0, Math.floor(viewport.top / rowH) - OVERSCAN)
  const last = Math.min(rows.length, Math.ceil((viewport.top + viewport.height) / rowH) + OVERSCAN)
  const page = Math.max(1, Math.floor(viewport.height / rowH) - 1)

  const selectionRef = useRef(selection)
  selectionRef.current = selection
  const dragIds = useCallback((id: number) => (selectionRef.current.ids.has(id) ? [...selectionRef.current.ids] : [id]), [])

  const scrollTo = (id: number): void => {
    const el = scroller.current
    const i = order.indexOf(id)
    if (!el || i < 0) return
    const top = i * rowH
    const header = rowH
    if (top < el.scrollTop) el.scrollTop = top
    else if (top + rowH > el.scrollTop + el.clientHeight - header) el.scrollTop = top + rowH - el.clientHeight + header
  }

  // The cell the keyboard is on, when it has moved into the row with
  // Left/Right; null while the list is navigated by row.
  const [cellColumn, setCellColumn] = useState<ColumnId | null>(null)
  const cellCol = cellColumn !== null && cols.some((c) => c.id === cellColumn) ? cellColumn : null
  const rtl = (): boolean => document.documentElement.dir === 'rtl'

  const onKeyDown = (e: React.KeyboardEvent): void => {
    // The header has keys of its own; nothing it does not handle is a list key.
    if ((e.target as HTMLElement).closest?.('.thead')) return
    if ((e.key === 'ArrowLeft' || e.key === 'ArrowRight') && !e.ctrlKey && !e.altKey && !e.shiftKey && !e.metaKey && rows.length > 0) {
      // Towards later columns: Right, or Left when the table runs right to left.
      const later = (e.key === 'ArrowRight') !== rtl()
      const at = cellCol === null ? -1 : cols.findIndex((c) => c.id === cellCol)
      const next = at + (later ? 1 : -1)
      if (at >= 0 || later) {
        const id = next < 0 ? null : cols[Math.min(next, cols.length - 1)].id
        setCellColumn(id)
        if (selection.focus === null) onSelection(navigate(selection, 'Home', { shift: false, ctrl: false }, order, page))
        const rowId = selection.focus ?? order[0]
        if (id !== null) document.getElementById(`cell-${rowId}-${id}`)?.scrollIntoView?.({ block: 'nearest', inline: 'nearest' })
      }
      e.preventDefault()
      return
    }
    const nav: NavKey[] = ['ArrowUp', 'ArrowDown', 'Home', 'End', 'PageUp', 'PageDown']
    if ((nav as string[]).includes(e.key)) {
      const next = navigate(selection, e.key as NavKey, { shift: e.shiftKey, ctrl: e.ctrlKey }, order, page)
      onSelection(next)
      if (next.focus !== null) scrollTo(next.focus)
      e.preventDefault()
      return
    }
    // Ctrl+Space: the focused row in or out of the selection.
    if (e.key === ' ' && (e.ctrlKey || e.metaKey) && !e.shiftKey && !e.altKey) {
      onSelection(toggleFocused(selection))
      e.preventDefault()
      return
    }
    const focused = selection.focus !== null ? rows.find((r) => r.id === selection.focus) : undefined
    if (e.key === 'Enter' && !e.altKey && !e.ctrlKey && focused) {
      props.onPrimary(focused)
      e.preventDefault()
    } else if (e.key === 'ContextMenu' || (e.key === 'F10' && e.shiftKey)) {
      const id = selection.focus ?? [...selection.ids][0] ?? null
      const row = id !== null ? document.getElementById(`row-${id}`) : null
      const r = row?.getBoundingClientRect() ?? scroller.current?.getBoundingClientRect()
      if (r) props.onRowMenu({ x: r.left + 24, y: r.top + (row ? r.height : 24) }, id)
      e.preventDefault()
    } else if (props.onKey(e)) {
      // Delete, Shift+Delete, Space, Alt+Enter: the command registry's table shortcuts.
      e.preventDefault()
    }
  }

  // ── header interactions ─────────────────────────────────────────────────
  const setSort = (id: ColumnId): void => {
    const cur = layout.sort
    const dir = cur?.column === id ? (cur.dir === 'asc' ? 'desc' : 'asc') : columnDef(id).numeric || id === 'added' ? 'desc' : 'asc'
    onLayout({ ...layout, sort: { column: id, dir } })
  }

  const autoSize = useCallback(
    (id: ColumnId, base: TableLayout = layout): TableLayout => {
      const el = scroller.current
      const font = el ? getComputedStyle(el).font : '13px sans-serif'
      return { ...base, widths: { ...base.widths, [id]: fittedWidth(columnDef(id), rows, ctx, t, font) } }
    },
    [layout, rows, ctx, t]
  )

  // ── the header from the keyboard ────────────────────────────────────────
  // One tab stop: the column last moved to, else the first.
  const [headerColumn, setHeaderColumn] = useState<ColumnId | null>(null)
  const headerStop = cols.some((c) => c.id === headerColumn) ? headerColumn : (cols[0]?.id ?? null)
  const headerButtons = useRef(new Map<ColumnId, HTMLButtonElement>())
  const refocusHeader = useRef<ColumnId | null>(null)
  const focusHeader = (id: ColumnId): void => {
    setHeaderColumn(id)
    headerButtons.current.get(id)?.focus()
  }
  // A column moved from the keyboard moves its button in the page, which
  // loses focus; it is given back once the new order is drawn.
  useLayoutEffect(() => {
    const id = refocusHeader.current
    if (id === null) return
    refocusHeader.current = null
    headerButtons.current.get(id)?.focus()
  }, [layout])

  /** A column's drawn width: the name flexes, so its layout width is not it. */
  const drawnWidth = (id: ColumnId): number => {
    const i = cols.findIndex((c) => c.id === id)
    return i >= 0 ? widths[i] : widthOf(layout, id)
  }

  const onHeaderKey = (c: ColumnDef, e: React.KeyboardEvent<HTMLButtonElement>): void => {
    const i = cols.findIndex((x) => x.id === c.id)
    let handled = true
    if ((e.key === 'ArrowLeft' || e.key === 'ArrowRight') && !e.altKey && !e.metaKey) {
      const later = (e.key === 'ArrowRight') !== rtl()
      if (e.ctrlKey && e.shiftKey) {
        const moved = moveColumn(layout, c.id, later ? 1 : -1)
        if (moved !== layout) {
          refocusHeader.current = c.id
          onLayout(moved)
        }
      } else if (e.ctrlKey) {
        // The grip is at the column's far edge: the arrow towards it widens.
        onLayout(withWidth(layout, c.id, drawnWidth(c.id) + (later ? RESIZE_STEP : -RESIZE_STEP)))
      } else if (!e.shiftKey) {
        const to = cols[i + (later ? 1 : -1)]
        if (to) focusHeader(to.id)
      } else {
        handled = false
      }
    } else if ((e.key === 'Home' || e.key === 'End') && !e.ctrlKey && !e.altKey) {
      const to = e.key === 'Home' ? cols[0] : cols[cols.length - 1]
      if (to) focusHeader(to.id)
    } else if (e.key === 'ArrowDown' && !e.ctrlKey && !e.altKey) {
      scroller.current?.focus()
      if (selection.focus === null && order.length > 0) onSelection(navigate(selection, 'Home', { shift: false, ctrl: false }, order, page))
    } else if (e.ctrlKey && !e.altKey && (e.key === '+' || e.key === '=' || e.code === 'NumpadAdd')) {
      onLayout(autoSize(c.id))
    } else if (e.key === 'ContextMenu' || (e.key === 'F10' && e.shiftKey)) {
      const r = e.currentTarget.getBoundingClientRect()
      props.onHeaderMenu({ x: r.left + 8, y: r.bottom })
    } else {
      handled = false
    }
    if (handled) {
      e.preventDefault()
      e.stopPropagation()
    }
  }

  /** A focused grip: the window-splitter keys (WAI-ARIA). */
  const onGripKey = (c: ColumnDef, e: React.KeyboardEvent<HTMLSpanElement>): void => {
    let next: TableLayout | null = null
    if (e.key === 'ArrowLeft' || e.key === 'ArrowRight') {
      const later = (e.key === 'ArrowRight') !== rtl()
      const step = e.ctrlKey ? RESIZE_STEP : GRIP_STEP
      next = withWidth(layout, c.id, drawnWidth(c.id) + (later ? step : -step))
    } else if (e.key === 'Home') {
      next = withWidth(layout, c.id, c.min)
    } else if (e.key === 'End') {
      next = withWidth(layout, c.id, c.max)
    } else if (e.key === 'Enter') {
      next = autoSize(c.id)
    }
    if (next) {
      onLayout(next)
      e.preventDefault()
      e.stopPropagation()
    }
  }

  const startResize = (id: ColumnId, e: React.PointerEvent): void => {
    e.preventDefault()
    e.stopPropagation()
    const x0 = e.clientX
    const w0 = widthOf(layout, id)
    const def = columnDef(id)
    const dir = document.documentElement.dir === 'rtl' ? -1 : 1
    let latest = layout
    const live = props.onLayoutLive ?? onLayout
    const move = (ev: PointerEvent): void => {
      latest = { ...layout, widths: { ...layout.widths, [id]: Math.max(def.min, Math.min(def.max, Math.round(w0 + (ev.clientX - x0) * dir))) } }
      live(latest)
    }
    const up = (): void => {
      window.removeEventListener('pointermove', move)
      window.removeEventListener('pointerup', up)
      onLayout(latest)
    }
    window.addEventListener('pointermove', move)
    window.addEventListener('pointerup', up)
  }

  const [dragCol, setDragCol] = useState<ColumnId | null>(null)
  const dropOn = (target: ColumnId): void => {
    if (!dragCol || dragCol === target || target === 'name') return
    const order = layout.order.filter((c) => c !== dragCol)
    order.splice(order.indexOf(target), 0, dragCol)
    onLayout({ ...layout, order })
    setDragCol(null)
  }

  const focusedId = selection.focus
  const activeDescendant =
    focusedId !== null && order.includes(focusedId) ? (cellCol !== null ? `cell-${focusedId}-${cellCol}` : `row-${focusedId}`) : undefined

  return (
    <div
      ref={scroller}
      className="table"
      role="grid"
      aria-rowcount={rows.length + 1}
      aria-colcount={cols.length}
      aria-multiselectable="true"
      aria-label={t('table.label')}
      aria-activedescendant={activeDescendant}
      aria-busy={props.loading || undefined}
      tabIndex={0}
      onKeyDown={onKeyDown}
      onPointerEnter={() => props.onHover?.(true)}
      onPointerLeave={() => props.onHover?.(false)}
      onScroll={(e) => {
        const top = e.currentTarget.scrollTop
        setViewport((v) => (Math.abs(v.top - top) < rowH / 2 ? v : { ...v, top }))
      }}
      onContextMenu={(e) => {
        if ((e.target as HTMLElement).closest('.row, .thead')) return
        e.preventDefault()
        props.onRowMenu({ x: e.clientX, y: e.clientY }, null)
      }}
      onMouseDown={(e) => {
        if (!(e.target as HTMLElement).closest('.row, .thead') && e.button === 0) onSelection({ ids: new Set(), anchor: null, focus: null })
      }}
    >
      <div
        className="thead"
        role="row"
        aria-rowindex={1}
        style={{ gridTemplateColumns: template, inlineSize: totalWidth } as CSSProperties}
        onContextMenu={(e) => {
          e.preventDefault()
          props.onHeaderMenu({ x: e.clientX, y: e.clientY })
        }}
      >
        {cols.map((c, k) => {
          const sorted = layout.sort?.column === c.id ? layout.sort.dir : null
          return (
            <div
              key={c.id}
              role="columnheader"
              aria-colindex={k + 1}
              aria-label={t(c.tip ?? c.title)}
              aria-sort={sorted === 'asc' ? 'ascending' : sorted === 'desc' ? 'descending' : undefined}
              className={'th' + (c.numeric ? ' end' : '') + (dragCol === c.id ? ' dragging' : '')}
              draggable={c.id !== 'name'}
              onDragStart={(e) => {
                setDragCol(c.id)
                e.dataTransfer.effectAllowed = 'move'
                e.dataTransfer.setData('text/plain', c.id)
              }}
              onDragOver={(e) => {
                if (dragCol && c.id !== 'name') e.preventDefault()
              }}
              onDrop={(e) => {
                e.preventDefault()
                dropOn(c.id)
              }}
              onDragEnd={() => setDragCol(null)}
            >
              <button
                className="th-label"
                ref={(el) => {
                  if (el) headerButtons.current.set(c.id, el)
                  else headerButtons.current.delete(c.id)
                }}
                tabIndex={headerStop === c.id ? 0 : -1}
                onFocus={() => setHeaderColumn(c.id)}
                onKeyDown={(e) => onHeaderKey(c, e)}
                onClick={() => setSort(c.id)}
                title={t(c.tip ?? c.title)}
              >
                <span className="truncate">{t(c.title)}</span>
                {sorted && (sorted === 'asc' ? <ArrowUp size={12} aria-hidden="true" /> : <ArrowDown size={12} aria-hidden="true" />)}
              </button>
              <span
                className="resize"
                role="separator"
                tabIndex={-1}
                aria-orientation="vertical"
                aria-label={t('table.resizeColumn', { column: t(c.title) })}
                aria-valuenow={Math.round(widths[k])}
                aria-valuemin={c.min}
                aria-valuemax={c.max}
                onKeyDown={(e) => onGripKey(c, e)}
                onPointerDown={(e) => startResize(c.id, e)}
                onDoubleClick={() => onLayout(autoSize(c.id))}
              />
            </div>
          )
        })}
      </div>

      {rows.length === 0 ? (
        <div className="table-empty">
          {props.loading && props.loadError ? (
            <div className="table-load-failed" role="alert">
              <span>{t('table.loadFailed')}</span>
              <small className="muted" title={props.loadError}>
                {t('table.loadRetrying')}
              </small>
              {props.onRetry && (
                <button className="btn btn-sm" onClick={props.onRetry}>
                  {t('table.retry')}
                </button>
              )}
            </div>
          ) : props.loading ? (
            <span className="muted">{t('table.loading')}</span>
          ) : (
            props.empty
          )}
        </div>
      ) : (
        <div className="tbody" style={{ blockSize: rows.length * rowH, inlineSize: totalWidth }}>
          {rows.slice(first, last).map((d, k) => {
            const i = first + k
            return (
              <Row
                key={d.id}
                d={d}
                index={i}
                top={i * rowH}
                selected={selection.ids.has(d.id)}
                focused={focusedId === d.id}
                focusedCol={focusedId === d.id ? cellCol : null}
                columns={cols}
                template={template}
                ctx={ctx}
                onClick={props.onRowClick}
                onMenu={props.onRowMenu}
                onPrimary={props.onPrimary}
                dragIds={dragIds}
              />
            )
          })}
        </div>
      )}
    </div>
  )
}

/** The width that fits a column's title and its first 2000 values. */
function fittedWidth(def: ColumnDef, rows: readonly DownloadItem[], ctx: CellContext, t: T, font: string): number {
  let max = textWidth(t(def.title), font) + 28
  for (const r of rows.slice(0, 2000)) max = Math.max(max, textWidth(cellText(r, def.id, ctx), font) + (def.pad ?? 20))
  if (def.id === 'progress') max = Math.max(max, def.width)
  return Math.round(Math.max(def.min, Math.min(900, max)))
}

/** Auto-size every visible column: exported for the column menu. */
export function autoSizeAll(layout: TableLayout, rows: readonly DownloadItem[], ctx: CellContext, t: T, font: string): TableLayout {
  let next = layout
  for (const c of visibleColumns(layout)) if (c.id !== 'name') next = { ...next, widths: { ...next.widths, [c.id]: fittedWidth(c, rows, ctx, t, font) } }
  return next
}
