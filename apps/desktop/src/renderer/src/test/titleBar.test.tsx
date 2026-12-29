// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The main window's own title bar (Owner Addendum 02) and its signature edge
 * (Addendum 02A): one bar where Windows' was, the window's controls working,
 * the system menu on a right-click, the maximize button's place told to the
 * shell (Snap Layouts) and its hover shown when the shell reports it.
 */

import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { afterEach, beforeEach, describe, expect, it } from 'vitest'
import { act, fireEvent, waitFor, within } from '@testing-library/react'
import { focusListeners, ipc, windowApi } from './setup'
import { renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import { OptionsWindow } from '../windows/OptionsWindow'
import { SchedulerWindow } from '../windows/SchedulerWindow'

const here = (p: string): string => readFileSync(resolve(__dirname, p), 'utf8')

// jsdom lays nothing out: the maximize button sits where it does at the
// default size (the last-but-one of three 46-wide buttons in a 1180 bar).
const rectOf = Object.getOwnPropertyDescriptor(Element.prototype, 'getBoundingClientRect')!
beforeEach(() => {
  Object.defineProperty(Element.prototype, 'getBoundingClientRect', {
    configurable: true,
    value(this: Element) {
      if (this.classList.contains('pw-caption') && this.closest('.titlebar')) {
        const i = Array.from(this.parentElement!.children).indexOf(this)
        const rtl = document.documentElement.dir === 'rtl'
        const left = rtl ? (2 - i) * 46 : 1042 + i * 46
        return { left, top: 0, width: 46, height: 34, right: left + 46, bottom: 34, x: left, y: 0, toJSON: () => ({}) } as DOMRect
      }
      return rectOf.value!.call(this)
    }
  })
})
afterEach(() => {
  Object.defineProperty(Element.prototype, 'getBoundingClientRect', rectOf)
  document.documentElement.removeAttribute('dir')
})

const bar = (): HTMLElement => document.querySelector('.titlebar') as HTMLElement

describe('the main window’s own title bar', () => {
  it('is one bar, first in the window, the menu bar right under it: the V, VoltGet, and the window’s three buttons', async () => {
    const { container } = await renderWith(<MainWindow />, { view: view([]) })
    expect(container.querySelectorAll('.titlebar').length).toBe(1)
    const app = container.querySelector('.app')!
    expect(app.firstElementChild).toBe(bar())
    expect(bar().nextElementSibling?.classList.contains('menubar')).toBe(true)
    expect(bar().querySelector('svg.titlebar-logo')).toBeTruthy()
    expect(bar().querySelector('.titlebar-title')!.textContent).toBe('VoltGet')
    expect(within(bar()).getAllByRole('button').map((b) => b.getAttribute('aria-label'))).toEqual(['Minimize', 'Maximize', 'Close'])
    // The whole bar drags the window, every part of it that is not a control.
    expect(bar().getAttribute('data-tauri-drag-region')).toBe('deep')
  })

  it('its buttons minimize, maximize and close this window', async () => {
    await renderWith(<MainWindow />, { view: view([]) })
    const b = within(bar())
    windowApi.minimize.mockClear()
    windowApi.toggleMaximize.mockClear()
    windowApi.close.mockClear()
    fireEvent.click(b.getByRole('button', { name: 'Minimize' }))
    fireEvent.click(b.getByRole('button', { name: 'Maximize' }))
    fireEvent.click(b.getByRole('button', { name: 'Close' }))
    await waitFor(() => expect(windowApi.close).toHaveBeenCalledTimes(1))
    expect(windowApi.minimize).toHaveBeenCalledTimes(1)
    expect(windowApi.toggleMaximize).toHaveBeenCalledTimes(1)
  })

  it('a right-click on the bar opens the window’s system menu at the pointer; on its buttons, nothing', async () => {
    await renderWith(<MainWindow />, { view: view([]) })
    fireEvent.contextMenu(bar().querySelector('.titlebar-title')!)
    await waitFor(() => expect(ipc.called('caption_system_menu')).toEqual([{ atPointer: true }]))
    fireEvent.contextMenu(within(bar()).getByRole('button', { name: 'Close' }))
    await new Promise((r) => setTimeout(r, 50))
    expect(ipc.called('caption_system_menu').length).toBe(1)
  })

  it('tells the shell where its maximize button is — again when it moves to the other end (right to left) — and shows the hover and press the shell reports', async () => {
    await renderWith(<MainWindow />, { view: view([]) })
    await waitFor(() => expect(ipc.called('caption_max_rect').at(-1)).toEqual({ rect: { x: 1088, y: 0, width: 46, height: 34 } }))
    // Arabic: the page mirrors and the button is now near the start.
    act(() => document.documentElement.setAttribute('dir', 'rtl'))
    await waitFor(() => expect(ipc.called('caption_max_rect').at(-1)).toEqual({ rect: { x: 46, y: 0, width: 46, height: 34 } }))
    const max = within(bar()).getByRole('button', { name: 'Maximize' })
    act(() => ipc.emit('voltget://caption_max', { hover: true, pressed: false }))
    await waitFor(() => expect(max.classList.contains('is-hot')).toBe(true))
    expect(max.classList.contains('is-down')).toBe(false)
    act(() => ipc.emit('voltget://caption_max', { hover: true, pressed: true }))
    await waitFor(() => expect(max.classList.contains('is-down')).toBe(true))
    act(() => ipc.emit('voltget://caption_max', { hover: false, pressed: false }))
    await waitFor(() => expect(max.classList.contains('is-hot')).toBe(false))
    // Minimize and close have no hit window: they are the page's own.
    expect(within(bar()).getByRole('button', { name: 'Minimize' }).classList.contains('is-hot')).toBe(false)
  })

  it('dims while another window is active, and shows the maximized state', async () => {
    windowApi.isMaximized.mockResolvedValue(true)
    try {
      const { container } = await renderWith(<MainWindow />, { view: view([]) })
      const app = container.querySelector('.app')!
      await waitFor(() => expect(app.classList.contains('is-max')).toBe(true))
      expect(within(bar()).getByRole('button', { name: 'Restore' })).toBeTruthy()
      expect(app.classList.contains('is-inactive')).toBe(false)
      act(() => focusListeners.forEach((cb) => cb({ payload: false })))
      await waitFor(() => expect(app.classList.contains('is-inactive')).toBe(true))
      act(() => focusListeners.forEach((cb) => cb({ payload: true })))
      await waitFor(() => expect(app.classList.contains('is-inactive')).toBe(false))
    } finally {
      windowApi.isMaximized.mockResolvedValue(false)
    }
  })
})

describe('every tool window has the same title bar (Owner Override 04)', () => {
  it('Options: the V, the window’s title, its three buttons; the bar first, dragging the window', async () => {
    const { container } = await renderWith(<OptionsWindow />, { view: view([]) })
    const tool = container.querySelector('.tool')!
    expect(tool.classList.contains('has-titlebar')).toBe(true)
    expect(tool.firstElementChild).toBe(bar())
    expect(container.querySelectorAll('.titlebar').length).toBe(1)
    expect(bar().querySelector('svg.titlebar-logo')).toBeTruthy()
    expect(bar().querySelector('.titlebar-title')!.textContent).toBe('Options — VoltGet')
    expect(within(bar()).getAllByRole('button').map((b) => b.getAttribute('aria-label'))).toEqual(['Minimize', 'Maximize', 'Close'])
    expect(bar().getAttribute('data-tauri-drag-region')).toBe('deep')
    // Snap Layouts on its maximize button, as the main window's.
    await waitFor(() => expect(ipc.called('caption_max_rect').at(-1)).toEqual({ rect: { x: 1088, y: 0, width: 46, height: 34 } }))
  })

  it('its buttons act on this window; a right-click and Alt+Space open the system menu', async () => {
    await renderWith(<SchedulerWindow />, { view: view([]) })
    const b = within(bar())
    windowApi.minimize.mockClear()
    windowApi.toggleMaximize.mockClear()
    windowApi.close.mockClear()
    fireEvent.click(b.getByRole('button', { name: 'Minimize' }))
    fireEvent.click(b.getByRole('button', { name: 'Maximize' }))
    fireEvent.click(b.getByRole('button', { name: 'Close' }))
    await waitFor(() => expect(windowApi.close).toHaveBeenCalledTimes(1))
    expect(windowApi.minimize).toHaveBeenCalledTimes(1)
    expect(windowApi.toggleMaximize).toHaveBeenCalledTimes(1)
    fireEvent.contextMenu(bar().querySelector('.titlebar-title')!)
    await waitFor(() => expect(ipc.called('caption_system_menu')).toEqual([{ atPointer: true }]))
    // Alt+Space: under the bar's start, as Windows puts it.
    fireEvent.keyDown(window, { key: ' ', code: 'Space', altKey: true })
    await waitFor(() => expect(ipc.called('caption_system_menu')).toEqual([{ atPointer: true }, { atPointer: false }]))
    // Space alone types a space.
    fireEvent.keyDown(window, { key: ' ', code: 'Space' })
    await new Promise((r) => setTimeout(r, 30))
    expect(ipc.called('caption_system_menu').length).toBe(2)
  })

  it('dims while another window is active and shows the maximized state, as the main window’s', async () => {
    windowApi.isMaximized.mockResolvedValue(true)
    try {
      const { container } = await renderWith(<SchedulerWindow />, { view: view([]) })
      const tool = container.querySelector('.tool')!
      await waitFor(() => expect(tool.classList.contains('is-max')).toBe(true))
      expect(within(bar()).getByRole('button', { name: 'Restore' })).toBeTruthy()
      act(() => focusListeners.forEach((cb) => cb({ payload: false })))
      await waitFor(() => expect(tool.classList.contains('is-inactive')).toBe(true))
    } finally {
      windowApi.isMaximized.mockResolvedValue(false)
    }
  })

  it('names the window in the language shown, right to left in Arabic', async () => {
    await renderWith(<SchedulerWindow />, { view: view([]), locale: 'ar' })
    const title = bar().querySelector('.titlebar-title')!.textContent!
    expect(title).toMatch(/VoltGet$/)
    expect(title).not.toMatch(/Scheduler/)
    expect(within(bar()).getAllByRole('button').length).toBe(3)
  })

  it('the shell gives every window its own chrome: no system caption, the bar’s height added, Snap Layouts where it can maximize', () => {
    const rs = here('../../../../src-tauri/src/windows.rs')
    expect(rs).toMatch(/\.decorations\(false\)/)
    expect(rs).not.toMatch(/\.decorations\(!/)
    expect(rs).toMatch(/pub const TITLE_BAR_H: f64 = 34\.0;/)
    expect(here('../styles/tokens.css')).toMatch(/--titlebar-h: 34px;/)
    expect(rs).toMatch(/if maximizable\(kind\) && kind != WindowKind::Progress \{[\s\S]*?caption::install/)
    expect(rs).toMatch(/\.maximizable\(maximizable\(kind\)\)/)
  })
})

describe('the main window’s edge (Addendum 02A), every tool window’s too (Override 04)', () => {
  const css = here('../styles/desktop.css').replace(/\r\n/g, '\n')
  const tokens = here('../styles/tokens.css').replace(/\r\n/g, '\n')
  const rule = (sel: string): string => {
    const i = css.indexOf(`\n${sel} {`)
    expect(i, sel).toBeGreaterThan(-1)
    return css.slice(i, css.indexOf('\n}', i))
  }

  it('is a 1 px line, Volt yellow #FFE500 gathering at two corners, drawn over everything and never in the way', () => {
    const edge = rule('.app::after,\n.tool.has-titlebar::after')
    expect(edge).toMatch(/padding: 1px;/)
    expect(edge).toMatch(/pointer-events: none;/)
    expect(edge).toMatch(/radial-gradient\([^)]*at 0 0, var\(--main-edge-glow\)/)
    expect(edge).toMatch(/radial-gradient\([^)]*at 100% 100%, var\(--main-edge-glow\)/)
    expect(edge).not.toMatch(/animation|box-shadow/)
    // Dark: #FFE500 itself, quieter than the Progress window's (0.82).
    expect(tokens).toMatch(/--main-edge-glow: rgb\(255 229 0 \/ 0\.5\);/)
    expect(tokens).toMatch(/--main-edge-glow-idle: rgb\(255 229 0 \/ 0\.18\);/)
  })

  it('is quieter while another window is active, absent when maximized, and the system’s colour in High Contrast', () => {
    expect(rule('.app.is-inactive::after,\n.tool.has-titlebar.is-inactive::after')).toMatch(/var\(--main-edge-glow-idle\)/)
    expect(rule('.app.is-max::after,\n.tool.has-titlebar.is-max::after')).toMatch(/display: none;/)
    const hc = css.slice(css.indexOf('@media (forced-colors: active) {\n  .app::after,\n  .tool.has-titlebar::after'))
    expect(hc.slice(0, hc.indexOf('\n}'))).toMatch(/background: CanvasText;/)
  })
})

describe('title bar and menu bar: one top surface, #070D10 in Dark (Owner Final Refinement §1)', () => {
  const css = here('../styles/desktop.css').replace(/\r\n/g, '\n')
  const tokens = here('../styles/tokens.css').replace(/\r\n/g, '\n')
  const rule = (sel: string): string => {
    const i = css.indexOf(`\n${sel} {`)
    expect(i, sel).toBeGreaterThan(-1)
    return css.slice(i, css.indexOf('\n}', i))
  }
  const background = (sel: string): string => rule(sel).match(/\n  background: ([^;]+);/)![1]
  const themeBlock = (head: string): string => {
    const i = tokens.indexOf(head)
    expect(i, head).toBeGreaterThan(-1)
    return tokens.slice(i, tokens.indexOf('\n}', i))
  }

  it('paints the title bar and the menu bar with one shared token, and no line, band or shadow between them', () => {
    expect(background('.titlebar')).toBe('var(--topbar)')
    expect(background('.menubar')).toBe('var(--topbar)')
    for (const sel of ['.titlebar', '.menubar']) expect(rule(sel), sel).not.toMatch(/border|box-shadow|outline|background-image|gradient/)
    // Nothing else styles either bar's background (a later override would split them again).
    expect(css.match(/\n\.(?:titlebar|menubar)[^{\n]*\{[^}]*\n  background/g)!.length).toBe(2)
    expect(css).not.toMatch(/\.(?:titlebar|menubar)[^{]*\{[^}]*background(?:-color)?: (?!var\(--topbar\))/)
    // The toolbar keeps its own chrome step and its closing line.
    expect(background('.toolbar')).toBe('var(--chrome)')
    expect(rule('.toolbar')).toMatch(/border-bottom: 1px solid var\(--border\);/)
  })

  it('the token is the Obsidian base #070D10 in Dark and the Light base in Light — never #0C1519, never a dark band in Light', () => {
    const dark = themeBlock(":root,\n:root[data-theme='dark'] {")
    const light = themeBlock(":root[data-theme='light'] {")
    expect(dark).toMatch(/\n  --topbar: #070d10;/)
    expect(dark).toMatch(/\n  --bg: #070d10;/)
    expect(light).toMatch(/\n  --topbar: #f5f8fe;/)
    expect(light).toMatch(/\n  --bg: #f5f8fe;/)
    // The toolbar's surface stays a step apart in both themes.
    expect(dark).toMatch(/\n  --chrome: #0c1519;/)
    expect(light).toMatch(/\n  --chrome: #eef2f7;/)
    expect(rule('.titlebar')).not.toMatch(/#[0-9a-f]{3,8}\b|rgb\(/i)
  })
})

describe('the shell gives the main window its own title bar', () => {
  it('no system caption; Windows’ frame, corners and Snap Layouts; title-bar rights for main and Progress only', () => {
    const conf = JSON.parse(here('../../../../src-tauri/tauri.conf.json'))
    const main = conf.app.windows.find((w: { label: string }) => w.label === 'main')
    expect(main.decorations).toBe(false)
    expect(main.shadow).toBe(true)
    const lib = here('../../../../src-tauri/src/lib.rs')
    expect(lib).toMatch(/windows::own_frame\(&main\);\s*\n\s*caption::install\(&main\);/)
    const bridge = here('../../../../src-tauri/src/bridge.rs')
    expect(bridge).toContain('crate::caption::caption_max_rect,')
    expect(bridge).toContain('crate::caption::caption_system_menu,')
    const caption = here('../../../../src-tauri/src/caption.rs')
    // The documented contract for a custom title bar's maximize button.
    expect(caption).toMatch(/WM_NCHITTEST => return HTMAXBUTTON as LRESULT/)
  })
})
