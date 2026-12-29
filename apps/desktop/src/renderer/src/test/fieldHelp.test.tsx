// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Every Options page: each field's help is its control's description
 * (V1 master register GUI-093). A help text no control points to is never
 * read out with it. The axe run in the real app stays W2.
 */
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { describe, expect, it } from 'vitest'
import { ipc } from './setup'
import { renderWith, view } from './harness'
import { OptionsWindow } from '../windows/OptionsWindow'

/** Help texts on the page shown that no control's aria-describedby names. */
function unlinked(): string[] {
  const described = new Set(
    Array.from(document.querySelectorAll('[aria-describedby]')).flatMap((el) => (el.getAttribute('aria-describedby') ?? '').split(/\s+/).filter(Boolean))
  )
  return Array.from(document.querySelectorAll<HTMLElement>('.field-help'))
    .filter((h) => !h.id || !described.has(h.id))
    .map((h) => `${h.id || '(no id)'}: ${(h.textContent ?? '').slice(0, 60)}`)
}

describe('field help is linked on every Options page (GUI-093)', () => {
  it('each .field-help is named by the aria-describedby of a control', async () => {
    // What the shell answers on the pages that ask it.
    ipc.handlers.set('browser_policy', () => ({ allow_private: false, refused_browsers: [], insecure_http: 'ask' }))
    ipc.handlers.set('browser_trusted_http_sites', () => [])
    for (const list of ['cloud_providers', 'cloud_connections', 'cloud_destination_rules', 'cloud_rules_without_destination', 'rules', 'watches', 'quotas', 'tags', 'saved_filters', 'rss_feeds', 'site_logins', 'sources']) {
      ipc.handlers.set(list, () => [])
    }
    await renderWith(<OptionsWindow />, { view: view([]), prefs: { detailLevel: 'advanced' } })
    const nav = screen.getByRole('navigation', { name: /Options/ })
    const pages = within(nav)
      .getAllByRole('button')
      .filter((b) => b.classList.contains('page-tab'))
      .map((b) => b.textContent?.trim() ?? '')
    expect(pages.length).toBeGreaterThan(10)
    const problems: string[] = []
    for (const name of pages) {
      fireEvent.click(within(nav).getAllByRole('button').find((b) => b.classList.contains('page-tab') && b.textContent?.trim() === name) as HTMLElement)
      try {
        await waitFor(() => expect(within(nav).getAllByRole('button').find((b) => b.getAttribute('aria-current') === 'page')?.textContent?.trim()).toBe(name), { timeout: 3000 })
      } catch {
        problems.push(`${name}: could not be shown (${document.querySelector('[role=alertdialog]')?.textContent ?? 'no dialog'})`)
        continue
      }
      // Let a page that reads its settings on open settle.
      await new Promise((r) => setTimeout(r, 0))
      for (const u of unlinked()) problems.push(`${name} › ${u}`)
    }
    expect(problems).toEqual([])
  }, 60_000)
})
