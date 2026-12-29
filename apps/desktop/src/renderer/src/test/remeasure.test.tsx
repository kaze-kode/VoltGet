// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Measured again when something other than a render changes the fit
 * (V1 master register GUI-021, GUI-022): the status bar after a shrink to
 * 960 px and after the web font arrives; the column headers' width floors
 * after the web font arrives. jsdom lays nothing out, so widths are stubbed
 * from what the page shows (the status bar's drop level, a header's text in
 * the font in force). The real-app check is L-4 (48-v1-p4-gui).
 */
import { act, screen, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { renderWith, view } from './harness'
import { StatusBar, UNKNOWN_BROWSERS } from '../main/StatusBar'
import { MainWindow } from '../main/MainWindow'

const noop = (): void => undefined
const saved = {
  scrollWidth: Object.getOwnPropertyDescriptor(HTMLElement.prototype, 'scrollWidth'),
  clientWidth: Object.getOwnPropertyDescriptor(HTMLElement.prototype, 'clientWidth'),
  clientHeight: Object.getOwnPropertyDescriptor(HTMLElement.prototype, 'clientHeight'),
  getContext: HTMLCanvasElement.prototype.getContext
}
let observers: (() => void)[] = []
let fonts: EventTarget & { status: string; ready: Promise<void> }

beforeEach(() => {
  observers = []
  vi.stubGlobal(
    'ResizeObserver',
    class {
      constructor(cb: () => void) {
        observers.push(cb)
      }
      observe(): void {}
      disconnect(): void {}
    }
  )
  // Loaded already at the first render; a later `loadingdone` is a web font
  // arriving after the first paint.
  fonts = Object.assign(new EventTarget(), { status: 'loaded', ready: Promise.resolve() })
  Object.defineProperty(document, 'fonts', { configurable: true, value: fonts })
})

afterEach(() => {
  vi.unstubAllGlobals()
  for (const [k, d] of Object.entries(saved)) {
    if (k === 'getContext') HTMLCanvasElement.prototype.getContext = d as HTMLCanvasElement['getContext']
    else if (d) Object.defineProperty(HTMLElement.prototype, k, d as PropertyDescriptor)
    else delete (HTMLElement.prototype as unknown as Record<string, unknown>)[k]
  }
  delete (document as unknown as Record<string, unknown>).fonts
})

function stubWidths(of: (el: Element) => { client: number; scroll: number } | null): void {
  Object.defineProperty(HTMLElement.prototype, 'clientWidth', { configurable: true, get(this: Element) { return of(this)?.client ?? 0 } })
  Object.defineProperty(HTMLElement.prototype, 'scrollWidth', { configurable: true, get(this: Element) { return of(this)?.scroll ?? 0 } })
}

describe('the status bar fits after a shrink and after the web font (GUI-021)', () => {
  // What the bar's items need at each drop level, in the fallback font, in
  // a wider web font and in a narrower one.
  const NEEDS = { fallback: [1300, 1100, 990, 930], web: [1360, 1150, 1040, 955], narrow: [1100, 990, 900, 850] }

  it('a shrink to 960 px steps down until every control is inside the bar', async () => {
    let width = 1400
    stubWidths((el) => (el.classList.contains('statusbar') ? { client: width, scroll: NEEDS.fallback[Number(el.getAttribute('data-drop') ?? 0)] } : null))
    await renderWith(<StatusBar view={view([])} browser={UNKNOWN_BROWSERS} onSpeedMenu={noop} onBrowser={noop} onAbout={noop} onProxy={noop} onBoost={noop} onScheduler={noop} />)
    const bar = screen.getByRole('region', { name: /status/i })
    // The observer's first report, as a real one gives when it starts.
    act(() => observers.forEach((o) => o()))
    expect(bar.getAttribute('data-drop')).toBe('0')
    // The window is made 960 px wide: no render follows, only the observer.
    width = 960
    act(() => observers.forEach((o) => o()))
    expect(bar.scrollWidth).toBeLessThanOrEqual(bar.clientWidth + 1)
    expect(bar.getAttribute('data-drop')).toBe('3')
    // Volt Boost and the limit always stay.
    expect(bar.querySelector('.sb-boost')).toBeTruthy()
    expect(bar.querySelector('.sb-limit')).toBeTruthy()
  })

  it('the web font arriving after the first paint measures the bar again', async () => {
    let font: keyof typeof NEEDS = 'fallback'
    stubWidths((el) => (el.classList.contains('statusbar') ? { client: 1000, scroll: NEEDS[font][Number(el.getAttribute('data-drop') ?? 0)] } : null))
    await renderWith(<StatusBar view={view([])} browser={UNKNOWN_BROWSERS} onSpeedMenu={noop} onBrowser={noop} onAbout={noop} onProxy={noop} onBoost={noop} onScheduler={noop} />)
    const bar = screen.getByRole('region', { name: /status/i })
    // In the fallback font, level 2 fits 1000 px.
    expect(bar.getAttribute('data-drop')).toBe('2')
    // The web font is wider: level 2 no longer fits. Nothing re-renders the
    // bar but the font's arrival.
    font = 'web'
    expect(bar.scrollWidth).toBeGreaterThan(bar.clientWidth + 1)
    act(() => {
      fonts.dispatchEvent(new Event('loadingdone'))
    })
    expect(bar.scrollWidth).toBeLessThanOrEqual(bar.clientWidth + 1)
    expect(bar.getAttribute('data-drop')).toBe('3')
  })

  it('a narrower web font gives back what the fallback font took', async () => {
    let font: keyof typeof NEEDS = 'fallback'
    stubWidths((el) => (el.classList.contains('statusbar') ? { client: 1000, scroll: NEEDS[font][Number(el.getAttribute('data-drop') ?? 0)] } : null))
    await renderWith(<StatusBar view={view([])} browser={UNKNOWN_BROWSERS} onSpeedMenu={noop} onBrowser={noop} onAbout={noop} onProxy={noop} onBoost={noop} onScheduler={noop} />)
    const bar = screen.getByRole('region', { name: /status/i })
    // The version arriving is new content and measures again by itself: let
    // it land first, so only the font can start the bar again below.
    await waitFor(() => expect(bar.querySelector('.sb-version')).toBeTruthy())
    expect(bar.getAttribute('data-drop')).toBe('2')
    // In the web font level 1 fits: the bar measures again from 0 and shows
    // the version and the network names again.
    font = 'narrow'
    act(() => {
      fonts.dispatchEvent(new Event('loadingdone'))
    })
    expect(bar.getAttribute('data-drop')).toBe('1')
  })
})

describe('column headers keep full captions once the web font is in (GUI-022)', () => {
  it('each header floor is measured again in the web font', async () => {
    // Characters are 5 px in the fallback font and 11 px in the web font:
    // "Time left" (104 px by default) then needs 117.
    let perChar = 5
    HTMLCanvasElement.prototype.getContext = (() => ({ font: '', measureText: (s: string) => ({ width: s.length * perChar }) })) as unknown as HTMLCanvasElement['getContext']
    stubWidths((el) => (el.classList.contains('table') ? { client: 4000, scroll: 4000 } : null))
    Object.defineProperty(HTMLElement.prototype, 'clientHeight', { configurable: true, get(this: Element) { return this.classList.contains('table') ? 600 : 0 } })
    await renderWith(<MainWindow />, { view: view([]) })
    const short = (): string[] => {
      const head = document.querySelector('.thead') as HTMLElement
      const widths = head.style.gridTemplateColumns.split(' ').map((w) => parseFloat(w))
      return Array.from(head.querySelectorAll('[role=columnheader]')).flatMap((th, i) => {
        if (th.getAttribute('draggable') === 'false') return [] // Name: its own width
        const label = th.querySelector('.th-label')?.textContent ?? ''
        const needs = Math.ceil(label.length * 11) + 18
        return widths[i] < needs ? [`${label}: ${widths[i]} < ${needs}`] : []
      })
    }
    // Measured in the fallback font, some captions would be cut in the web font.
    expect(short().length).toBeGreaterThan(0)
    perChar = 11
    act(() => {
      fonts.dispatchEvent(new Event('loadingdone'))
    })
    expect(short()).toEqual([])
  })
})

