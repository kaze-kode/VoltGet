// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Phase 11: the global download limit, Pause/Resume and one-time schedule
 * rules, "when all downloads finish" and its countdown, and keep-awake /
 * wake-timer preferences — each from its control to the Core command.
 */
import { describe, expect, it } from 'vitest'
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { renderWith, view } from './harness'
import { ConnectionsPanel, DownloadsPanel } from '../windows/OptionsPanels'
import { SchedulerWindow } from '../windows/SchedulerWindow'
import { CompletionCountdown } from '../main/CompletionCountdown'
import { StatusBar, UNKNOWN_BROWSERS } from '../main/StatusBar'
import { EMPTY_VIEW } from '../tauri/store'

const settings = (extra: Partial<typeof EMPTY_VIEW.settings>) => ({ ...EMPTY_VIEW.settings, ...extra })

describe('Options › Downloads', () => {
  // Downloads at once is on Speed & Connections, beside the Main queue's own maximum (GUI-083).
  it('the global limit defaults to 8 and sends its choice, or none', async () => {
    await renderWith(<ConnectionsPanel />, { view: view([]) })
    const select = screen.getByLabelText('Downloads at once, all queues') as HTMLSelectElement
    expect(select.value).toBe('8')
    fireEvent.change(select, { target: { value: '3' } })
    await waitFor(() => expect(ipc.called('set_max_active_downloads')).toEqual([{ max: 3 }]))
    fireEvent.change(select, { target: { value: 'none' } })
    await waitFor(() => expect(ipc.called('set_max_active_downloads')[1]).toEqual({ max: null }))
  })

  it('shows an unlisted value and "No limit" from the Core', async () => {
    const r = await renderWith(<ConnectionsPanel />, { view: view([], { settings: settings({ max_active_downloads: 7 }) }) })
    expect((screen.getByLabelText('Downloads at once, all queues') as HTMLSelectElement).value).toBe('7')
    r.unmount()
    await renderWith(<ConnectionsPanel />, { view: view([], { settings: settings({ max_active_downloads: null }) }) })
    expect((screen.getByLabelText('Downloads at once, all queues') as HTMLSelectElement).value).toBe('none')
  })

  it('keep-awake is on and wake timers off by default; both are preferences', async () => {
    await renderWith(<DownloadsPanel />, { view: view([]) })
    const awake = screen.getByLabelText(/Keep the PC awake/) as HTMLInputElement
    const wake = screen.getByLabelText(/Wake the PC for scheduled starts/) as HTMLInputElement
    expect([awake.checked, wake.checked]).toEqual([true, false])
    fireEvent.click(wake)
    await waitFor(() => expect(ipc.called('ui_prefs_set')).toContainEqual({ patch: { wakeForSchedule: true } }))
  })
})

describe('Scheduler', () => {
  it('a Pause rule and a one-time Resume rule reach the Core as such', async () => {
    ipc.handlers.set('add_schedule_rule', () => 1)
    await renderWith(<SchedulerWindow />, { view: view([]) })
    fireEvent.click(screen.getByRole('button', { name: /Add Schedule/ }))
    let form = screen.getByRole('group', { name: 'Add Schedule' })
    fireEvent.change(within(form).getByLabelText('Action'), { target: { value: 'pause_queue' } })
    fireEvent.click(within(form).getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(ipc.called('add_schedule_rule')).toHaveLength(1))
    expect(ipc.called('add_schedule_rule')[0]).toMatchObject({ rule: { action: 'pause_queue' } })
    expect((ipc.called('add_schedule_rule')[0].rule as { date?: string | null }).date ?? null).toBeNull()

    fireEvent.click(screen.getByRole('button', { name: /Add Schedule/ }))
    form = screen.getByRole('group', { name: 'Add Schedule' })
    fireEvent.change(within(form).getByLabelText('Action'), { target: { value: 'resume_queue' } })
    fireEvent.click(within(form).getByLabelText('Only once, on a date'))
    // The days give way to a date.
    expect(within(form).queryByLabelText('Sun')).toBeNull()
    fireEvent.change(within(form).getByLabelText('Date'), { target: { value: '2030-01-15' } })
    fireEvent.click(within(form).getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(ipc.called('add_schedule_rule')).toHaveLength(2))
    expect(ipc.called('add_schedule_rule')[1]).toMatchObject({ rule: { action: 'resume_queue', date: '2030-01-15' } })
  })

  it('a one-time rule reads as once, on its date', async () => {
    const rule = { id: 4, queue: 1, action: 'resume_queue' as const, days: [false, false, false, false, false, false, false] as [boolean, boolean, boolean, boolean, boolean, boolean, boolean], minute: 420, enabled: true, date: '2030-01-15', next_run_unix: null }
    await renderWith(<SchedulerWindow />, { view: view([], { schedule: [rule] }) })
    expect(screen.getByText('Resume downloads')).toBeTruthy()
    expect(screen.getByText(/^Once, .*2030/)).toBeTruthy()
    // Switching it back on keeps its date.
    fireEvent.click(screen.getByRole('checkbox', { name: 'On' }))
    await waitFor(() => expect(ipc.called('update_schedule_rule')).toHaveLength(1))
    expect(ipc.called('update_schedule_rule')[0]).toMatchObject({ id: 4, rule: { date: '2030-01-15', enabled: false } })
  })

  it('"When all downloads finish" arms a power action only on Set, and a program as a path and a list', async () => {
    await renderWith(<SchedulerWindow />, { view: view([]) })
    const then = screen.getByLabelText('Then') as HTMLSelectElement
    expect(then.value).toBe('none')
    // Choosing is not arming (GUI-051): arrowing through the list must not
    // leave Shut down set.
    fireEvent.change(then, { target: { value: 'sleep' } })
    fireEvent.change(then, { target: { value: 'shutdown' } })
    await new Promise((r) => setTimeout(r, 20))
    expect(ipc.called('set_completion_action')).toEqual([])
    expect(screen.getByText(/Not set yet/)).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Set' }))
    await waitFor(() => expect(ipc.called('set_completion_action')).toEqual([{ action: { kind: 'shutdown' } }]))

    fireEvent.change(then, { target: { value: 'launch_program' } })
    expect(ipc.called('set_completion_action')).toHaveLength(1)
    const set = screen.getByRole('button', { name: 'Set' }) as HTMLButtonElement
    expect(set.disabled).toBe(true)
    fireEvent.change(screen.getByLabelText('Program (.exe)'), { target: { value: ' C:\\Tools\\notify.exe ' } })
    fireEvent.change(screen.getByLabelText('Arguments, one per line'), { target: { value: '--title\nAll done & dusted\n\n' } })
    fireEvent.click(set)
    await waitFor(() => expect(ipc.called('set_completion_action')).toHaveLength(2))
    expect(ipc.called('set_completion_action')[1]).toEqual({
      action: { kind: 'launch_program', path: 'C:\\Tools\\notify.exe', args: ['--title', 'All done & dusted'] }
    })
  })
})

describe('the countdown', () => {
  const countdown = { action: { kind: 'shutdown' }, at_unix_ms: Date.now() + 60_000, generation: 3 }

  it('picks up a countdown already running, and Cancel is the default', async () => {
    ipc.handlers.set('completion_pending', () => countdown)
    ipc.handlers.set('completion_cancel', () => 'cancelled')
    await renderWith(<CompletionCountdown />)
    const dialog = await screen.findByRole('alertdialog', { name: 'All downloads have finished' })
    expect(within(dialog).getByText(/^Shut down in (1:00|0:5\d)\.$/)).toBeTruthy()
    expect(document.activeElement).toBe(within(dialog).getByRole('button', { name: 'Cancel' }))
    fireEvent.keyDown(dialog, { key: 'Escape' })
    await waitFor(() => expect(ipc.called('completion_cancel')).toHaveLength(1))
    await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull())
  })

  it('follows the shell: a countdown event opens it, "Do it now" asks the shell, a failure is shown', async () => {
    await renderWith(<CompletionCountdown />)
    await waitFor(() => expect(ipc.listeners.get('voltget://completion_countdown')?.size).toBe(1))
    act(() => ipc.emit('voltget://completion_countdown', { ...countdown, action: { kind: 'launch_program', path: 'C:\\Tools\\a.exe', args: [] } }))
    const dialog = await screen.findByRole('alertdialog')
    expect(within(dialog).getByText('C:\\Tools\\a.exe')).toBeTruthy()
    fireEvent.click(within(dialog).getByRole('button', { name: 'Do it now' }))
    await waitFor(() => expect(ipc.called('completion_now')).toHaveLength(1))
    act(() => ipc.emit('voltget://completion_outcome', { outcome: 'failed', message: 'the program is no longer there' }))
    expect(await screen.findByText('Could not carry it out: the program is no longer there')).toBeTruthy()
  })
})

describe('Status bar', () => {
  it('says what is armed, and nothing when nothing is', async () => {
    const noop = (): void => undefined
    const bar = (v: ReturnType<typeof view>) => <StatusBar view={v} browser={UNKNOWN_BROWSERS} onSpeedMenu={noop} onBrowser={noop} onProxy={noop} onBoost={noop} onScheduler={noop} />
    const r = await renderWith(bar(view([], { completionAction: { kind: 'hibernate' } })))
    expect(screen.getByRole('button', { name: /Then: Hibernate/ })).toBeTruthy()
    r.unmount()
    await renderWith(bar(view([])))
    expect(screen.queryByRole('button', { name: /Then:/ })).toBeNull()
  })
})
