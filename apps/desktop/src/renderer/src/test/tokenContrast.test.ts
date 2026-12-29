// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Text and focus contrast from the theme tokens themselves (GUI-033, GUI-034):
 * the faintest text colour (`--text-3`, and the Progress window's
 * `--pw-text-3`) is at least 4.5:1 (WCAG AA, normal text) on every surface it
 * is drawn on, selected rows included, in both themes; the focus ring is at
 * least 3:1 (non-text contrast) on the raised surface a menu's active item
 * sits on. The table is printed so the log shows every pair measured.
 */
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { describe, expect, it } from 'vitest'

const styles = resolve(__dirname, '../styles')
const tokens = readFileSync(resolve(styles, 'tokens.css'), 'utf8').replace(/\r\n/g, '\n')
const desktop = readFileSync(resolve(styles, 'desktop.css'), 'utf8').replace(/\r\n/g, '\n')

/** The hex colours a block declares, from the first `opener` at or after `marker`. */
function block(css: string, opener: string, marker?: string): Map<string, string> {
  const from = marker ? css.lastIndexOf(opener, css.indexOf(marker)) : css.indexOf(opener)
  expect(from, opener).toBeGreaterThan(-1)
  const body = css.slice(css.indexOf('{', from) + 1, css.indexOf('\n}', from))
  return new Map(Array.from(body.matchAll(/(--[\w-]+):\s*(#[0-9a-fA-F]{6})\s*;/g)).map((m) => [m[1], m[2].toLowerCase()]))
}

function luminance(hex: string): number {
  const [r, g, b] = [1, 3, 5].map((i) => parseInt(hex.slice(i, i + 2), 16) / 255).map((c) => (c <= 0.04045 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4))
  return 0.2126 * r + 0.7152 * g + 0.0722 * b
}

function contrast(a: string, b: string): number {
  const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x)
  return (hi + 0.05) / (lo + 0.05)
}

/** Where `--text-3` is drawn: every surface, the selected rows' included. */
const SURFACES = ['--bg', '--topbar', '--chrome', '--panel', '--surface', '--surface-table', '--surface-head', '--surface-pane', '--surface-elevated', '--surface-selected', '--raised', '--input', '--selected', '--selected-focus']
/** The Progress window's own surfaces. */
const PW_SURFACES = ['--pw-bg', '--pw-head', '--pw-card', '--pw-btn', '--pw-btn-hover', '--pw-tile-bg']

for (const theme of ['dark', 'light'] as const) {
  describe(`${theme} theme contrast`, () => {
    const shared = block(tokens, `:root[data-theme='${theme}']`)
    const pw = block(desktop, theme === 'dark' ? ':root' : `:root[data-theme='light']`, theme === 'dark' ? '--pw-bg: #070d10' : '--pw-bg: #f3f6f9')

    it('--text-3 is at least 4.5:1 on every surface it is drawn on (GUI-034)', () => {
      const fg = shared.get('--text-3')!
      const rows = SURFACES.filter((s) => shared.has(s)).map((s) => [s, shared.get(s)!, contrast(fg, shared.get(s)!)] as const)
      console.log(`${theme} --text-3 ${fg}\n` + rows.map(([s, v, r]) => `  ${s} ${v} ${r.toFixed(2)}`).join('\n'))
      expect(rows.length).toBeGreaterThanOrEqual(12)
      expect(rows.filter(([, , r]) => r < 4.5).map(([s, , r]) => `${s} ${r.toFixed(2)}`)).toEqual([])
    })

    it("the Progress window's --pw-text-3 is at least 4.5:1 on its surfaces (GUI-034)", () => {
      const fg = pw.get('--pw-text-3')!
      const rows = PW_SURFACES.filter((s) => pw.has(s)).map((s) => [s, pw.get(s)!, contrast(fg, pw.get(s)!)] as const)
      console.log(`${theme} --pw-text-3 ${fg}\n` + rows.map(([s, v, r]) => `  ${s} ${v} ${r.toFixed(2)}`).join('\n'))
      expect(rows.length).toBeGreaterThanOrEqual(3)
      expect(rows.filter(([, , r]) => r < 4.5).map(([s, , r]) => `${s} ${r.toFixed(2)}`)).toEqual([])
    })

    it('the focus ring is at least 3:1 on a raised menu item (GUI-033)', () => {
      for (const s of ['--raised', '--surface-elevated']) {
        const r = contrast(shared.get('--focus')!, shared.get(s)!)
        console.log(`${theme} --focus ${shared.get('--focus')} on ${s} ${r.toFixed(2)}`)
        expect(r, s).toBeGreaterThanOrEqual(3)
      }
    })
  })
}
