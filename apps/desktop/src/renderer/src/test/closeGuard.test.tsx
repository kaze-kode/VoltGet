// SPDX-License-Identifier: AGPL-3.0-only
/**
 * A draft is not thrown away by Escape or the title bar's × without asking
 * (V1 master register GUI-012), nor by Alt+F4 or the system menu's Close.
 */
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import { ipc, osClose, windowApi } from './setup'
import { renderWith, view } from './harness'
import { AddWindow } from '../windows/AddWindow'
import { BatchWindow } from '../windows/BatchWindow'
import { OptionsWindow } from '../windows/OptionsWindow'
import { SchedulerWindow } from '../windows/SchedulerWindow'
import { EMPTY_VIEW } from '../tauri/store'

afterEach(() => {
  delete window.__VOLTGET_WINDOW__
})

describe('closing a window with a draft (GUI-012)', () => {
  it('Add Download opened with nothing typed closes on Escape at once', async () => {
    await renderWith(<AddWindow />, { view: view([]) })
    fireEvent.keyDown(screen.getByLabelText('URL'), { key: 'Escape' })
    await waitFor(() => expect(windowApi.close).toHaveBeenCalled())
    expect(screen.queryByRole('alertdialog')).toBeNull()
  })

  it('a link the browser sent, left as it was, is not a draft', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { url: 'https://example.com/a.zip' } }
    await renderWith(<AddWindow />, { view: view([]) })
    fireEvent.keyDown(screen.getByLabelText('URL'), { key: 'Escape' })
    await waitFor(() => expect(windowApi.close).toHaveBeenCalled())
  })

  it('typed: Escape asks; Keep Editing keeps it, Discard closes', async () => {
    await renderWith(<AddWindow />, { view: view([]) })
    const url = screen.getByLabelText('URL') as HTMLInputElement
    fireEvent.change(url, { target: { value: 'https://example.com/typed.zip' } })
    fireEvent.keyDown(url, { key: 'Escape' })
    const dialog = await screen.findByRole('alertdialog', { name: 'Discard what you typed?' })
    fireEvent.click(within(dialog).getByRole('button', { name: 'Keep Editing' }))
    await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull())
    expect(windowApi.close).not.toHaveBeenCalled()
    expect(url.value).toBe('https://example.com/typed.zip')
    fireEvent.keyDown(url, { key: 'Escape' })
    fireEvent.click(within(await screen.findByRole('alertdialog')).getByRole('button', { name: 'Discard' }))
    await waitFor(() => expect(windowApi.close).toHaveBeenCalled())
  })

  it('Batch: a pasted list asks before Escape loses it', async () => {
    await renderWith(<BatchWindow />, { view: view([]) })
    fireEvent.change(screen.getByLabelText('Links'), { target: { value: 'https://example.com/a.zip\nhttps://example.com/b.zip' } })
    fireEvent.keyDown(screen.getByLabelText('Links'), { key: 'Escape' })
    expect(await screen.findByRole('alertdialog', { name: 'Discard what you typed?' })).toBeTruthy()
    expect(windowApi.close).not.toHaveBeenCalled()
  })
})

describe('closing the Scheduler with a draft (GUI-012)', () => {
  const titleBarClose = (): HTMLElement => within(document.querySelector('.titlebar') as HTMLElement).getByRole('button', { name: 'Close' })
  const footerClose = (): HTMLElement => within(document.querySelector('.tool-buttons') as HTMLElement).getByRole('button', { name: 'Close' })
  const scheduler = async (): Promise<void> => {
    ipc.handlers.set('limit_schedule', () => ({ settings: { mode: 'normal', windows: [] }, active: false, next_change_unix: null }))
    window.__VOLTGET_WINDOW__ = { kind: 'scheduler', download: null, args: null }
    await renderWith(<SchedulerWindow />, { view: view([]) })
  }

  it('clean: Escape, the title bar’s × and Close each close at once', async () => {
    for (const close of [() => fireEvent.keyDown(document.body, { key: 'Escape' }), () => fireEvent.click(titleBarClose()), () => fireEvent.click(footerClose())]) {
      const r = await renderWith(<SchedulerWindow />, { view: view([]) })
      close()
      await waitFor(() => expect(windowApi.close).toHaveBeenCalledTimes(1))
      expect(screen.queryByRole('alertdialog')).toBeNull()
      r.unmount()
      windowApi.close.mockClear()
    }
  })

  it('a new schedule opened and left as it was is not a draft', async () => {
    await scheduler()
    fireEvent.click(screen.getByRole('button', { name: 'Add Schedule' }))
    fireEvent.keyDown(screen.getByLabelText('Time'), { key: 'Escape' })
    await waitFor(() => expect(windowApi.close).toHaveBeenCalledTimes(1))
    expect(screen.queryByRole('alertdialog')).toBeNull()
  })

  it('a changed schedule: Escape asks and Keep Editing keeps it; the title bar’s × asks; Discard closes, nothing saved', async () => {
    await scheduler()
    fireEvent.click(screen.getByRole('button', { name: 'Add Schedule' }))
    const time = screen.getByLabelText('Time') as HTMLInputElement
    fireEvent.change(time, { target: { value: '07:30' } })
    fireEvent.keyDown(time, { key: 'Escape' })
    const dialog = await screen.findByRole('alertdialog', { name: 'Discard what you typed?' })
    fireEvent.click(within(dialog).getByRole('button', { name: 'Keep Editing' }))
    await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull())
    expect(windowApi.close).not.toHaveBeenCalled()
    expect(time.value).toBe('07:30')
    fireEvent.click(titleBarClose())
    fireEvent.click(within(await screen.findByRole('alertdialog')).getByRole('button', { name: 'Discard' }))
    await waitFor(() => expect(windowApi.close).toHaveBeenCalledTimes(1))
    expect(ipc.called('add_schedule_rule')).toEqual([])
  })

  it('Close asks for a changed schedule too; the draft’s own Cancel makes the window clean again', async () => {
    await scheduler()
    fireEvent.click(screen.getByRole('button', { name: 'Add Schedule' }))
    fireEvent.change(screen.getByLabelText('Time'), { target: { value: '07:30' } })
    fireEvent.click(footerClose())
    fireEvent.click(within(await screen.findByRole('alertdialog')).getByRole('button', { name: 'Keep Editing' }))
    await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull())
    fireEvent.click(within(screen.getByRole('group', { name: 'Add Schedule' })).getByRole('button', { name: 'Cancel' }))
    fireEvent.click(footerClose())
    await waitFor(() => expect(windowApi.close).toHaveBeenCalledTimes(1))
    expect(screen.queryByRole('alertdialog')).toBeNull()
  })

  it('a typed program path that is not Set yet asks before Escape loses it', async () => {
    await scheduler()
    fireEvent.change(screen.getByLabelText('Then'), { target: { value: 'launch_program' } })
    const path = screen.getByLabelText('Program (.exe)')
    fireEvent.change(path, { target: { value: 'C:\\Tools\\a.exe' } })
    fireEvent.keyDown(path, { key: 'Escape' })
    expect(await screen.findByRole('alertdialog', { name: 'Discard what you typed?' })).toBeTruthy()
    expect(windowApi.close).not.toHaveBeenCalled()
  })

  it('an unsaved scheduled speed limit asks before Escape loses it', async () => {
    await scheduler()
    const mode = await screen.findByLabelText('When it applies')
    fireEvent.change(mode, { target: { value: 'alternative' } })
    fireEvent.keyDown(mode, { key: 'Escape' })
    expect(await screen.findByRole('alertdialog', { name: 'Discard what you typed?' })).toBeTruthy()
    expect(windowApi.close).not.toHaveBeenCalled()
    expect(ipc.called('set_limit_schedule')).toEqual([])
  })
})

describe('Alt+F4 and the system menu’s Close ask too', () => {
  const discard = async (): Promise<HTMLElement> => screen.findByRole('alertdialog', { name: 'Discard what you typed?' })
  const keep = async (): Promise<void> => {
    fireEvent.click(within(await discard()).getByRole('button', { name: 'Keep Editing' }))
    await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull())
  }

  it('Add Download: typed asks; Keep Editing keeps the window and the link; Discard closes it once', async () => {
    await renderWith(<AddWindow />, { view: view([]) })
    const url = screen.getByLabelText('URL') as HTMLInputElement
    fireEvent.change(url, { target: { value: 'https://example.com/typed.zip' } })
    await osClose()
    await keep()
    expect(windowApi.destroy).not.toHaveBeenCalled()
    expect(url.value).toBe('https://example.com/typed.zip')
    await osClose()
    fireEvent.click(within(await discard()).getByRole('button', { name: 'Discard' }))
    await waitFor(() => expect(windowApi.destroy).toHaveBeenCalledTimes(1))
    expect(windowApi.close).toHaveBeenCalledTimes(1)
  })

  it('a clean window closes at once, without a question', async () => {
    await renderWith(<AddWindow />, { view: view([]) })
    await osClose()
    await waitFor(() => expect(windowApi.destroy).toHaveBeenCalledTimes(1))
    expect(screen.queryByRole('alertdialog')).toBeNull()
  })

  it('a second Alt+F4 while the question is up does not ask twice', async () => {
    await renderWith(<AddWindow />, { view: view([]) })
    fireEvent.change(screen.getByLabelText('URL'), { target: { value: 'https://example.com/typed.zip' } })
    await osClose()
    await discard()
    await osClose()
    expect(screen.getAllByRole('alertdialog')).toHaveLength(1)
    await keep()
    expect(windowApi.destroy).not.toHaveBeenCalled()
  })

  it('Add Download with another link waiting: Alt+F4 shows the next one, as the × does', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { url: 'https://example.com/first.zip' } }
    await renderWith(<AddWindow />, { view: view([]) })
    act(() => ipc.emit('voltget://window_args', { url: 'https://example.com/second.zip' }))
    await screen.findByText('More from the browser after this one: 1')
    await osClose()
    await waitFor(() => expect((screen.getByLabelText('URL') as HTMLInputElement).value).toBe('https://example.com/second.zip'))
    expect(windowApi.destroy).not.toHaveBeenCalled()
    await osClose()
    await waitFor(() => expect(windowApi.destroy).toHaveBeenCalledTimes(1))
  })

  it('Batch: a pasted list asks', async () => {
    await renderWith(<BatchWindow />, { view: view([]) })
    fireEvent.change(screen.getByLabelText('Links'), { target: { value: 'https://example.com/a.zip\nhttps://example.com/b.zip' } })
    await osClose()
    await keep()
    expect(windowApi.destroy).not.toHaveBeenCalled()
    expect((screen.getByLabelText('Links') as HTMLTextAreaElement).value).toContain('b.zip')
  })

  it('Options: an unsaved proxy asks; Discard closes, nothing saved', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'options', download: null, args: { focus: 'proxy' } }
    const proxy = { kind: 'http' as const, host: 'proxy.lan', port: 3128, username: 'me', has_password: false }
    await renderWith(<OptionsWindow />, { view: view([], { settings: { ...EMPTY_VIEW.settings, proxy } }) })
    fireEvent.change(screen.getByLabelText('Host'), { target: { value: 'other.lan' } })
    await osClose()
    fireEvent.click(within(await discard()).getByRole('button', { name: 'Discard' }))
    await waitFor(() => expect(windowApi.destroy).toHaveBeenCalledTimes(1))
    expect(ipc.calls.filter((c) => /proxy/.test(c.cmd))).toEqual([])
  })

  it('Scheduler: a changed schedule asks; a clean one closes at once', async () => {
    ipc.handlers.set('limit_schedule', () => ({ settings: { mode: 'normal', windows: [] }, active: false, next_change_unix: null }))
    window.__VOLTGET_WINDOW__ = { kind: 'scheduler', download: null, args: null }
    const r = await renderWith(<SchedulerWindow />, { view: view([]) })
    fireEvent.click(screen.getByRole('button', { name: 'Add Schedule' }))
    fireEvent.change(screen.getByLabelText('Time'), { target: { value: '07:30' } })
    await osClose()
    await keep()
    expect(windowApi.destroy).not.toHaveBeenCalled()
    expect((screen.getByLabelText('Time') as HTMLInputElement).value).toBe('07:30')
    r.unmount()
    await renderWith(<SchedulerWindow />, { view: view([]) })
    await osClose()
    await waitFor(() => expect(windowApi.destroy).toHaveBeenCalledTimes(1))
    expect(screen.queryByRole('alertdialog')).toBeNull()
  })
})
