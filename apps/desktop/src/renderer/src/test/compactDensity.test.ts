// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Premium Compact density (Owner Override 03): less wasted space, the same
 * readability. Spacing went first and type second — the working text stays at
 * 13 px — and every window takes its sizes from the shared tokens, so these
 * are the numbers the design was measured and qualified with.
 */

import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { describe, expect, it } from 'vitest'
import { ROW_HEIGHT } from '../main/DownloadTable'

const read = (p: string): string => readFileSync(resolve(__dirname, p), 'utf8').replace(/\r\n/g, '\n')
const tokens = read('../styles/tokens.css')
const css = read('../styles/desktop.css')
const token = (name: string): string => {
  const m = tokens.match(new RegExp(`\\n  ${name}: ([^;]+);`))
  expect(m, name).not.toBeNull()
  return m![1]
}
const rule = (sel: string): string => {
  const i = css.indexOf(`\n${sel} {`)
  expect(i, sel).toBeGreaterThan(-1)
  return css.slice(i, css.indexOf('\n}', i))
}

describe('the compact density', () => {
  it('takes in the main window’s rows a few pixels each, not the working type', () => {
    expect(token('--titlebar-h')).toBe('34px')
    expect(token('--menubar-h')).toBe('28px')
    expect(token('--toolbar-h')).toBe('52px')
    expect(token('--row-h')).toBe('37px')
    expect(token('--thead-h')).toBe('30px')
    expect(token('--statusbar-h')).toBe('28px')
    expect(token('--control-h')).toBe('28px')
    expect(token('--menu-item-h')).toBe('26px')
    // The working type is unchanged.
    expect(token('--fs')).toBe('13px')
    // The table's virtual rows are placed with the same height CSS draws them at.
    expect(ROW_HEIGHT.normal).toBe(37)
  })

  it('gives menus, pages and forms the shared rhythm', () => {
    expect(rule('.menu-item')).toMatch(/min-height: var\(--menu-item-h\);/)
    expect(rule('.page')).toMatch(/padding: var\(--page-pad\);[\s\S]*gap: var\(--page-gap\);/)
    expect(rule('.opt-section')).toMatch(/gap: var\(--stack-gap\);/)
    expect(rule('.opt-help')).toMatch(/line-height: var\(--help-lh\);/)
    expect(token('--page-pad')).toBe('14px')
    expect(token('--stack-gap')).toBe('6px')
  })

  it('puts a label beside its control’s first line, not the middle of the control and its help', () => {
    expect(rule('.field')).toMatch(/align-items: start;/)
    expect(rule('.field-label')).toMatch(/padding-top: calc\(\(var\(--control-h\) - var\(--fs\) \* var\(--lh\)\) \/ 2\);/)
    // Stacked (a narrow window), the label is above its control and needs no offset.
    const narrow = css.slice(css.indexOf('@media (max-width: 560px) {\n  .field {'))
    expect(narrow.slice(0, narrow.indexOf('\n}'))).toMatch(/\.field-label \{\n\s+padding-top: 0;/)
  })

  it('lets two fields share a row only when their panel has room, not the window (Properties › Peers)', () => {
    expect(rule('.props-panel')).toMatch(/container-type: inline-size;/)
    expect(css).toMatch(/@container \(max-width: 560px\) \{\n  \.field-pair \{\n    grid-template-columns: 1fr;/)
  })

  it('keeps High Contrast meaningful: an unavailable menu command in the system grey, a title-bar button under the pointer highlighted', () => {
    const hc = css.split('@media (forced-colors: active) {').slice(1).join('\n')
    expect(hc).toMatch(/\.menu-item\.disabled \{\n\s+color: GrayText;/)
    expect(hc).toMatch(/\.menu-item\.disabled\.active \{[^}]*outline: 2px solid Highlight;/)
    expect(hc).toMatch(/\.pw-caption:hover \{\n\s+forced-color-adjust: none;\n\s+background: Highlight;/)
  })
})
