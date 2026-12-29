// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The approved square icon system (`82a6418`, `ui/icons.tsx`) held in the
 * source: tool windows draw icons at the registry's sizes only, buttons are
 * the product's rounded rectangle, and no button or icon container is a pill
 * or a circle. The main window is the system's reference and keeps its own
 * measured exceptions (the table's sort arrows, the inspector's file icon).
 */
import { readdirSync, readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { describe, expect, it } from 'vitest'
import { ICON } from '../ui/icons'

const src = resolve(__dirname, '..')
const css = readFileSync(resolve(src, 'styles/desktop.css'), 'utf8')
const rule = (selector: string): string => {
  const at = css.indexOf(`\n${selector} {`)
  expect(at, selector).toBeGreaterThan(-1)
  return css.slice(at, css.indexOf('}', at))
}

describe('the square icon system', () => {
  it('tool windows draw icons at the registry’s sizes only', () => {
    const allowed = new Set<number>(Object.values(ICON))
    const off: string[] = []
    for (const f of readdirSync(resolve(src, 'windows')).filter((x) => x.endsWith('.tsx'))) {
      const text = readFileSync(resolve(src, 'windows', f), 'utf8')
      for (const m of text.matchAll(/size=\{(\d+)\}/g)) if (!allowed.has(Number(m[1]))) off.push(`${f}: ${m[1]}`)
    }
    expect(off).toEqual([])
  })

  it('buttons and fields are the rounded rectangle; a small icon-only button is a square', () => {
    expect(rule('.btn')).toContain('border-radius: var(--r2)')
    expect(rule('.input')).toContain('border-radius: var(--r2)')
    expect(rule('.btn.icon-only')).toContain('border-radius: var(--r1)')
    expect(rule('.pw-fig-icon')).toContain('border-radius: var(--r2)')
  })

  it('no button, chip, tag or icon tile is drawn as a pill or a circle', () => {
    for (const selector of ['.btn', '.chip', '.tb-btn', '.scope-chip', '.bs-tag', '.pw-fig-icon', '.props-head-tile', '.props-nav-item']) {
      expect(rule(selector), selector).not.toMatch(/border-radius:\s*(999px|50%)/)
    }
  })
})
