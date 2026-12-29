// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The Progress window as the approved compact design draws it: its own
 * working title bar, the two figures with their real seconds as bars, Volt
 * Boost's rail of the networks carrying it, energy lines from both sides into
 * the V (lit only while bytes move, moving only while shown), the graph's
 * legend with each line's speed, the centred progress, the range bar's lit
 * edge, and the five actions. Nothing drawn here is invented data.
 */
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { afterEach, describe, expect, it } from 'vitest'
import { fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { ipc, windowApi } from './setup'
import { item, renderWith, view } from './harness'
import { ProgressWindow } from '../windows/ProgressWindow'
import { MainWindow } from '../main/MainWindow'
import { percent, shownFraction } from '../i18n/format'
import { ariaValue, SegmentedProgress } from '../ui/SegmentedProgress'
import { barValues, BAR_COUNT, DOWN, Isolated, NET, UP, WING_LINES, wingStreams, type Sample } from '../windows/ProgressTelemetry'
import type { SourceLink } from '../tauri/store'

const MIB = 1024 * 1024

afterEach(() => {
  delete window.__VOLTGET_WINDOW__
})

const net = (id: number, name: string, speed: number, extra: Partial<SourceLink> = {}): SourceLink => ({ interfaceId: id, name, localIp: null, speed, bytes: 1, connections: speed > 0 ? 4 : 0, ...extra })
const two = (p = {}) =>
  item({
    id: 1,
    name: 'sample-archive-3.7.2-x64.zip',
    state: 'downloading',
    total: 5.48 * 1024 * MIB,
    done: 2.31 * 1024 * MIB,
    speed: 13.8 * MIB,
    eta: 912,
    sources: [net(1, 'Ethernet', 6.4 * MIB, { kind: 'ethernet' }), net(2, 'Wi-Fi', 7.4 * MIB, { kind: 'wifi' })],
    boost: { state: 'active', active_connections: 16 } as never,
    ...p
  })

const open = async (d = two(), locale: 'en' | 'de' | 'ar' = 'en') => {
  window.__VOLTGET_WINDOW__ = { kind: 'progress', download: 1, args: null }
  const r = await renderWith(<ProgressWindow />, { view: view([d]), locale })
  await screen.findAllByText('sample-archive-3.7.2-x64.zip')
  return r
}

describe('its own title bar', () => {
  it('is one header: the V, the file and its source, the state, and controls that work', async () => {
    const { container } = await open()
    const head = container.querySelector('.pw-chrome') as HTMLElement
    // A drag region for the whole header; its buttons are not part of it.
    expect(head.getAttribute('data-tauri-drag-region')).toBe('deep')
    expect(head.querySelector('.pw-logo')).toBeTruthy()
    expect(head.querySelector('.pw-origin')!.textContent).not.toBe('')
    expect(within(head).getByRole('status').textContent).toBe('Downloading')
    fireEvent.click(within(head).getByRole('button', { name: 'Minimize' }))
    fireEvent.click(within(head).getByRole('button', { name: 'Maximize' }))
    fireEvent.click(within(head).getByRole('button', { name: 'Close' }))
    await waitFor(() => expect(windowApi.minimize).toHaveBeenCalled())
    expect(windowApi.toggleMaximize).toHaveBeenCalled()
    expect(windowApi.close).toHaveBeenCalled()
    // No second header inside the window: the old one is gone.
    expect(container.querySelector('.pw-top')).toBeNull()
  })

  it('says Restore while the window is maximized, and drops its edge', async () => {
    windowApi.isMaximized.mockResolvedValue(true)
    try {
      const { container } = await open()
      expect(await screen.findByRole('button', { name: 'Restore' })).toBeTruthy()
      await waitFor(() => expect(container.querySelector('.progress-window.is-max')).toBeTruthy())
    } finally {
      windowApi.isMaximized.mockResolvedValue(false)
    }
  })
})

describe('the hero', () => {
  it('two networks: Volt Boost’s rail names them with their real speeds and their shares; DOWNLOAD and CONNECTIONS are the figures', async () => {
    const { container } = await open()
    const rail = screen.getByRole('list', { name: 'Networks' })
    expect(within(rail).getAllByRole('listitem').map((n) => n.textContent)).toEqual(['Ethernet6.40 MB/s', 'Wi-Fi7.40 MB/s'])
    expect(container.querySelector('.pw-rail-title')!.textContent).toBe('Volt Boost · 2 networks active')
    // Each network's share of what they carry together now, the first in Volt yellow.
    const shares = Array.from(container.querySelectorAll('.pw-share i')) as HTMLElement[]
    expect(shares.map((s) => Number(s.style.flexGrow).toFixed(3))).toEqual([(6.4 / 13.8).toFixed(3), (7.4 / 13.8).toFixed(3)])
    expect(shares[0].classList.contains('is-lead')).toBe(true)
    // The figures: the download's useful rate, and an HTTP download's connections — no upload.
    const figures = Array.from(container.querySelectorAll('.pw-fig')).map((f) => [f.querySelector('dt')!.textContent, f.querySelector('dd bdi')!.textContent])
    expect(figures).toEqual([
      ['Download', '13.8 MB/s'],
      ['Connections', '16']
    ])
    expect(container.querySelector('.pw-fig.is-upload')).toBeNull()
    // The V is drawn, and the energy lines' layer is there (their geometry
    // needs layout, which jsdom does not do: see the pure tests below).
    expect(container.querySelector('.pw-anchor .pw-volt')).toBeTruthy()
    expect(container.querySelector('.pw-streams')).toBeTruthy()
  })

  it('wings: a fan from beside each figure into the V’s arm on its side, starting under the rail, never from nowhere', () => {
    const mark = { left: 430, right: 504, top: 80, bottom: 141 }
    const rail = { left: 240, right: 690, top: 6, bottom: 62 }
    const left = wingStreams('start', { left: 14, right: 210, top: 12, bottom: 70 }, mark, rail)
    const right = wingStreams('end', { left: 730, right: 920, top: 12, bottom: 70 }, mark, rail)
    expect(left).toHaveLength(WING_LINES)
    expect(right).toHaveLength(WING_LINES)
    const ends = (s: { d: string }) => s.d.replace(/[MC,]/g, ' ').trim().split(/\s+/).map(Number)
    for (const s of left) {
      const [x0, y0, , c1y, , , x1] = ends(s)
      // Starts beside the figure, under the rail; ends on the V's start arm.
      expect(x0).toBeGreaterThan(210)
      expect(y0).toBeGreaterThanOrEqual(rail.bottom)
      expect(c1y).toBeGreaterThanOrEqual(rail.bottom)
      expect(x1).toBeGreaterThanOrEqual(mark.left - 2)
      expect(x1).toBeLessThan((mark.left + mark.right) / 2)
      expect(s.from).toBe('l')
    }
    for (const s of right) {
      const [x0, , , , , , x1] = ends(s)
      expect(x0).toBeLessThan(730)
      expect(x1).toBeGreaterThan((mark.left + mark.right) / 2)
      expect(s.from).toBe('r')
    }
    // Both colours, as in the design: some Volt yellow, some silver.
    expect(left.some((s) => s.yellow) && left.some((s) => !s.yellow)).toBe(true)
    // Without a rail the wing is free to start at the figure's top.
    const free = wingStreams('start', { left: 14, right: 210, top: 12, bottom: 70 }, mark, null)
    expect(Math.min(...free.map((s) => ends(s)[1]))).toBeLessThan(rail.bottom)
  })

  it('a figure’s bars are its own seconds from the samples, and a second with none is empty', () => {
    const samples: Sample[] = [
      { at: 100, speed: 9, up: 1, nets: { 1: 4, 2: 5 } },
      { at: 101, speed: 10, up: 2, nets: { 1: 6, 2: 4 } },
      { at: 103, speed: 3, nets: { 2: 3 } }
    ]
    const net1 = barValues(samples, NET(1))
    expect(net1).toHaveLength(BAR_COUNT)
    // Newest last: 103 had nothing for network 1, 102 no sample at all.
    expect(net1.slice(-4)).toEqual([4, 6, null, null])
    expect(net1.slice(0, BAR_COUNT - 4).every((b) => b === null)).toBe(true)
    expect(barValues(samples, DOWN).slice(-4)).toEqual([9, 10, null, 3])
    // An upload bar only for the seconds that had an upload.
    expect(barValues(samples, UP).slice(-4)).toEqual([1, 2, null, null])
  })

  it('motion only while shown: hidden or reduced motion, no sparks; an idle network is named idle, not counted as combined', async () => {
    const { container } = await open(two({ sources: [net(1, 'Ethernet', 0, { connections: 2 }), net(2, 'Wi-Fi', 7.4 * MIB)] }))
    // jsdom has no layout, so no lines are measured, and none animate.
    expect(container.querySelector('.pw-spark')).toBeNull()
    const rail = screen.getByRole('list', { name: 'Networks' })
    expect(within(rail).getAllByRole('listitem').map((n) => n.textContent)).toEqual(['Wi-Fi7.40 MB/s', 'EthernetIdle'])
    expect(container.querySelector('.pw-share')).toBeNull()
    expect(container.querySelector('.pw-rail-title')!.textContent).not.toContain('combined')
  })

  it('one network alone: Volt Boost’s own state and the one network active, no acceleration claimed and no share bar', async () => {
    const { container } = await open(two({ sources: [net(1, 'Ethernet', 13.8 * MIB, { kind: 'ethernet' })], boost: { state: 'standby', active_connections: 8 } as never }))
    expect(container.querySelector('.pw-rail.is-boost')).toBeNull()
    expect(container.querySelector('.pw-rail-title')!.textContent).toBe('Volt Boost · Standby · 1 network active')
    expect(within(screen.getByRole('list', { name: 'Networks' })).getAllByRole('listitem').map((n) => n.textContent)).toEqual(['Ethernet13.8 MB/s'])
    expect(container.querySelector('.pw-share')).toBeNull()
  })
})

describe('under the graph', () => {
  it('the legend names each line with its speed now', async () => {
    const { container } = await open()
    const legend = container.querySelector('.pw-legend') as HTMLElement
    expect(Array.from(legend.querySelectorAll('li')).map((l) => l.textContent)).toEqual(['Total (13.8 MB/s)', 'Ethernet (6.40 MB/s)', 'Wi-Fi (7.40 MB/s)'])
  })

  it('the progress is centred under the graph: percentage, then how much of how much, then time left', async () => {
    const { container } = await open()
    const p = container.querySelector('.pw-progress') as HTMLElement
    expect(Array.from(p.children).map((c) => c.textContent)).toEqual(['42%', '2.31 GB of 5.48 GB', '15 min 12 sec left'])
  })

  it('the range bar’s edge is lit where the file is up to, only while it moves', async () => {
    const { container } = await open()
    const head = container.querySelector('.pw-range-head') as HTMLElement
    expect(head.classList.contains('live')).toBe(true)
    expect(head.style.insetInlineStart).toContain('42.15%')
  })

  it('an HTTP download’s context line is its source and how that source is doing: no peers, seeds or upload', async () => {
    const { container } = await open()
    const ctx = container.querySelector('.pw-context') as HTMLElement
    expect(ctx.classList.contains('is-source')).toBe(true)
    expect(ctx.textContent).not.toMatch(/peer|seed/i)
  })

  it('the footer: More Details, Advanced Settings, Open Folder, Stop and Pause — each a real command', async () => {
    const { container } = await open()
    const names = Array.from(container.querySelectorAll('.tool-buttons button')).map((b) => b.textContent)
    expect(names).toEqual(['More Details', 'Advanced Settings', 'Open Folder', 'Stop', 'Pause'])
    fireEvent.click(screen.getByRole('button', { name: 'Advanced Settings' }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'properties', download: 1 } }))
  })

  it('More Details carries its chevron, says Less Details while open, and opens in the window', async () => {
    const { container } = await open()
    const details = screen.getByRole('button', { name: 'More Details' })
    expect(details.querySelector('.pw-chevron')).toBeTruthy()
    fireEvent.click(details)
    expect(details.getAttribute('aria-expanded')).toBe('true')
    expect(details.textContent).toBe('Less Details')
    expect(container.querySelector('#pw-details')).toBeTruthy()
  })
})

describe('languages in the compact window', () => {
  it('German: a Source state that would take a second line says it shorter; the full word stays the tooltip and what is read aloud', async () => {
    // jsdom lays nothing out: "Quelle hat geantwortet" drops under the domain (a
    // second line, as at 760 × 440) while "Hat geantwortet" stays beside it.
    const ot = Object.getOwnPropertyDescriptor(HTMLElement.prototype, 'offsetTop')
    Object.defineProperty(HTMLElement.prototype, 'offsetTop', { configurable: true, get(this: HTMLElement) { return this.classList.contains('src-health') && !this.closest('.src')!.classList.contains('use-short') ? 18 : 0 } })
    try {
      const verified = two({ sourceView: { label: 'ubuntu.com', origin: 'site', health: 'verified' } })
      const { container } = await open(verified, 'de')
      const src = container.querySelector('.pw-context .src') as HTMLElement
      expect(src.classList.contains('use-short')).toBe(true)
      expect(src.querySelector('.src-h-short')!.textContent).toBe('Hat geantwortet')
      expect(src.querySelector('.src-h-short')!.getAttribute('aria-hidden')).toBe('true')
      expect(src.querySelector('.src-h-full')!.textContent).toBe('Quelle hat geantwortet')
      // The state is still there, beside its source; the tooltip says it in full.
      expect(src.querySelector('.src-name')!.textContent).toBe('ubuntu.com')
      expect(src.getAttribute('title')).toBe('ubuntu.com · Quelle hat geantwortet')
    } finally {
      if (ot) Object.defineProperty(HTMLElement.prototype, 'offsetTop', ot)
    }
    // With room for it, the whole of it: the source answered; nothing is said of the file.
    const { container: en } = await open(two({ sourceView: { label: 'ubuntu.com', origin: 'site', health: 'verified' } }), 'en')
    const line = en.querySelector('.pw-context .src') as HTMLElement
    expect(line.classList.contains('use-short')).toBe(false)
    expect(line.querySelector('.src-h-full')!.textContent).toBe('Source answered')
    expect(line.getAttribute('title')).toBe('ubuntu.com · Source answered')
    const de = JSON.parse(readFileSync(resolve(__dirname, '../i18n/locales/de.json'), 'utf8'))
    expect(de['source.healthShort.verified']).toBe('Hat geantwortet')
  })

  it('numbers inside a sentence are isolated left to right; the words keep the page’s direction', () => {
    const { container } = render(
      <p dir="rtl">
        <Isolated text="متبقٍ 3 د 42 ث" />
      </p>
    )
    expect(Array.from(container.querySelectorAll('bdi[dir=ltr]')).map((b) => b.textContent)).toEqual(['3', '42'])
    const { container: c2 } = render(<Isolated text="2,30 GB von 5,48 GB · 15:12" />)
    expect(Array.from(c2.querySelectorAll('bdi')).map((b) => b.textContent)).toEqual(['2,30', '5,48', '15:12'])
  })

  it('in Arabic every number, size, speed, percentage and name in the window is isolated', async () => {
    const { container } = await open(two(), 'ar')
    const loose = Array.from(container.querySelectorAll('.pw2 *'))
      .filter((el) => !el.closest('svg'))
      .flatMap((el) => Array.from(el.childNodes).filter((n) => n.nodeType === 3 && /\d/.test(n.textContent ?? '')).map((n) => ({ text: n.textContent, el })))
      .filter(({ el }) => !(el as HTMLElement).closest('bdi, [dir=ltr]'))
    expect(loose.map((l) => l.text)).toEqual([])
    // The file name and the source's domain are isolated too.
    expect(container.querySelector('bdi.pw-name')).toBeTruthy()
    expect(container.querySelector('.pw-origin bdi')).toBeTruthy()
  })
})

describe('the speed limit', () => {
  it('a micro-control in DOWNLOAD: neutral while unlimited, the Core’s limit when set, its menu sets it', async () => {
    const { container } = await open()
    const button = container.querySelector('.pw-fig.is-download .pw-limit') as HTMLButtonElement
    expect(button.getAttribute('aria-label')).toBe('Limit: Unlimited')
    expect(button.classList.contains('is-on')).toBe(false)
    fireEvent.click(button)
    const menu = await screen.findByRole('menu')
    // Unlimited, the seven presets, Custom….
    expect(within(menu).getAllByRole('menuitemcheckbox').length + within(menu).queryAllByRole('menuitem').length).toBe(9)
    fireEvent.click(within(menu).getByText('5 MB/s'))
    await waitFor(() => expect(ipc.called('set_download_limit')).toEqual([{ id: 1, bytesPerSec: 5 * MIB }]))
  })

  it('in Volt yellow while a limit holds; a paused download can be given one for when it resumes', async () => {
    const { container } = await open(two({ limitBps: 20 * MIB }))
    const on = container.querySelector('.pw-limit')!
    expect(on.classList.contains('is-on')).toBe(true)
    expect(on.getAttribute('aria-label')).toBe('Limit: 20 MB/s')
    delete window.__VOLTGET_WINDOW__
    // Offered exactly where the status allows a limit (`hasLimit`), paused included.
    const { container: paused } = await open(two({ state: 'paused', speed: 0, eta: null, sources: [] }))
    expect((paused.querySelector('.pw-limit') as HTMLButtonElement).disabled).toBe(false)
  })

  it('Details has the same limit as a row, and Change… opens the same dialog', async () => {
    await open(two({ limitBps: 20 * MIB }))
    fireEvent.click(screen.getByRole('button', { name: 'More Details' }))
    const row = document.querySelector('.pw-limit-row') as HTMLElement
    expect(row.querySelector('dt')!.textContent).toBe('Speed Limit')
    expect(row.querySelector('.pw-limit-value')!.textContent).toBe('20 MB/s')
    fireEvent.click(within(row).getByRole('button', { name: 'Change…' }))
    expect(await screen.findByRole('dialog')).toBeTruthy()
  })
})

describe('100 % only when whole', () => {
  it('the percentage is truncated, never rounded up into 100', () => {
    const shown = (f: number): string => percent(f, 'en')
    expect([0.9994, 0.9995, 0.9999, 0.99999999, 1].map(shown)).toEqual(['99.9%', '99.9%', '99.9%', '99.9%', '100%'])
    // Whole numbers below the last percent: truncated too, without binary noise.
    expect([0.5, 0.57, 0.989, 0.99, 0.12345].map(shown)).toEqual(['50%', '57%', '98%', '99%', '12%'])
    // Out of range or not a number: never "NaN %", never past 100.
    expect([NaN, Infinity, -0.2, 1.3].map(shown)).toEqual(['0%', '0%', '0%', '100%'])
    expect(shownFraction(0.9995, 0)).toBe(0.99)
    expect(shownFraction(1 - 1e-12, 1)).toBe(0.999)
  })

  it('the accessible value follows the same rule, and an unknown total has none', () => {
    expect([0.9994, 0.9995, 0.9999, 1].map(ariaValue)).toEqual([99.9, 99.9, 99.9, 100])
    expect(ariaValue(0.4215)).toBe(42.1)
    expect(ariaValue(null)).toBeUndefined()
    expect(ariaValue(NaN)).toBeUndefined()
    const { container } = render(<SegmentedProgress fraction={0.9995} segments={13} label="Progress" valueText="99.9%" />)
    const bar = container.querySelector('[role=progressbar]')!
    expect(bar.getAttribute('aria-valuenow')).toBe('99.9')
    expect(bar.getAttribute('aria-valuetext')).toBe('99.9%')
    const { container: unknown } = render(<SegmentedProgress fraction={null} segments={13} mode="indeterminate" label="Progress" valueText="—" />)
    const u = unknown.querySelector('[role=progressbar]')!
    expect(u.hasAttribute('aria-valuenow') || u.hasAttribute('aria-valuetext')).toBe(false)
  })

  it('the main window and the Progress window say the same of a download 99.95 % done', async () => {
    const almost = two({ total: 10_000, done: 9_995, eta: 1 })
    const { container: pw } = await open(almost)
    expect(pw.querySelector('.pw-pct')!.textContent).toBe('99.9%')
    const pwBar = pw.querySelector('.pw-range [role=progressbar]')!
    expect([pwBar.getAttribute('aria-valuenow'), pwBar.getAttribute('aria-valuetext')]).toEqual(['99.9', '99.9%'])
    delete window.__VOLTGET_WINDOW__
    const { container: main } = await renderWith(<MainWindow />, { view: view([almost]) })
    const cell = main.querySelector('.cell.progress')!
    expect(cell.querySelector('.pct')!.textContent).toBe('99.9%')
    const mainBar = cell.querySelector('[role=progressbar]')!
    expect([mainBar.getAttribute('aria-valuenow'), mainBar.getAttribute('aria-valuetext')]).toEqual(['99.9', '99.9%'])
    expect(main.textContent + pw.textContent).not.toContain('100%')
  })
})

describe('the capability the title bar needs', () => {
  it('is given to every window that draws its own title bar (all but the notice card), and is only what a title bar does', () => {
    const cap = JSON.parse(readFileSync(resolve(__dirname, '../../../../src-tauri/capabilities/progress.json'), 'utf8'))
    const all = JSON.parse(readFileSync(resolve(__dirname, '../../../../src-tauri/capabilities/default.json'), 'utf8'))
    // Owner Override 04: one chrome for every VoltGet window.
    expect(cap.windows).toEqual(all.windows.filter((w: string) => w !== 'notice'))
    expect(cap.permissions.sort()).toEqual(
      ['core:window:allow-internal-toggle-maximize', 'core:window:allow-is-maximized', 'core:window:allow-minimize', 'core:window:allow-start-dragging', 'core:window:allow-toggle-maximize'].sort()
    )
  })
})
