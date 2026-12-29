// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Phase 4 · the last register items: success feedback for Remove (GUI-048),
 * enablement that matches the Core (GUI-043), dev-only layout markers
 * (GUI-114).
 */
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import { AddWindow } from '../windows/AddWindow'
import { COMMANDS } from '../model/commands'

afterEach(() => {
  delete window.__VOLTGET_WINDOW__
})

describe('a removal is never silent (GUI-048)', () => {
  it('Remove says how many left the list', async () => {
    await renderWith(<MainWindow />, { view: view([item({ id: 1, state: 'completed', done: 1000 }), item({ id: 2, state: 'completed', done: 1000 })]) })
    fireEvent.mouseDown(document.getElementById('row-1') as HTMLElement, { button: 0 })
    fireEvent.keyDown(screen.getByRole('grid'), { key: 'Delete' })
    await waitFor(() => expect(ipc.called('remove_download_undoable')).toHaveLength(1))
    expect(ipc.called('remove_download')).toEqual([])
    expect(await screen.findByText('Removed 1 download from the list')).toBeTruthy()
  })

  it('Remove offers Undo, which brings the download back (GUI-048)', async () => {
    await renderWith(<MainWindow />, { view: view([item({ id: 1, state: 'completed', done: 1000 }), item({ id: 2, state: 'paused', done: 400 })]) })
    fireEvent.mouseDown(document.getElementById('row-2') as HTMLElement, { button: 0 })
    fireEvent.keyDown(screen.getByRole('grid'), { key: 'Delete' })
    // An unfinished download is still asked about first: once Undo's time
    // has passed, its partial data goes.
    const ask = await screen.findByRole('alertdialog')
    fireEvent.click(within(ask).getByRole('button', { name: /Remove/ }))
    await waitFor(() => expect(ipc.called('remove_download_undoable')).toEqual([{ id: 2 }]))
    fireEvent.click(await screen.findByRole('button', { name: 'Undo' }))
    await waitFor(() => expect(ipc.called('restore_removed_download')).toEqual([{ id: 2 }]))
    expect(await screen.findByText('Brought back to the list: 1')).toBeTruthy()
  })

  it('an Undo the Core refuses (its time passed) says so, and claims nothing came back', async () => {
    ipc.handlers.set('restore_removed_download', () => {
      throw { kind: 'invalid_request', message: 'that download can no longer be brought back' }
    })
    await renderWith(<MainWindow />, { view: view([item({ id: 3, state: 'completed', done: 1000 })]) })
    fireEvent.mouseDown(document.getElementById('row-3') as HTMLElement, { button: 0 })
    fireEvent.keyDown(screen.getByRole('grid'), { key: 'Delete' })
    fireEvent.click(await screen.findByRole('button', { name: 'Undo' }))
    expect(await screen.findByText('Could not bring it back to the list')).toBeTruthy()
    expect(screen.queryByText(/Brought back to the list/)).toBeNull()
  })

  it('Remove and Delete File offers no Undo: a deleted file is not promised back', async () => {
    await renderWith(<MainWindow />, { view: view([item({ id: 4, state: 'completed', done: 1000 })]) })
    fireEvent.mouseDown(document.getElementById('row-4') as HTMLElement, { button: 0 })
    fireEvent.keyDown(screen.getByRole('grid'), { key: 'Delete', shiftKey: true })
    const dialog = await screen.findByRole('alertdialog')
    fireEvent.click(within(dialog).getByRole('button', { name: /Delete/ }))
    await waitFor(() => expect(ipc.called('remove_download')).toEqual([{ id: 4, deleteFile: true }]))
    expect(await screen.findByText(/with their files/)).toBeTruthy()
    expect(screen.queryByRole('button', { name: 'Undo' })).toBeNull()
    expect(ipc.called('remove_download_undoable')).toEqual([])
  })
})

describe('enablement matches what the Core will do (GUI-043)', () => {
  it('Export URLs is unavailable with nothing in the list', () => {
    const can = COMMANDS.exportUrls.enabled!
    expect(can([], [])).toBe(false)
    expect(can([], [item({ id: 1 })])).toBe(true)
  })
})

describe('layout-settled markers for the stability checks (GUI-114)', () => {
  it('the Add window says where its probe is, in a development build', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: null }
    await renderWith(<AddWindow />, { view: view([]) })
    expect(document.querySelector('[data-probe]')?.getAttribute('data-probe')).toBe('idle')
  })
})
