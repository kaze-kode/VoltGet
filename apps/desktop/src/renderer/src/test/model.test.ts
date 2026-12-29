// SPDX-License-Identifier: AGPL-3.0-only
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { describe, expect, it } from 'vitest'
import { click, contextClick, EMPTY_SELECTION, navigate, prune, selectAll } from '../model/selection'
import { canPause, canResume, enabled, primaryAction, removeNeedsConfirmation } from '../model/commands'
import { applyFilter, categoryLabel, counts, matchesSearch, queueLabel } from '../model/downloads'
import { statusOf } from '../model/status'
import { NAME_COMFORT,
  columnDef,
  DEFAULT_TABLE_WIDTH,
  DEFAULT_WINDOW_WIDTH,
  defaultLayout,
  LAYOUT_KEY,
  layoutWidths,
  LEGACY_WIDTHS_KEY,
  loadLayout,
  saveLayout,
  SCROLLBAR_WIDTH,
  SIDEBAR_WIDTH,
  sortDownloads,
  visibleColumns,
  widthOf,
  type TableLayout
} from '../model/columns'
import { item } from './harness'

const order = [1, 2, 3, 4, 5]

describe('selection', () => {
  it('click selects one, ctrl toggles, shift extends from the anchor', () => {
    let s = click(EMPTY_SELECTION, 2, {}, order)
    expect([...s.ids]).toEqual([2])
    s = click(s, 4, { ctrl: true }, order)
    expect([...s.ids].sort()).toEqual([2, 4])
    s = click(s, 4, { ctrl: true }, order)
    expect([...s.ids]).toEqual([2])
    s = click(click(EMPTY_SELECTION, 2, {}, order), 4, { shift: true }, order)
    expect([...s.ids]).toEqual([2, 3, 4])
    s = click(s, 1, { shift: true }, order)
    expect([...s.ids].sort()).toEqual([1, 2])
  })

  it('keyboard moves focus and extends with shift; Ctrl+A takes every visible row', () => {
    let s = navigate(EMPTY_SELECTION, 'ArrowDown', {}, order, 2)
    expect([...s.ids]).toEqual([1])
    s = navigate(s, 'ArrowDown', { shift: true }, order, 2)
    s = navigate(s, 'ArrowDown', { shift: true }, order, 2)
    expect([...s.ids]).toEqual([1, 2, 3])
    s = navigate(s, 'End', {}, order, 2)
    expect([...s.ids]).toEqual([5])
    s = navigate(s, 'PageUp', {}, order, 2)
    expect(s.focus).toBe(3)
    expect([...selectAll(order).ids]).toEqual(order)
  })

  it('a right-click keeps a selection it lands in and replaces one it misses', () => {
    const s = click(click(EMPTY_SELECTION, 1, {}, order), 3, { shift: true }, order)
    expect([...contextClick(s, 2).ids]).toEqual([1, 2, 3])
    expect([...contextClick(s, 5).ids]).toEqual([5])
  })

  it('rows that leave the view leave the selection', () => {
    const s = selectAll(order)
    expect([...prune(s, new Set([1, 5])).ids]).toEqual([1, 5])
    expect(prune(s, new Set(order))).toBe(s)
  })
})

describe('commands', () => {
  const running = item({ id: 1, state: 'downloading' })
  const paused = item({ id: 2, state: 'paused', done: 400 })
  const done = item({ id: 3, state: 'completed', done: 1000 })
  const waiting = item({ id: 4, state: 'queued', waiting: 'queue_full' })
  const fresh = item({ id: 5, state: 'queued' })

  it('with nothing selected, selection commands are disabled and global ones are not', () => {
    for (const c of ['resume', 'pause', 'cancel', 'remove', 'removeDelete', 'open', 'openFolder', 'properties'] as const) {
      expect(enabled(c, [], [running])).toBe(false)
    }
    expect(enabled('add', [], [])).toBe(true)
    expect(enabled('options', [], [])).toBe(true)
  })

  it('a completed download opens but does not pause or resume', () => {
    expect(enabled('open', [done], [done])).toBe(true)
    expect(enabled('openFolder', [done], [done])).toBe(true)
    expect(enabled('pause', [done], [done])).toBe(false)
    expect(enabled('resume', [done], [done])).toBe(false)
    expect(enabled('cancel', [done], [done])).toBe(false)
    expect(enabled('redownload', [done], [done])).toBe(true)
  })

  it('pause, resume and cancel follow the Core states', () => {
    expect(canPause(running)).toBe(true)
    expect(canPause(waiting)).toBe(true)
    expect(canResume(paused)).toBe(true)
    expect(canResume(fresh)).toBe(true)
    // Already wanted and waiting for its queue: resuming would do nothing.
    expect(canResume(waiting)).toBe(false)
    expect(canResume(item({ id: 9, state: 'paused', held: true }))).toBe(false)
    expect(enabled('pause', [running, done], [])).toBe(true)
  })

  it('multi-selection hides single-file commands', () => {
    expect(enabled('open', [done, done], [])).toBe(false)
    expect(enabled('properties', [done, paused], [])).toBe(false)
    expect(enabled('remove', [done, paused], [])).toBe(true)
    expect(enabled('moveToQueue', [done, paused], [])).toBe(true)
  })

  it('removing unfinished work asks first; a finished file does not', () => {
    expect(removeNeedsConfirmation([done])).toBe(false)
    expect(removeNeedsConfirmation([paused])).toBe(true)
    // A torrent's content stays when it is removed, finished or not.
    expect(removeNeedsConfirmation([{ ...paused, torrent: {} as typeof paused.torrent }])).toBe(false)
    // The owner's matrix: actively transferring opens Progress; anything
    // else, finished and paused included, opens Properties.
    expect(primaryAction(done)).toBe('properties')
    expect(primaryAction(paused)).toBe('properties')
    expect(primaryAction(item({ id: 9, state: 'downloading' }))).toBe('progress')
    expect(primaryAction(item({ id: 9, state: 'probing' }))).toBe('progress')
    expect(primaryAction(item({ id: 9, state: 'failed' }))).toBe('properties')
    expect(primaryAction(item({ id: 9, state: 'queued' }))).toBe('properties')
    expect(primaryAction(item({ id: 9, state: 'cancelled' }))).toBe('properties')
  })
})

describe('filters', () => {
  const list = [
    item({ id: 1, name: 'ubuntu.iso', state: 'downloading', categoryId: 'archives' }),
    item({ id: 2, name: 'ubuntu-server.iso', state: 'completed', categoryId: 'archives' }),
    item({ id: 3, name: 'movie.mkv', state: 'downloading', categoryId: 'video', queueId: 2 }),
    item({ id: 4, name: 'notes.pdf', state: 'failed', categoryId: 'documents', url: 'https://docs.example.org/notes.pdf' })
  ]
  const names: Record<string, string> = { video: 'Video', archives: 'Archives', documents: 'Documents' }
  const ctx = { categoryName: (id: string) => names[id] ?? id, queueName: (q: number) => (q === 2 ? 'Night' : 'Main') }

  it('sidebar scope, status and search compose', () => {
    const r = applyFilter(list, { scope: { kind: 'category', id: 'archives' }, status: 'active', query: 'ubuntu' }, ctx)
    expect(r.map((d) => d.id)).toEqual([1])
    expect(applyFilter(list, { scope: { kind: 'queue', id: 2 }, status: 'all', query: '' }, ctx).map((d) => d.id)).toEqual([3])
  })

  it('search matches name, host, category and queue, every term', () => {
    expect(matchesSearch(list[3], 'docs.example', ctx)).toBe(true)
    expect(matchesSearch(list[2], 'night', ctx)).toBe(true)
    expect(matchesSearch(list[2], 'video movie', ctx)).toBe(true)
    expect(matchesSearch(list[2], 'video ubuntu', ctx)).toBe(false)
  })

  it('counts every status, category and queue', () => {
    const c = counts(list)
    expect(c.status).toEqual({ all: 4, active: 2, queued: 0, paused: 0, completed: 1, seeding: 0, failed: 1 })
    expect(c.category.get('archives')).toBe(2)
    expect(c.queue.get(2)).toBe(1)
  })

  it('status comes from the Core state', () => {
    expect(statusOf(item({ id: 1, state: 'queued', waiting: 'queue_stopped' }))).toBe('waiting')
    expect(statusOf(item({ id: 1, state: 'downloading', retrying: true }))).toBe('retrying')
    expect(statusOf(item({ id: 1, state: 'queued', held: true }))).toBe('needsConfirmation')
    // Paused on a server that cannot resume: said before Resume is pressed.
    expect(statusOf(item({ id: 1, state: 'paused' }))).toBe('paused')
    expect(statusOf(item({ id: 1, state: 'paused', restartsOnResume: true }))).toBe('pausedRestart')
  })

  it('default names are localised; names the user chose are not', () => {
    const t = ((k: string) => `T(${k})`) as never
    expect(categoryLabel({ id: 'video', name: 'Video', builtin: true }, t)).toBe('T(category.video)')
    expect(categoryLabel({ id: 'video', name: 'Movies', builtin: true }, t)).toBe('Movies')
    expect(queueLabel({ id: 1, name: 'Main' }, t)).toBe('T(queue.main)')
    expect(queueLabel({ id: 1, name: 'Daytime' }, t)).toBe('Daytime')
  })
})

describe('table layout', () => {
  const mem = (): Storage => {
    const m = new Map<string, string>()
    return { getItem: (k: string) => m.get(k) ?? null, setItem: (k: string, v: string) => void m.set(k, v), removeItem: (k: string) => void m.delete(k) } as Storage
  }

  it('defaults show the agreed columns; a torrent’s are offered, not shown', () => {
    const cols = visibleColumns(defaultLayout()).map((c) => c.id)
    // The approved design's columns, Source included; connections and queue
    // are a right-click away.
    expect(cols).toEqual(['name', 'size', 'progress', 'status', 'speed', 'eta', 'source'])
    expect(defaultLayout().hidden).toEqual(expect.arrayContaining(['connections', 'queue']))
    expect(defaultLayout().hidden).not.toContain('source')
    // Seeds, Peers and Ratio are there for the user to turn on, and are not
    // in anyone's way until they do.
    expect(defaultLayout().order).toContain('seeds')
    expect(defaultLayout().hidden).toContain('seeds')
    expect(cols).not.toContain('peers')
  })

  it('widths, order, hidden columns and sort persist', () => {
    const s = mem()
    const l: TableLayout = { ...defaultLayout(), order: ['name', 'status', 'size'], hidden: ['queue'], widths: { size: 120 }, sort: { column: 'size', dir: 'asc' } }
    saveLayout(s, l)
    const back = loadLayout(s)
    expect(back.order.slice(0, 3)).toEqual(['name', 'status', 'size'])
    expect(back.hidden).toContain('queue')
    expect(back.widths.size).toBe(120)
    expect(back.sort).toEqual({ column: 'size', dir: 'asc' })
  })

  it('the old list column widths are carried over once', () => {
    const s = mem()
    s.setItem(LEGACY_WIDTHS_KEY, JSON.stringify({ name: 300, size: 110, pct: 66, speed: 120 }))
    const l = loadLayout(s)
    expect(l.widths.name).toBe(300)
    expect(l.widths.size).toBe(110)
    expect(l.widths.progress).toBeGreaterThanOrEqual(columnDef('progress').width)
    expect(s.getItem(LAYOUT_KEY)).toBeNull()
  })

  it('garbage is repaired, not trusted', () => {
    const s = mem()
    s.setItem(LAYOUT_KEY, JSON.stringify({ order: ['bogus', 'name'], hidden: ['name', 'x'], widths: { size: -5, nope: 3 }, sort: { column: 'zzz', dir: 'up' } }))
    const l = loadLayout(s)
    expect(l.order[0]).toBe('name')
    expect(l.hidden).not.toContain('name')
    expect(l.widths.size).toBeGreaterThan(0)
    expect(l.sort).toEqual(defaultLayout().sort)
  })

  it('sorting is stable and typed', () => {
    const list = [item({ id: 1, name: 'b', total: 5 }), item({ id: 2, name: 'a', total: 5 }), item({ id: 3, name: 'C10', total: 1 }), item({ id: 4, name: 'c9', total: null })]
    const ctx = { queueName: () => '', categoryName: () => '', locale: 'en' }
    expect(sortDownloads(list, { column: 'size', dir: 'desc' }, ctx).map((d) => d.id)).toEqual([1, 2, 3, 4])
    expect(sortDownloads(list, { column: 'name', dir: 'asc' }, ctx).map((d) => d.id)).toEqual([2, 1, 4, 3])
  })

  it('newest first holds within the same second (a batch)', () => {
    const list = [1, 2, 3].map((id) => item({ id, addedAt: 1_000 }))
    const ctx = { queueName: () => '', categoryName: () => '', locale: 'en' }
    expect(sortDownloads(list, { column: 'added', dir: 'desc' }, ctx).map((d) => d.id)).toEqual([3, 2, 1])
  })
})

describe('a 10,000-download library', () => {
  const N = 10_000
  const kinds = ['iso', 'pdf', 'mkv', 'mp3', 'zip']
  const cats = ['archives', 'documents', 'video', 'audio', 'archives']
  const states = ['completed', 'paused', 'queued', 'downloading', 'failed'] as const
  const big = Array.from({ length: N }, (_, i) =>
    item({ id: i + 1, name: `file-${i}.${kinds[i % 5]}`, categoryId: cats[i % 5], state: states[i % 5], total: (i % 97) * 1000, done: 0, addedAt: 1000 + Math.floor(i / 50) })
  )
  const ctx = { queueName: () => 'Main', categoryName: (id: string) => id, locale: 'en' }
  const timed = <T,>(f: () => T): [T, number] => {
    const t = performance.now()
    const r = f()
    return [r, performance.now() - t]
  }

  it('sorts, searches, filters, counts and selects correctly within budget', () => {
    const [bySize, sortMs] = timed(() => sortDownloads(big, { column: 'size', dir: 'desc' }, ctx))
    expect(bySize).toHaveLength(N)
    expect(bySize[0].total).toBe(96_000)
    const [newest] = timed(() => sortDownloads(big, { column: 'added', dir: 'desc' }, ctx))
    expect(newest[0].id).toBe(N)

    // The first search parses every URL once (jsdom's URL is pure JS and
    // slow; WebView2's is native). Hosts are cached, so every keystroke
    // after that is the cost that matters.
    const [, coldMs] = timed(() => applyFilter(big, { scope: { kind: 'all' }, status: 'all', query: 'file-99' }, ctx))
    const [hits, searchMs] = timed(() => applyFilter(big, { scope: { kind: 'all' }, status: 'all', query: 'file-999' }, ctx))
    // file-999, file-9990 … file-9999
    expect(hits.map((d) => d.id).sort((a, b) => a - b)).toEqual([1000, ...Array.from({ length: 10 }, (_, k) => 9991 + k)])
    const [video, filterMs] = timed(() => applyFilter(big, { scope: { kind: 'category', id: 'video' }, status: 'queued', query: '' }, ctx))
    expect(video).toHaveLength(N / 5)

    const [c, countMs] = timed(() => counts(big))
    expect(c.status.all).toBe(N)
    expect(c.status.completed).toBe(N / 5)
    expect(c.category.get('archives')).toBe((2 * N) / 5)

    const order = bySize.map((d) => d.id)
    const [sel, selectMs] = timed(() => click(click(EMPTY_SELECTION, order[10], {}, order), order[9_990], { shift: true }, order))
    expect(sel.ids.size).toBe(9_981)
    expect(selectAll(order).ids.size).toBe(N)

    // Generous ceilings: a regression to quadratic work blows well past them.
    expect(sortMs).toBeLessThan(400)
    expect(coldMs).toBeLessThan(2000)
    expect(searchMs).toBeLessThan(100)
    expect(filterMs).toBeLessThan(200)
    expect(countMs).toBeLessThan(200)
    expect(selectMs).toBeLessThan(100)
  })
})

describe('default column sizing', () => {
  const shown = (l = defaultLayout()) => visibleColumns(l)
  const mem = (): Storage => {
    const m = new Map<string, string>()
    return { getItem: (k: string) => m.get(k) ?? null, setItem: (k: string, v: string) => void m.set(k, v), removeItem: (k: string) => void m.delete(k) } as Storage
  }

  it('the numbers the budget is derived from still match the files that own them', () => {
    // The point of the constants is that they are not a screenshot. If the
    // window gets wider, the sidebar changes or the scrollbar is restyled,
    // this fails here rather than clipping a column in front of a user.
    const conf = JSON.parse(readFileSync(resolve(__dirname, '../../../../src-tauri/tauri.conf.json'), 'utf8'))
    const main = conf.app.windows.find((w: { label: string }) => w.label === 'main')
    expect(main.width).toBe(DEFAULT_WINDOW_WIDTH)

    const tokens = readFileSync(resolve(__dirname, '../styles/tokens.css'), 'utf8')
    expect(tokens).toContain(`--sidebar-w: ${SIDEBAR_WIDTH}px`)

    const css = readFileSync(resolve(__dirname, '../styles/desktop.css'), 'utf8')
    expect(css).toMatch(new RegExp(`::-webkit-scrollbar \\{[^}]*width: ${SCROLLBAR_WIDTH}px`))

    expect(DEFAULT_TABLE_WIDTH).toBe(DEFAULT_WINDOW_WIDTH - SIDEBAR_WIDTH - SCROLLBAR_WIDTH)
  })

  it('a fresh layout fits the default window with nothing clipped and nothing to scroll', () => {
    const cols = shown()
    const total = cols.reduce((a, c) => a + c.width, 0)
    expect(total).toBeLessThanOrEqual(DEFAULT_TABLE_WIDTH)

    // And drawn at that width it is exact: no overflow, no dead gap.
    const w = layoutWidths(cols, defaultLayout(), DEFAULT_TABLE_WIDTH)
    expect(w.reduce((a, b) => a + b, 0)).toBe(DEFAULT_TABLE_WIDTH)
  })

  it('every default width is at least its own minimum, so nothing starts collapsed', () => {
    for (const c of shown()) {
      expect(c.width).toBeGreaterThanOrEqual(c.min)
      expect(c.max).toBeGreaterThanOrEqual(c.width)
    }
    // Name is the flexible one and has room to grow into a wide window.
    expect(columnDef('name').max).toBeGreaterThan(DEFAULT_TABLE_WIDTH)
  })

  it('a wider window goes to the name, not to a gap at the end', () => {
    const cols = shown()
    const narrow = layoutWidths(cols, defaultLayout(), DEFAULT_TABLE_WIDTH)
    const wide = layoutWidths(cols, defaultLayout(), DEFAULT_TABLE_WIDTH + 400)
    const name = cols.findIndex((c) => c.id === 'name')
    expect(wide[name]).toBe(narrow[name] + 400)
    cols.forEach((_col, i) => {
      if (i !== name) expect(wide[i]).toBe(narrow[i])
    })
    expect(wide.reduce((a, b) => a + b, 0)).toBe(DEFAULT_TABLE_WIDTH + 400)
  })

  it('a window too narrow for the minimums keeps them and scrolls sideways', () => {
    const cols = shown()
    const w = layoutWidths(cols, defaultLayout(), 400)
    cols.forEach((col, i) => expect(w[i]).toBeGreaterThanOrEqual(col.min))
    // Wider than the viewport: that is the horizontal scroll, on purpose.
    expect(w.reduce((a, b) => a + b, 0)).toBeGreaterThan(400)
  })

  it('a width the user set by hand is kept, and is not flexed away again', () => {
    const cols = shown()
    const name = cols.findIndex((c) => c.id === 'name')

    // Sizing another column still lets the name absorb the difference.
    const sized: TableLayout = { ...defaultLayout(), widths: { size: 140 } }
    const after = layoutWidths(cols, sized, DEFAULT_TABLE_WIDTH)
    expect(widthOf(sized, 'size')).toBe(140)
    expect(after.reduce((a, b) => a + b, 0)).toBe(DEFAULT_TABLE_WIDTH)

    // Sizing the name itself stops the flex: it stays where it was put, at
    // this width and at any other, rather than snapping back.
    const byHand: TableLayout = { ...defaultLayout(), widths: { name: 300 } }
    expect(layoutWidths(cols, byHand, DEFAULT_TABLE_WIDTH)[name]).toBe(300)
    expect(layoutWidths(cols, byHand, DEFAULT_TABLE_WIDTH + 500)[name]).toBe(300)
    expect(layoutWidths(cols, byHand, 500)[name]).toBe(300)
  })

  it('a column nobody sized is drawn as wide as its own header; the others, then the name, give way — the header is never cut again', () => {
    const cols = visibleColumns(defaultLayout())
    const name = cols.findIndex((c) => c.id === 'name')
    const eta = cols.findIndex((c) => c.id === 'eta')
    const plain = layoutWidths(cols, defaultLayout(), DEFAULT_TABLE_WIDTH)
    // A language whose "Time left" needs 120 px: that column grows to it.
    const floor = (c: { id: string }): number => (c.id === 'eta' ? 120 : 0)
    const w = layoutWidths(cols, defaultLayout(), DEFAULT_TABLE_WIDTH, floor)
    expect(w[eta]).toBe(120)
    // The name has room above its comfortable width: it gives the difference.
    expect(w[name]).toBe(plain[name] - (120 - plain[eta]))
    expect(w[name]).toBeGreaterThanOrEqual(NAME_COMFORT)
    expect(w.reduce((a, b) => a + b, 0)).toBe(DEFAULT_TABLE_WIDTH)
    // Below its comfortable width the others give room first, never under
    // their minimums — and the header that asked for room stays whole.
    const huge = (c: { id: string }): number => (c.id === 'eta' ? 900 : 0)
    const h = layoutWidths(cols, defaultLayout(), DEFAULT_TABLE_WIDTH, huge)
    expect(h[eta]).toBe(900)
    cols.forEach((c, i) => expect(h[i], c.id).toBeGreaterThanOrEqual(c.min))
    expect(h[name]).toBeLessThan(NAME_COMFORT)
    expect(h[name]).toBeGreaterThanOrEqual(columnDef('name').min)
    // A header shorter than the default never narrows the column.
    expect(layoutWidths(cols, defaultLayout(), DEFAULT_TABLE_WIDTH, () => 10)).toEqual(plain)
    // A width the user chose is kept, even narrower than its title.
    const byHand: TableLayout = { ...defaultLayout(), widths: { eta: 60 } }
    expect(layoutWidths(cols, byHand, DEFAULT_TABLE_WIDTH, floor)[eta]).toBe(60)
  })

  it('widths the user chose survive a restart, and a reset returns the defaults', () => {
    const s = mem()
    const mine: TableLayout = { ...defaultLayout(), widths: { name: 300, size: 140 } }
    saveLayout(s, mine)

    // A fresh window reads them back.
    expect(loadLayout(s).widths).toEqual({ name: 300, size: 140 })
    expect(layoutWidths(shown(), loadLayout(s), DEFAULT_TABLE_WIDTH)[0]).toBe(300)

    // And a reset is the optimised defaults again, which still fit.
    s.removeItem(LAYOUT_KEY)
    const fresh = loadLayout(s)
    expect(fresh.widths).toEqual({})
    expect(shown(fresh).reduce((a, c) => a + widthOf(fresh, c.id), 0)).toBeLessThanOrEqual(DEFAULT_TABLE_WIDTH)
  })
})
