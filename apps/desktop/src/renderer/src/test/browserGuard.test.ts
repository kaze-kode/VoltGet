// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The web view's browser behaviour never reaches the user: reload, print,
 * view source, zoom, history, its own context menu.
 */
import { afterEach, describe, expect, it } from 'vitest'
import { editable, installBrowserGuard, isBrowserKey } from '../app/browserGuard'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'

const css = readFileSync(join(__dirname, '..', 'styles', 'desktop.css'), 'utf8')

const key = (k: string, mods: Partial<Record<'ctrlKey' | 'shiftKey' | 'altKey' | 'metaKey', boolean>> = {}) => ({
  key: k,
  ctrlKey: false,
  shiftKey: false,
  altKey: false,
  metaKey: false,
  ...mods
})

describe('High Contrast', () => {
  it('keeps progress, selection and focus visible under forced colours', () => {
    const at = css.indexOf('@media (forced-colors: active)')
    expect(at).toBeGreaterThan(-1)
    const block = css.slice(at)
    for (const selector of ['.bar i', '.row.selected', '.chip.on', '.nav-item.active', '.tab.active', '.input:focus', ':focus-visible']) {
      expect(block, selector).toContain(selector)
    }
    expect(block).toContain('Highlight')
  })
})

describe('the browser guard', () => {
  let remove: (() => void) | undefined
  afterEach(() => remove?.())

  it('knows the browser keys, and leaves editing and the app alone', () => {
    for (const [k, m] of [
      ['F5', {}],
      ['r', { ctrlKey: true }],
      ['R', { ctrlKey: true, shiftKey: true }],
      ['p', { ctrlKey: true }],
      ['u', { ctrlKey: true }],
      ['s', { ctrlKey: true }],
      ['F7', {}],
      ['=', { ctrlKey: true }],
      ['-', { ctrlKey: true }],
      ['0', { ctrlKey: true }],
      ['ArrowLeft', { altKey: true }],
      ['F12', {}],
      ['I', { ctrlKey: true, shiftKey: true }]
    ] as const) {
      expect(isBrowserKey(key(k, m)), `${k} ${JSON.stringify(m)}`).toBe(true)
    }
    for (const [k, m] of [
      ['c', { ctrlKey: true }],
      ['v', { ctrlKey: true }],
      ['x', { ctrlKey: true }],
      ['a', { ctrlKey: true }],
      ['z', { ctrlKey: true }],
      ['a', {}],
      ['Enter', { altKey: true }],
      ['Delete', {}],
      ['ArrowLeft', {}]
    ] as const) {
      expect(isBrowserKey(key(k, m)), `${k} ${JSON.stringify(m)}`).toBe(false)
    }
    // A development build keeps its developer tools.
    expect(isBrowserKey(key('F12'), true)).toBe(false)
    expect(isBrowserKey(key('I', { ctrlKey: true, shiftKey: true }), true)).toBe(false)
    expect(isBrowserKey(key('F5'), true)).toBe(true)
  })

  it('prevents the browser default but lets the event reach the app', () => {
    remove = installBrowserGuard(window, false)
    let seen = false
    const mine = (e: KeyboardEvent): void => {
      if (e.key === 'F5') seen = true
    }
    window.addEventListener('keydown', mine)
    const f5 = new KeyboardEvent('keydown', { key: 'F5', cancelable: true })
    window.dispatchEvent(f5)
    window.removeEventListener('keydown', mine)
    expect(f5.defaultPrevented).toBe(true)
    expect(seen).toBe(true)
    const copy = new KeyboardEvent('keydown', { key: 'c', ctrlKey: true, cancelable: true })
    window.dispatchEvent(copy)
    expect(copy.defaultPrevented).toBe(false)
  })

  it('stops Ctrl+wheel zoom and the web view context menu, except in a text field', () => {
    remove = installBrowserGuard(window, false)
    const zoom = new WheelEvent('wheel', { ctrlKey: true, cancelable: true })
    window.dispatchEvent(zoom)
    expect(zoom.defaultPrevented).toBe(true)
    const scroll = new WheelEvent('wheel', { cancelable: true })
    window.dispatchEvent(scroll)
    expect(scroll.defaultPrevented).toBe(false)

    const div = document.createElement('div')
    const input = document.createElement('input')
    document.body.append(div, input)
    const onDiv = new MouseEvent('contextmenu', { bubbles: true, cancelable: true })
    div.dispatchEvent(onDiv)
    expect(onDiv.defaultPrevented).toBe(true)
    const onInput = new MouseEvent('contextmenu', { bubbles: true, cancelable: true })
    input.dispatchEvent(onInput)
    expect(onInput.defaultPrevented).toBe(false)
    expect(editable(input)).toBe(true)
    div.remove()
    input.remove()
  })
})
