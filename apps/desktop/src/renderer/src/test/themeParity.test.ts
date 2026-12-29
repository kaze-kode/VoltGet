// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Dark and Light as equal products: every colour a theme defines, the other
 * defines too — the shared tokens, and the Progress window's (`--pw-*`) and
 * the completion view's (`--cw-*`) own sets. A token only one theme has would
 * leave the other drawing the first one's colour. Light is designed for
 * itself, so its values are its own; only their presence is held here, and
 * that they differ where a surface or text colour is meant.
 */
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { describe, expect, it } from 'vitest'

const styles = resolve(__dirname, '../styles')
const tokens = readFileSync(resolve(styles, 'tokens.css'), 'utf8').replace(/\r\n/g, '\n')
const desktop = readFileSync(resolve(styles, 'desktop.css'), 'utf8').replace(/\r\n/g, '\n')

/** The custom properties a block declares, by name, from where `opener` starts to its closing brace. */
function block(css: string, opener: string, from = 0): Map<string, string> {
  const at = css.indexOf(opener, from)
  expect(at, opener).toBeGreaterThan(-1)
  const body = css.slice(css.indexOf('{', at) + 1, css.indexOf('\n}', at))
  return new Map(Array.from(body.matchAll(/(--[\w-]+):\s*([^;]+);/g)).map((m) => [m[1], m[2].trim()]))
}

const colour = (v: string): boolean => /#|rgb|hsl|color-mix|var\(--/.test(v)

/** A pure alias (`var(--x)`) follows whatever the theme gives `--x`. */
const covered = (light: Map<string, string>, k: string, v: string): boolean => {
  const alias = /^var\((--[\w-]+)\)$/.exec(v)
  return light.has(k) || (!!alias && light.has(alias[1]))
}

describe('Dark and Light define the same colours', () => {
  it('the shared tokens', () => {
    const dark = block(tokens, ":root,\n:root[data-theme='dark'] {")
    const light = block(tokens, ":root[data-theme='light'] {")
    const missing = [...dark].filter(([k, v]) => colour(v) && k !== '--focus' && !light.has(k)).map(([k]) => k)
    expect(missing).toEqual([])
    // Designed for itself, not a copy: surfaces and text differ.
    for (const k of ['--bg', '--surface', '--text', '--text-2', '--border']) expect(light.get(k), k).not.toBe(dark.get(k))
  })

  for (const prefix of ['--pw-', '--cw-']) {
    it(`the window's own ${prefix}* set`, () => {
      const first = desktop.indexOf(`\n:root {\n  ${prefix}`)
      expect(first, prefix).toBeGreaterThan(-1)
      const dark = block(desktop, ':root {', first)
      const light = block(desktop, ":root[data-theme='light'] {", first)
      const missing = [...dark].filter(([k, v]) => k.startsWith(prefix) && colour(v) && !covered(light, k, v)).map(([k]) => k)
      expect(missing).toEqual([])
      expect(light.get(`${prefix}bg`) ?? light.get(`${prefix}panel`)).toBeTruthy()
    })
  }
})
