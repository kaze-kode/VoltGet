// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Every Options control, page by page, at the Expert level (V1 master
 * register GUI-087): each has a name (axe's form-name rules) and a one-line
 * help text as its description. `GUI087_OUT` (a file path) also writes the
 * inventory and a readability figure for the English help texts.
 */
import fs from 'node:fs'
import axe from 'axe-core'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { describe, expect, it } from 'vitest'
import { ipc } from './setup'
import { renderWith, view } from './harness'
import { OptionsWindow } from '../windows/OptionsWindow'

const CONTROLS = 'input:not([type=hidden]), select, textarea, [role=switch], [role=checkbox], [role=radio], [role=slider], [role=combobox], [role=spinbutton]'

type Row = { page: string; control: string; name: string; help: string; fullName: string }

function shown(el: Element): boolean {
  for (let e: Element | null = el; e; e = e.parentElement) {
    if ((e as HTMLElement).hidden || e.getAttribute('aria-hidden') === 'true') return false
  }
  return true
}

function textOf(ids: string | null): string {
  return (ids ?? '')
    .split(/\s+/)
    .filter(Boolean)
    .map((id) => document.getElementById(id)?.textContent?.trim() ?? '')
    .filter(Boolean)
    .join(' ')
}

/** A label's text as a name takes it: what is hidden from assistive technology is left out. */
function spoken(label: HTMLElement): string {
  const copy = label.cloneNode(true) as HTMLElement
  copy.querySelectorAll('[aria-hidden="true"]').forEach((n) => n.remove())
  return copy.textContent?.trim() ?? ''
}

/** The control's name, as far as this page gives one: what axe checks. */
function nameOf(el: HTMLElement): string {
  const labelled = textOf(el.getAttribute('aria-labelledby'))
  if (labelled) return labelled
  if (el.getAttribute('aria-label')) return el.getAttribute('aria-label') as string
  const labels = (el as HTMLInputElement).labels
  if (labels && labels.length) return Array.from(labels).map(spoken).join(' ')
  return el.getAttribute('title') ?? ''
}

function inventory(page: string): Row[] {
  return Array.from(document.querySelectorAll<HTMLElement>(CONTROLS))
    .filter(shown)
    .map((el) => ({
      page,
      control: `${el.tagName.toLowerCase()}${el.getAttribute('type') ? `[${el.getAttribute('type')}]` : ''}${el.getAttribute('role') ? `[role=${el.getAttribute('role')}]` : ''}${el.id ? '#' + el.id : ''}`,
      name: nameOf(el).replace(/\s+/g, ' ').slice(0, 80),
      fullName: nameOf(el).replace(/\s+/g, ' '),
      help: textOf(el.getAttribute('aria-describedby')).replace(/\s+/g, ' ')
    }))
}

/** Flesch reading ease of some English text (syllables by vowel groups). */
function flesch(text: string): number {
  const sentences = Math.max(1, (text.match(/[.!?]+(\s|$)/g) ?? []).length)
  const words = text.match(/[A-Za-z][A-Za-z'’-]*/g) ?? []
  if (!words.length) return 0
  const syllables = words.reduce((n, w) => n + Math.max(1, (w.toLowerCase().replace(/e$/, '').match(/[aeiouy]+/g) ?? []).length), 0)
  return 206.835 - 1.015 * (words.length / sentences) - 84.6 * (syllables / words.length)
}

describe('every Options control has a name and one-line help (GUI-087)', () => {
  it('walks every page at the Expert level', async () => {
    ipc.handlers.set('browser_policy', () => ({ allow_private: false, refused_browsers: [], insecure_http: 'ask' }))
    ipc.handlers.set('browser_trusted_http_sites', () => [])
    for (const list of ['cloud_providers', 'cloud_connections', 'cloud_destination_rules', 'cloud_rules_without_destination', 'rules', 'watches', 'quotas', 'tags', 'saved_filters', 'rss_feeds', 'site_logins', 'sources']) {
      ipc.handlers.set(list, () => [])
    }
    await renderWith(<OptionsWindow />, { view: view([]), prefs: { detailLevel: 'expert' } })
    const nav = screen.getByRole('navigation', { name: /Options/ })
    const tab = (name: string) => within(nav).getAllByRole('button').find((b) => b.classList.contains('page-tab') && b.textContent?.trim() === name) as HTMLElement
    const pages = within(nav)
      .getAllByRole('button')
      .filter((b) => b.classList.contains('page-tab'))
      .map((b) => b.textContent?.trim() ?? '')
    expect(pages.length).toBeGreaterThan(15)
    const rows: Row[] = []
    const unnamed: string[] = []
    for (const name of pages) {
      fireEvent.click(tab(name))
      await waitFor(() => expect(within(nav).getAllByRole('button').find((b) => b.getAttribute('aria-current') === 'page')?.textContent?.trim()).toBe(name), { timeout: 3000 })
      await new Promise((r) => setTimeout(r, 0))
      rows.push(...inventory(name))
      const r = await axe.run(document.body, { runOnly: ['label', 'select-name', 'aria-input-field-name', 'aria-toggle-field-name'] })
      for (const v of r.violations) for (const n of v.nodes) unnamed.push(`${name} › ${v.id}: ${n.html.slice(0, 100)}`)
    }
    const helps = Array.from(new Set(rows.map((r) => r.help).filter(Boolean)))
    const report = {
      controls: rows.length,
      withHelp: rows.filter((r) => r.help).length,
      withoutHelp: rows.filter((r) => !r.help).map((r) => `${r.page} › ${r.control} “${r.name}”`),
      readability: { texts: helps.length, flesch: Math.round(flesch(helps.join(' ')) * 10) / 10, hardest: helps.map((h) => ({ h, f: Math.round(flesch(h)) })).sort((a, b) => a.f - b.f).slice(0, 10) },
      rows
    }
    if (process.env.GUI087_OUT) fs.writeFileSync(process.env.GUI087_OUT, JSON.stringify(report, null, 1))
    expect(unnamed).toEqual([])
    // Every control has its one line of help as its description (GUI-087;
    // 22 of 116 at 8c36b77), and says it once: never also in its name.
    expect(report.withoutHelp).toEqual([])
    expect(report.withHelp).toBe(report.controls)
    expect(rows.filter((r) => r.help && r.fullName.includes(r.help)).map((r) => `${r.page} › ${r.name}`)).toEqual([])
    // Plain language: the English help reads as plain English (Flesch ≥ 60).
    expect(report.readability.flesch).toBeGreaterThanOrEqual(60)
  }, 120_000)
})
