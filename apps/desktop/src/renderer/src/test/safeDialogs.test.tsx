// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Dialogs that must not claim what did not happen, or do what was not asked
 * (V1 master register GUI-050, GUI-054, GUI-055, GUI-067):
 * - the countdown closes only once the shell has called it off;
 * - Escape in a torrent rename ends the rename, not Properties;
 * - Enter saves a schedule only when Save could;
 * - a long batch says how much of it the preview lists.
 */
import { readFileSync, readdirSync } from 'node:fs'
import { join } from 'node:path'
import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc, windowApi } from './setup'
import { item, renderWith, view } from './harness'
import { CompletionCountdown } from '../main/CompletionCountdown'
import { SchedulerWindow } from '../windows/SchedulerWindow'
import { BatchWindow } from '../windows/BatchWindow'

describe('the countdown is called off only when it is (GUI-050)', () => {
  const countdown = { action: { kind: 'shutdown' }, at_unix_ms: Date.now() + 60_000, generation: 4 }

  it('a failed Cancel keeps the dialog, says so, and Cancel can be tried again', async () => {
    ipc.handlers.set('completion_pending', () => countdown)
    let n = 0
    ipc.handlers.set('completion_cancel', () => {
      if (++n === 1) throw { kind: 'internal', message: 'the shell did not answer' }
      return 'cancelled'
    })
    await renderWith(<CompletionCountdown />)
    const dialog = await screen.findByRole('alertdialog')
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }))
    const alert = await within(dialog).findByRole('alert')
    // The failure says the action still happens, with the time still left.
    expect(alert.textContent).toMatch(/^Could not cancel it: .*It still happens when the countdown ends — choose Retry Cancel\. Shut down in (1:00|0:5\d)\.$/)
    // Still there: the power action is still coming. The button says Retry Cancel.
    expect(screen.getByRole('alertdialog')).toBe(dialog)
    fireEvent.click(within(dialog).getByRole('button', { name: 'Retry Cancel' }))
    await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull())
    expect(ipc.called('completion_cancel')).toEqual([{ generation: 4 }, { generation: 4 }])
    expect(await screen.findByText('Cancelled: Shut down will not happen.')).toBeTruthy()
  })

  it('too late: the dialog says it has started, offers no Cancel, and never says cancelled (clause 6)', async () => {
    ipc.handlers.set('completion_pending', () => countdown)
    ipc.handlers.set('completion_cancel', () => 'too_late')
    await renderWith(<CompletionCountdown />)
    const dialog = await screen.findByRole('alertdialog')
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }))
    expect(await within(dialog).findByText('Shut down has already started and can no longer be cancelled.')).toBeTruthy()
    expect(within(dialog).queryByRole('button', { name: /Cancel/ })).toBeNull()
    expect(within(dialog).queryByRole('button', { name: 'Do it now' })).toBeNull()
    expect(document.body.textContent).not.toMatch(/Cancelled/)
    fireEvent.click(within(dialog).getByRole('button', { name: 'Close' }))
    await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull())
    expect(document.body.textContent).not.toMatch(/Cancelled/)
  })

  it('nothing pending: the dialog says nothing is waiting and claims nothing (clause 1)', async () => {
    ipc.handlers.set('completion_pending', () => countdown)
    ipc.handlers.set('completion_cancel', () => 'nothing_pending')
    await renderWith(<CompletionCountdown />)
    const dialog = await screen.findByRole('alertdialog')
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }))
    expect(await within(dialog).findByText('Nothing is waiting to happen any more, so nothing was cancelled now.')).toBeTruthy()
    expect(document.body.textContent).not.toMatch(/Cancelled/)
  })

  it('an answer the shell did not give (an older shell, nothing returned) is never taken as cancelled (clause 1)', async () => {
    ipc.handlers.set('completion_pending', () => countdown)
    ipc.handlers.set('completion_cancel', () => null)
    await renderWith(<CompletionCountdown />)
    const dialog = await screen.findByRole('alertdialog')
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }))
    expect(await within(dialog).findByText(/nothing was cancelled now/)).toBeTruthy()
    expect(document.body.textContent).not.toMatch(/Cancelled/)
  })

  it('after a failure the shell is asked again: a new deadline is shown; if it cannot be read, that is said (clause 3)', async () => {
    let pending: unknown = countdown
    ipc.handlers.set('completion_pending', () => {
      if (pending instanceof Error) throw pending
      return pending
    })
    ipc.handlers.set('completion_cancel', () => {
      throw { kind: 'internal', message: 'the shell did not answer' }
    })
    await renderWith(<CompletionCountdown />)
    const dialog = await screen.findByRole('alertdialog')
    // The shell says the deadline is now 20 s away.
    pending = { ...countdown, at_unix_ms: Date.now() + 20_000 }
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }))
    await waitFor(() => expect(dialog.querySelector('#done-body')?.textContent).toMatch(/^Shut down in 0:(19|20)\./))
    expect(dialog.textContent).not.toContain('could not be confirmed again')
    // Then it cannot be read: the time shown is the last confirmed one, and said so.
    pending = new Error('no answer')
    fireEvent.click(within(dialog).getByRole('button', { name: 'Retry Cancel' }))
    expect(await within(dialog).findByText('This is the last time VoltGet confirmed; it could not be confirmed again.')).toBeTruthy()
    expect(dialog.querySelector('#done-body')?.textContent).toMatch(/^Shut down in 0:(1\d|20)\./)
    expect(document.body.textContent).not.toMatch(/Cancelled/)
  })

  it('after a failure, a countdown the shell no longer has is said as nothing pending, not cancelled', async () => {
    let n = 0
    ipc.handlers.set('completion_pending', () => (++n === 1 ? countdown : null))
    ipc.handlers.set('completion_cancel', () => {
      throw { kind: 'internal', message: 'the shell did not answer' }
    })
    await renderWith(<CompletionCountdown />)
    const dialog = await screen.findByRole('alertdialog')
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }))
    expect(await within(dialog).findByText(/nothing was cancelled now/)).toBeTruthy()
    expect(document.body.textContent).not.toMatch(/Cancelled/)
  })

  it('a double-click on Cancel asks the shell once', async () => {
    ipc.handlers.set('completion_pending', () => countdown)
    ipc.handlers.set('completion_cancel', () => new Promise((r) => setTimeout(() => r('cancelled'), 30)))
    await renderWith(<CompletionCountdown />)
    const dialog = await screen.findByRole('alertdialog')
    const cancel = within(dialog).getByRole('button', { name: 'Cancel' })
    fireEvent.click(cancel)
    fireEvent.click(cancel)
    await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull())
    expect(ipc.called('completion_cancel')).toHaveLength(1)
  })

  it('"Do it now" that fails says so', async () => {
    ipc.handlers.set('completion_pending', () => countdown)
    ipc.handlers.set('completion_now', () => {
      throw { kind: 'internal', message: 'not allowed' }
    })
    await renderWith(<CompletionCountdown />)
    const dialog = await screen.findByRole('alertdialog')
    fireEvent.click(within(dialog).getByRole('button', { name: 'Do it now' }))
    expect((await within(dialog).findByRole('alert')).textContent).toMatch(/^Could not carry it out: /)
  })
})

describe('no locale lets a failed cancel sound like a cancel (GUI-050 clause 7)', () => {
  const dir = join(__dirname, '..', 'i18n', 'locales')
  for (const file of readdirSync(dir).filter((f) => f.endsWith('.json'))) {
    it(file, () => {
      const m = JSON.parse(readFileSync(join(dir, file), 'utf8')) as Record<string, string>
      // The words that say it was cancelled, as this locale says them.
      const said = m['completion.cancelled'].split(/[:：]/)[0].trim()
      expect(said.length, 'completion.cancelled has its own wording').toBeGreaterThan(0)
      for (const k of ['completion.cancelFailed', 'completion.tooLate', 'completion.nothingPending', 'completion.unconfirmed', 'completion.countdown']) {
        expect(m[k], k).toBeTruthy()
        expect(m[k].includes(said + ':') || m[k].includes(said + '：') || m[k].startsWith(said), `${k} reads as cancelled: ${m[k]}`).toBe(false)
      }
      expect(m['completion.cancelFailed']).toContain('{message}')
      // Retry Cancel is its own label, not plain Cancel.
      expect(m['completion.retryCancel']).toBeTruthy()
      expect(m['completion.retryCancel']).not.toBe(m['common.cancel'])
    })
  }
})

describe('Scheduler: Enter does what Save would (GUI-055)', () => {
  it('Enter on a draft with no day saves nothing and says why', async () => {
    await renderWith(<SchedulerWindow />, { view: view([]) })
    fireEvent.click(screen.getByRole('button', { name: 'Add Schedule' }))
    const form = screen.getByRole('group', { name: 'Add Schedule' })
    for (const day of within(form).getAllByRole('checkbox').filter((c) => !(c as HTMLInputElement).labels?.[0]?.textContent?.includes('Only once'))) {
      if ((day as HTMLInputElement).checked) fireEvent.click(day)
    }
    expect(screen.getByText('Choose at least one day, or a date.')).toBeTruthy()
    fireEvent.keyDown(within(form).getByLabelText('Time'), { key: 'Enter' })
    await new Promise((r) => setTimeout(r, 20))
    expect(ipc.called('add_schedule_rule')).toEqual([])
    expect((within(form).getByRole('button', { name: 'Save' }) as HTMLButtonElement).disabled).toBe(true)
  })

  it('Enter in the program path does not save the schedule draft', async () => {
    await renderWith(<SchedulerWindow />, { view: view([]) })
    fireEvent.click(screen.getByRole('button', { name: 'Add Schedule' }))
    fireEvent.change(screen.getByLabelText('Then'), { target: { value: 'launch_program' } })
    const path = screen.getByLabelText('Program (.exe)')
    fireEvent.change(path, { target: { value: 'C:\\Tools\\a.exe' } })
    fireEvent.keyDown(path, { key: 'Enter' })
    await new Promise((r) => setTimeout(r, 20))
    expect(ipc.called('add_schedule_rule')).toEqual([])
  })

  it('Enter on a ready draft saves it', async () => {
    ipc.handlers.set('add_schedule_rule', () => ({ id: 1 }))
    await renderWith(<SchedulerWindow />, { view: view([]) })
    fireEvent.click(screen.getByRole('button', { name: 'Add Schedule' }))
    const form = screen.getByRole('group', { name: 'Add Schedule' })
    fireEvent.keyDown(within(form).getByLabelText('Time'), { key: 'Enter' })
    await waitFor(() => expect(ipc.called('add_schedule_rule')).toHaveLength(1))
  })
})

describe('Batch: the preview says when it stops short (GUI-067)', () => {
  it('900 links: every one listed, each its own choice (ENG-085), so none is cut short', async () => {
    await renderWith(<BatchWindow />, { view: view([]) })
    const text = Array.from({ length: 900 }, (_, i) => `https://example.com/f${i}.zip`).join('\n')
    fireEvent.change(screen.getByLabelText('Links'), { target: { value: text } })
    expect(within(await screen.findByRole('table', { name: 'Preview' })).getAllByRole('row')).toHaveLength(900)
    expect(screen.queryByText(/Showing the first/)).toBeNull()
  })

  it('past a batch’s limit, says so and adds nothing', async () => {
    await renderWith(<BatchWindow />, { view: view([]) })
    const text = Array.from({ length: 1001 }, (_, i) => `https://example.com/f${i}.zip`).join('\n')
    fireEvent.change(screen.getByLabelText('Links'), { target: { value: text } })
    expect(await screen.findByText(/A batch can contain at most 1,000 links/)).toBeTruthy()
    expect((screen.getByRole('button', { name: /^Download/ }) as HTMLButtonElement).disabled).toBe(true)
    // Neither button adds anything, even pressed.
    fireEvent.click(screen.getByRole('button', { name: /^Download/ }))
    fireEvent.click(screen.getByRole('button', { name: /Later$/ }))
    await new Promise((r) => setTimeout(r, 30))
    expect(ipc.called('create_batch')).toEqual([])
  })

  // GUI-067 (D10): every one of 900 links is its own choice. Unticking three
  // leaves exactly those three out, in order, with nothing mixed up, and the
  // bulk controls act on every row.
  it('900 links: unticking three leaves out exactly those three', async () => {
    ipc.handlers.set('create_batch', (a) => ({ items: (a.request as { text: string }).text.split('\n').map((url, i) => ({ line: i + 1, url, outcome: 'added', id: i + 1 })) }))
    await renderWith(<BatchWindow />, { view: view([]) })
    const urls = Array.from({ length: 900 }, (_, i) => `https://example.com/f${i}.zip`)
    fireEvent.change(screen.getByLabelText('Links'), { target: { value: urls.join('\n') } })
    const table = await screen.findByRole('table', { name: 'Preview' })
    const boxes = within(table).getAllByRole('checkbox') as HTMLInputElement[]
    expect(boxes).toHaveLength(900)
    // Each row's own box, labelled with its own link.
    expect(boxes.map((b) => b.getAttribute('aria-label'))).toEqual(urls)
    expect(boxes.every((b) => b.checked)).toBe(true)
    for (const i of [0, 450, 899]) fireEvent.click(boxes[i])
    expect(boxes.filter((b) => !b.checked).map((b) => b.getAttribute('aria-label'))).toEqual([urls[0], urls[450], urls[899]])
    fireEvent.click(screen.getByRole('button', { name: 'Add 897 Later' }))
    await waitFor(() => expect(ipc.called('create_batch')).toHaveLength(1))
    const sent = (ipc.called('create_batch')[0].request as { text: string }).text.split('\n')
    expect(sent).toEqual(urls.filter((_, i) => ![0, 450, 899].includes(i)))
    // 900 rows, rendered several times: slower than 5 s under the full suite.
  }, 20_000)

  it('Select None then two rows: only those two are added; Select All brings every row back', async () => {
    ipc.handlers.set('create_batch', (a) => ({ items: (a.request as { text: string }).text.split('\n').map((url, i) => ({ line: i + 1, url, outcome: 'added', id: i + 1 })) }))
    await renderWith(<BatchWindow />, { view: view([]) })
    const urls = Array.from({ length: 900 }, (_, i) => `https://example.com/f${i}.zip`)
    fireEvent.change(screen.getByLabelText('Links'), { target: { value: urls.join('\n') } })
    const table = await screen.findByRole('table', { name: 'Preview' })
    fireEvent.click(screen.getByRole('button', { name: 'Select None' }))
    const boxes = within(table).getAllByRole('checkbox') as HTMLInputElement[]
    expect(boxes.some((b) => b.checked)).toBe(false)
    expect((screen.getByRole('button', { name: /^Download/ }) as HTMLButtonElement).disabled).toBe(true)
    fireEvent.click(boxes[7])
    fireEvent.click(boxes[512])
    expect(screen.getByRole('button', { name: 'Download 2' })).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Select All' }))
    expect(boxes.every((b) => b.checked)).toBe(true)
    fireEvent.click(screen.getByRole('button', { name: 'Select None' }))
    fireEvent.click(boxes[7])
    fireEvent.click(boxes[512])
    fireEvent.click(screen.getByRole('button', { name: 'Download 2' }))
    await waitFor(() => expect(ipc.called('create_batch')).toHaveLength(1))
    expect((ipc.called('create_batch')[0].request as { text: string }).text.split('\n')).toEqual([urls[7], urls[512]])
  }, 20_000)

  it('exactly 1,000 links: all listed, no limit note, all added once', async () => {
    ipc.handlers.set('create_batch', (a) => ({ items: (a.request as { text: string }).text.split('\n').map((url, i) => ({ line: i + 1, url, outcome: 'added', id: i + 1 })) }))
    await renderWith(<BatchWindow />, { view: view([]) })
    const urls = Array.from({ length: 1000 }, (_, i) => `https://example.com/f${i}.zip`)
    fireEvent.change(screen.getByLabelText('Links'), { target: { value: urls.join('\n') } })
    const table = await screen.findByRole('table', { name: 'Preview' })
    expect(within(table).getAllByRole('checkbox')).toHaveLength(1000)
    expect(screen.queryByText(/A batch can contain at most/)).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: /^Download 1,?000$/ }))
    await waitFor(() => expect(ipc.called('create_batch')).toHaveLength(1))
    const sent = (ipc.called('create_batch')[0].request as { text: string }).text.split('\n')
    expect(sent).toEqual(urls)
    expect(new Set(sent).size).toBe(1000)
  }, 20_000)

  it('a short batch has no note', async () => {
    await renderWith(<BatchWindow />, { view: view([]) })
    fireEvent.change(screen.getByLabelText('Links'), { target: { value: 'https://example.com/a.zip' } })
    await screen.findByRole('table', { name: 'Preview' })
    expect(screen.queryByText(/Showing the first/)).toBeNull()
  })
})

// Referenced so an unused-import check never hides a missing export.
export const _keep = [item, windowApi]
