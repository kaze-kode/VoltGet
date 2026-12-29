// SPDX-License-Identifier: AGPL-3.0-only
/**
 * One command per press (V1 master register GUI-026, GUI-040):
 * - a double-click on Pause sends one pause_download;
 * - holding Space (key repeat) toggles once;
 * - Pause All with nothing running answers at once and does not pulse on.
 */
import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'

const toolbar = (): HTMLElement => screen.getByRole('toolbar', { name: /./ })
const tb = (name: string): HTMLElement => within(toolbar()).getByRole('button', { name: new RegExp(`^${name}$`) })

describe('commands run once per press (GUI-026)', () => {
  it('a double-click on Pause sends one pause_download', async () => {
    ipc.handlers.set('pause_download', () => new Promise((r) => setTimeout(() => r(null), 40)))
    await renderWith(<MainWindow />, { view: view([item({ id: 1, name: 'run.iso', state: 'downloading' })]) })
    await screen.findByText('run.iso')
    fireEvent.keyDown(screen.getByRole('grid'), { key: 'a', ctrlKey: true })
    fireEvent.click(tb('Pause'))
    fireEvent.click(tb('Pause'))
    await waitFor(() => expect(ipc.called('pause_download')).toHaveLength(1))
    await new Promise((r) => setTimeout(r, 80))
    expect(ipc.called('pause_download')).toHaveLength(1)
  })

  it('holding Space toggles once: the repeats do nothing', async () => {
    await renderWith(<MainWindow />, { view: view([item({ id: 1, name: 'run.iso', state: 'downloading' })]) })
    await screen.findByText('run.iso')
    const grid = screen.getByRole('grid')
    fireEvent.keyDown(grid, { key: 'a', ctrlKey: true })
    fireEvent.keyDown(grid, { key: ' ' })
    for (let i = 0; i < 10; i++) fireEvent.keyDown(grid, { key: ' ', repeat: true })
    await waitFor(() => expect(ipc.called('pause_download')).toHaveLength(1))
    await new Promise((r) => setTimeout(r, 40))
    expect(ipc.called('pause_download')).toHaveLength(1)
    expect(ipc.called('resume_download')).toEqual([])
  })
})

describe('a command that changed nothing does not keep pulsing (GUI-040)', () => {
  it('Pause All with nothing to pause: the pulse ends when the Core answers 0', async () => {
    ipc.handlers.set('pause_all', () => 0)
    // Running as far as the menu knows, so Pause All is enabled; the Core finds none.
    await renderWith(<MainWindow />, { view: view([item({ id: 1, name: 'run.iso', state: 'downloading' })]) })
    await screen.findByText('run.iso')
    fireEvent.click(tb('Pause All'))
    await waitFor(() => expect(ipc.called('pause_all')).toHaveLength(1))
    await waitFor(() => expect(tb('Pause All').getAttribute('aria-busy')).toBeNull())
  })
})
