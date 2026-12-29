// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The approved Main and Progress window design, on real state: the Source
 * column and its health, the segmented progress drawn from the Core's range
 * map (and honestly without one), the details pane's actions, the sidebar's
 * counts, the status bar's words, both themes' tokens, and reduced motion.
 */
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import { ProgressWindow } from '../windows/ProgressWindow'
import { segmentsOf } from '../ui/SegmentedProgress'
import { sourceText, SOURCE_HEALTH } from '../model/source'
import { makeI18n, loadMessages } from '../i18n'
import { RANGE_ACTIVE, type SourceHealth } from '../tauri/contract'
import { columnDef, defaultLayout, layoutWidths, NAME_COMFORT, visibleColumns, withWidth } from '../model/columns'

const MIB = 1024 * 1024

const rows = (): HTMLElement[] => within(screen.getByRole('grid')).getAllByRole('row').slice(1)
const row = (name: string): HTMLElement => rows().find((r) => r.textContent?.includes(name))!
const cell = (r: HTMLElement, col: number): HTMLElement => within(r).getAllByRole('gridcell')[col]

describe('the Source column', () => {
  it('is shown by default and reads the Core’s label and health, never the address', async () => {
    const list = [
      item({ id: 1, name: 'a.zip', state: 'downloading', total: 10 * MIB, done: MIB, url: 'https://download9.cdn.example/SECRET/k/a.zip?sig=abc', sourceView: { label: 'MediaFire', origin: 'site', health: 'verified' } }),
      item({ id: 2, name: 'b.pdf', state: 'queued', sourceView: { label: 'GitHub', origin: 'site', health: 'pending' } }),
      item({ id: 3, name: 'c.mp4', state: 'failed', sourceView: { label: 'example.org', origin: 'site', health: 'unavailable' } }),
      item({ id: 4, name: 'd.iso', state: 'downloading', total: 10 * MIB, done: MIB, sourceView: { label: null, origin: 'address', health: 'verifying' } })
    ]
    await renderWith(<MainWindow />, { view: view(list) })
    const header = within(screen.getByRole('grid')).getAllByRole('columnheader').map((h) => h.textContent)
    expect(header).toEqual(['Name', 'Size', 'Progress', 'Status', 'Speed', 'Time left', 'Source'])
    // What the cell shows (without the words kept for screen readers).
    const source = (name: string): string => {
      const c = cell(row(name), 6).cloneNode(true) as HTMLElement
      c.querySelectorAll('.sr-only').forEach((n) => n.remove())
      return c.textContent ?? ''
    }
    // Under the column that says Source, the short word; read aloud and in the
    // tooltip, the whole of it — the source answered; nothing is said of the file.
    expect(source('a.zip')).toBe('MediaFire·Answered')
    expect(cell(row('a.zip'), 6).querySelector('.sr-only')!.textContent).toBe('Source answered')
    expect(cell(row('a.zip'), 6).querySelector('.src')!.getAttribute('title')).toBe('MediaFire · Source answered')
    // Not asked yet: the name alone, no health claimed.
    expect(source('b.pdf')).toBe('GitHub')
    // The health says it all: no site name beside "Source unavailable".
    expect(source('c.mp4')).toBe('Source unavailable')
    // An address with no domain reads by its origin, in the reader's language.
    expect(source('d.iso')).toBe('Direct HTTP·Verifying source…')
    expect(document.body.textContent).not.toContain('SECRET')
    expect(document.body.textContent).not.toContain('sig=')
  })

  it('every health the Core can report has words, or deliberately none', async () => {
    const t = makeI18n('en', await loadMessages('en')).t
    const all: SourceHealth[] = ['pending', 'resolving', 'refreshing', 'verifying', 'verified', 'waiting_sign_in', 'sign_in_required', 'unavailable', 'mismatch']
    expect(Object.keys(SOURCE_HEALTH).sort()).toEqual([...all].sort())
    expect(all.map((h) => sourceText({ label: 'Lumen', origin: 'site', health: h }, t))).toEqual([
      'Lumen',
      'Lumen · Resolving…',
      'Lumen · Refreshing source…',
      'Lumen · Verifying source…',
      'Lumen · Source answered',
      'Lumen · Waiting for browser sign-in…',
      'Lumen · Authentication required',
      'Source unavailable',
      'Source mismatch'
    ])
  })
})

describe('segmented progress', () => {
  it('draws the Core’s range map: whole, partly committed, and where a connection writes now', () => {
    const map = Array.from({ length: 96 }, (_, i) => (i < 20 ? 100 : i === 20 ? RANGE_ACTIVE | 50 : i >= 60 && i < 66 ? 100 : 0))
    // The Core's fraction, from the same ledger read as the map: 26.5 of 96.
    const segs = segmentsOf(26.5 / 96, map, 12)
    // Twelve segments of eight slices each: slices 16–19 whole and 20 half
    // make the third 56%; 60–63 half the eighth, 64–65 a quarter of the ninth.
    expect(segs.map((s) => Math.round(s.fill * 100))).toEqual([100, 100, 56, 0, 0, 0, 0, 50, 25, 0, 0, 0])
    expect(segs.map((s) => s.live)).toEqual([false, false, true, false, false, false, false, false, false, false, false, false])
  })

  it('without a range map fills from the start by the byte count: no invented islands', () => {
    const segs = segmentsOf(0.42, null, 13)
    const fills = segs.map((s) => s.fill)
    expect(fills.slice(0, 5).every((f) => f === 1)).toBe(true)
    expect(fills[5]).toBeCloseTo(0.46, 2)
    expect(fills.slice(6).every((f) => f === 0)).toBe(true)
    expect(segs.every((s) => !s.live)).toBe(true)
  })

  it('a table row has the design’s thirteen segments; a slice being written shows only while it runs', async () => {
    const map = Array.from({ length: 96 }, (_, i) => (i < 40 ? 100 : i === 40 ? RANGE_ACTIVE | 10 : 0))
    const running = item({ id: 1, name: 'run.zip', state: 'downloading', total: 100, done: 42, rangeMap: map })
    const paused = item({ id: 2, name: 'held.zip', state: 'paused', total: 100, done: 42, rangeMap: map })
    await renderWith(<MainWindow />, { view: view([running, paused]) })
    const segs = (name: string): Element[] => Array.from(cell(row(name), 2).querySelectorAll('.seg .s'))
    expect(segs('run.zip')).toHaveLength(13)
    expect(segs('run.zip').some((s) => s.classList.contains('live'))).toBe(true)
    expect(segs('held.zip').some((s) => s.classList.contains('live'))).toBe(false)
    expect(within(cell(row('run.zip'), 2)).getByRole('progressbar').getAttribute('aria-valuenow')).toBe('42')
  })
})

describe('the details pane', () => {
  it('shows the selected download’s name, progress, speed and source, with Pause, Properties and Open Folder', async () => {
    const d = item({ id: 1, name: 'sample-archive.zip', state: 'downloading', total: 1000 * MIB, done: 420 * MIB, speed: 13.8 * MIB, sourceView: { label: 'MediaFire', origin: 'site', health: 'verified' } })
    await renderWith(<MainWindow />, { view: view([d]) })
    const pane = screen.getByRole('region', { name: 'Selected download' })
    expect(within(pane).getByText('No download selected')).toBeTruthy()
    fireEvent.mouseDown(row('sample-archive.zip'), { button: 0 })
    fireEvent.click(row('sample-archive.zip'))
    await waitFor(() => expect(within(pane).getByText('sample-archive.zip')).toBeTruthy())
    expect(pane.textContent).toContain('42% · 420 MB of 1,000 MB · 13.8 MB/s')
    expect(pane.textContent).toContain('MediaFire·Source answered')
    fireEvent.click(within(pane).getByRole('button', { name: 'Pause' }))
    await waitFor(() => expect(ipc.called('pause_download')).toEqual([{ id: 1 }]))
    fireEvent.click(within(pane).getByRole('button', { name: 'Properties' }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'properties', download: 1 } }))
    fireEvent.click(within(pane).getByRole('button', { name: 'Open Folder' }))
    await waitFor(() => expect(ipc.called('reveal_download')).toEqual([{ id: 1 }]))
  })

  it('offers Resume for a paused download, as every other surface does', async () => {
    const d = item({ id: 1, name: 'held.zip', state: 'paused', total: 100, done: 10 })
    await renderWith(<MainWindow />, { view: view([d]) })
    fireEvent.mouseDown(row('held.zip'), { button: 0 })
    fireEvent.click(row('held.zip'))
    const pane = screen.getByRole('region', { name: 'Selected download' })
    await waitFor(() => expect(within(pane).getByRole('button', { name: 'Resume' })).toBeTruthy())
    expect(within(pane).queryByRole('button', { name: 'Pause' })).toBeNull()
  })
})

describe('the sidebar, header and status bar', () => {
  it('counts every status, nought included, and titles the workspace with its count', async () => {
    await renderWith(<MainWindow />, { view: view([item({ id: 1, state: 'queued' }), item({ id: 2, state: 'completed' })]) })
    const downloads = within(screen.getByRole('navigation', { name: /./ })).getByRole('group', { name: 'Downloads' })
    expect(within(downloads).getAllByRole('button').map((b) => b.textContent)).toEqual(['All2', 'Active0', 'Queued1', 'Paused0', 'Completed1', 'Failed0'])
    expect(screen.getByRole('heading', { name: 'All Downloads' })).toBeTruthy()
    expect(screen.getByText('2 downloads')).toBeTruthy()
  })

  it('says Ready and the version, how many are queued, Volt Boost’s mode and the limit', async () => {
    await renderWith(<MainWindow />, { view: view([item({ id: 1, state: 'queued' }), item({ id: 2, state: 'queued' })]) })
    const bar = screen.getByRole('region', { name: 'Status bar' })
    await waitFor(() => expect(within(bar).getByText('V1.0')).toBeTruthy())
    expect(within(bar).getByText('Ready')).toBeTruthy()
    expect(bar.textContent).toContain('2 queued')
    expect(bar.textContent).toContain('Volt Boost · Automatic')
    expect(bar.textContent).toContain('Limit: Unlimited')
  })
})

describe('themes', () => {
  it('both themes define every semantic token the design uses', () => {
    const css = readFileSync(resolve(__dirname, '../styles/tokens.css'), 'utf8')
    const block = (sel: RegExp): string => css.slice(css.search(sel), css.indexOf('}', css.search(sel)))
    const dark = block(/:root\[data-theme='dark'\] \{/)
    const light = block(/:root\[data-theme='light'\] \{/)
    const tokens = ['--bg', '--chrome', '--surface', '--surface-elevated', '--surface-selected', '--border-subtle', '--text', '--text-2', '--text-3', '--accent', '--rail', '--ok', '--warn', '--error', '--range-committed', '--range-active', '--range-remaining', '--graph-total', '--graph-network']
    for (const t of tokens) {
      expect(dark, `dark ${t}`).toContain(`${t}:`)
      expect(light, `light ${t}`).toContain(`${t}:`)
    }
  })
})

describe('reduced motion', () => {
  afterEach(() => {
    delete window.__VOLTGET_WINDOW__
    vi.unstubAllGlobals()
  })

  it('the convergence paths stay still: no moving sparks, the figures unchanged', async () => {
    vi.stubGlobal('matchMedia', (q: string) => ({ matches: q.includes('reduce'), addEventListener: () => undefined, removeEventListener: () => undefined }))
    window.__VOLTGET_WINDOW__ = { kind: 'progress', download: 1, args: null }
    const d = item({
      id: 1,
      name: 'x.iso',
      state: 'downloading',
      total: 100 * MIB,
      done: 10 * MIB,
      speed: 5 * MIB,
      eta: 18,
      sources: [
        { interfaceId: 1, name: 'Ethernet', localIp: null, speed: 3 * MIB, bytes: 1, connections: 4 },
        { interfaceId: 2, name: 'Wi-Fi', localIp: null, speed: 2 * MIB, bytes: 1, connections: 4 }
      ]
    })
    const { container } = await renderWith(<ProgressWindow />, { view: view([d]) })
    await screen.findByText('x.iso')
    // The streams are drawn (from where the items are laid out), and nothing moves on them.
    expect(container.querySelector('.pw-streams')).toBeTruthy()
    expect(container.querySelector('.pw-spark')).toBeNull()
    expect(container.querySelector('.pw-eta')!.textContent).toBe('18 sec left')
  })
})

describe('a narrower window', () => {
  it('takes room from the columns nobody sized before it cuts the name; a width the user chose stays', () => {
    const layout = defaultLayout()
    const cols = visibleColumns(layout)
    const at = (l: typeof layout, width: number): Record<string, number> => Object.fromEntries(cols.map((c, i) => [c.id, layoutWidths(cols, l, width)[i]]))
    const others = cols.filter((c) => c.id !== 'name')
    const floor = others.reduce((a, c) => a + columnDef(c.id).min, 0)
    // Room for everyone: the others give way, and the name keeps its comfort.
    const narrow = at(layout, floor + NAME_COMFORT + 20)
    expect(narrow.name).toBeGreaterThanOrEqual(NAME_COMFORT)
    for (const c of cols) expect(narrow[c.id]).toBeGreaterThanOrEqual(columnDef(c.id).min)
    expect(Object.values(narrow).reduce((a, b) => a + b, 0)).toBeLessThanOrEqual(floor + NAME_COMFORT + 20 + 1)
    // Narrower still: the name drops below its comfort only once every other
    // column is at its minimum.
    const tight = at(layout, floor + NAME_COMFORT - 10)
    for (const c of others) expect(tight[c.id]).toBe(columnDef(c.id).min)
    expect(tight.name).toBe(NAME_COMFORT - 10)
    // The user sized Source: it keeps that width; the others give instead.
    const sized = withWidth(layout, 'source', 260)
    expect(at(sized, 740).source).toBe(260)
    // Too narrow even for every minimum: minimums kept, the table scrolls.
    const tiny = at(layout, 300)
    for (const c of cols) expect(tiny[c.id]).toBeGreaterThanOrEqual(columnDef(c.id).min)
  })
})
