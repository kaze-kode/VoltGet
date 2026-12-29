// SPDX-License-Identifier: AGPL-3.0-only
/**
 * axe on the dialogs whose structure was in question (V1 master register
 * GUI-046) and on those changed in W1: no ARIA role, name, state or
 * structure violation. Run with axe-core (pinned, a test dependency only).
 *
 * jsdom lays nothing out, so the rules that need real rendering are off
 * here: colour contrast is held by tokenContrast.test.ts from the theme
 * tokens, and the rest is the W2 axe run in the real app.
 */
import axe from 'axe-core'
import { fireEvent, screen, within } from '@testing-library/react'
import { describe, expect, it, vi } from 'vitest'
import { ipc } from './setup'
import { renderWith, view } from './harness'
import { CustomizeToolbar } from '../main/Toolbar'
import { CompletionCountdown } from '../main/CompletionCountdown'
import { BatchWindow } from '../windows/BatchWindow'

const LAYOUT_ONLY = ['color-contrast', 'color-contrast-enhanced', 'target-size', 'region', 'scrollable-region-focusable']

/** axe's violations in `root`, as "rule: what" lines, for a readable failure. */
async function violations(root: Element): Promise<string[]> {
  const r = await axe.run(root, { rules: Object.fromEntries(LAYOUT_ONLY.map((id) => [id, { enabled: false }])) })
  return r.violations.map((v) => `${v.id} (${v.impact}): ${v.nodes.map((n) => n.target.join(' ')).join(', ')}`)
}

describe('axe (GUI-046)', () => {
  it('Customize Toolbar: no ARIA role violations, a group of checkboxes, never a listbox of them', async () => {
    await renderWith(<CustomizeToolbar items={['add', 'resume', 'pause']} onSave={vi.fn()} onClose={() => undefined} />)
    const group = screen.getByRole('group', { name: 'Customize Toolbar…' })
    expect(within(group).getAllByRole('checkbox').length).toBeGreaterThan(2)
    const found = await violations(document.body)
    expect(found).toEqual([])
  })

  it('a listbox holding checkboxes is what axe catches (the check is real)', async () => {
    document.body.innerHTML = '<div role="listbox" aria-label="Commands"><input type="checkbox" aria-label="Add"></div>'
    const found = await violations(document.body)
    expect(found.join('\n')).toMatch(/aria-required-children/)
    document.body.innerHTML = ''
  })

  it('the completion countdown, also after a failed cancel (GUI-050)', async () => {
    ipc.handlers.set('completion_pending', () => ({ action: { kind: 'shutdown' }, at_unix_ms: Date.now() + 60_000, generation: 1 }))
    ipc.handlers.set('completion_cancel', () => {
      throw { kind: 'internal', message: 'no answer' }
    })
    await renderWith(<CompletionCountdown />)
    const dialog = await screen.findByRole('alertdialog')
    expect(await violations(document.body)).toEqual([])
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }))
    await within(dialog).findByRole('button', { name: 'Retry Cancel' })
    expect(await violations(document.body)).toEqual([])
  })

  it('Batch with a preview of links to choose from (GUI-067)', async () => {
    await renderWith(<BatchWindow />, { view: view([]) })
    fireEvent.change(screen.getByLabelText('Links'), { target: { value: 'https://example.com/a.zip\nhttps://example.com/b.zip' } })
    await screen.findByRole('table', { name: 'Preview' })
    expect(await violations(document.body)).toEqual([])
  })
})
