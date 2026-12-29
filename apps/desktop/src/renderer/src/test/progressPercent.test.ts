// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Owner UI Polish Addendum: the Progress percentage, smaller and clear of the
 * graph. jsdom lays nothing out, so this holds the tokens the measured layout
 * rests on (the measurements themselves: ui-scratch/o4/pct-shots.mjs in
 * headless Edge — 7 px clear collapsed, 6 px with More Details, the window
 * 736 × 404 and its expanded height unchanged).
 */

import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { describe, expect, it } from 'vitest'

const css = readFileSync(resolve(__dirname, '../styles/desktop.css'), 'utf8').replace(/\r\n/g, '\n')

/** The custom properties a rule block sets, from the block that starts at `head`. */
function tokens(head: string): Record<string, string> {
  const i = css.indexOf(head)
  expect(i, head).toBeGreaterThan(-1)
  const body = css.slice(i, css.indexOf('\n}', i))
  return Object.fromEntries([...body.matchAll(/--(pw-[a-z-]+): ([^;]+);/g)].map((m) => [m[1], m[2]]))
}

describe('the Progress percentage', () => {
  const base = tokens('\n.tool.pw2 {')
  const roomy = tokens('@media (min-width: 920px) and (min-height: 580px) {\n  .tool.pw2 {')
  const short = tokens('@media (max-height: 460px) {\n  .tool.pw2 {')

  it('is 36 px in the collapsed window and 42 px with More Details (from 40 and 46); the roomy presentation keeps 54', () => {
    expect(short['pw-pct']).toBe('36px')
    expect(base['pw-pct']).toBe('42px')
    expect(roomy['pw-pct']).toBe('54px')
  })

  it('sits below the graph, not over its foot: its column starts low enough to clear the base line', () => {
    // The digits' tops: the row's lift (negative) + this margin + the font's
    // own space above its digits (about 5 px at these sizes) — 6 to 8 px of
    // clear space measured, where the old margins (1, 3 and 8 px) left the
    // digits 4 to 8 px over the graph.
    const clear = (t: Record<string, string>): number => parseFloat(t['pw-sum-mt']) + parseFloat(t['pw-prog-mt'])
    expect(short['pw-sum-mt']).toBe('-12px')
    expect(short['pw-prog-mt']).toBe('16px')
    expect(base['pw-sum-mt']).toBe('-14px')
    expect(base['pw-prog-mt']).toBe('16px')
    expect(roomy['pw-sum-mt']).toBe('-18px')
    expect(roomy['pw-prog-mt']).toBe('20px')
    for (const t of [short, base, roomy]) expect(clear(t)).toBeGreaterThanOrEqual(2)
  })

  it('the room comes from the graph, never the window: More Details holds the graph 9 px lower than before', () => {
    expect(css).toMatch(/\n\.pw2\.with-details \.tool-body \{\n  grid-template-rows: var\(--pw-hero-open, var\(--pw-hero-max\)\) var\(--pw-graph-open, 111px\) auto auto auto minmax\(0, 1fr\);/)
    // The legend keeps its place in the graph's foot (its own lift unchanged).
    expect(short['pw-legend-mt']).toBe('14px')
    expect(base['pw-legend-mt']).toBe('18px')
  })

  it('stays centred and the strongest figure', () => {
    const rule = css.slice(css.indexOf('\n.pw2 .pw-pct {'), css.indexOf('\n}', css.indexOf('\n.pw2 .pw-pct {')))
    expect(rule).toMatch(/text-align: center;/)
    expect(rule).toMatch(/font-weight: 700;/)
    expect(rule).toMatch(/font-size: var\(--pw-pct\);/)
  })
})
