// SPDX-License-Identifier: AGPL-3.0-only
/** Previewing media while it downloads: offered only where the Core says it can be, and asked of the shell by id. */
import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import { enabled } from '../model/commands'

const film = item({ id: 5, name: 'film.mkv', state: 'downloading', done: 4 * 1024 * 1024, total: 40 * 1024 * 1024, previewable: true })
const program = item({ id: 6, name: 'setup.exe', state: 'downloading', done: 4 * 1024 * 1024, previewable: false })
// A torrent as the Core sends one while it downloads: its own summary set,
// so the row is a BitTorrent one, and the Core's word that its media can be read.
const swarm = { phase: 'downloading' as const, info_hash: 'c'.repeat(40), uploaded_bytes: 0, upload_bps: 0, peers_connected: 4, peers_known: 12 }
const movie = item({
  id: 7,
  protocol: 'bittorrent',
  url: 'magnet:?xt=urn:btih:' + 'c'.repeat(40),
  name: 'Big Buck Bunny',
  state: 'downloading',
  done: 8 * 1024 * 1024,
  total: 300 * 1024 * 1024,
  previewable: true,
  categoryId: 'video',
  torrent: swarm
})
const isos = item({ ...movie, id: 8, name: 'distro-isos', previewable: false, categoryId: 'other' })

const rowOf = (name: string): HTMLElement => within(screen.getByRole('grid')).getByText(name).closest('[role="row"]') as HTMLElement

describe('preview', () => {
  it('is offered only for what the Core says can be previewed, with something arrived', () => {
    expect(enabled('preview', [film], [film])).toBe(true)
    expect(enabled('preview', [program], [program])).toBe(false)
    expect(enabled('preview', [{ ...film, done: 0 }], [])).toBe(false)
    expect(enabled('preview', [film, program], [film, program])).toBe(false)
  })

  it('the row menu asks the shell for it by id', async () => {
    await renderWith(<MainWindow />, { view: view([film]) })
    const row = within(screen.getByRole('grid')).getByText('film.mkv').closest('[role="row"]') as HTMLElement
    fireEvent.mouseDown(row, { button: 0 })
    fireEvent.contextMenu(row)
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Preview' }))
    await waitFor(() => expect(ipc.called('preview_download')).toEqual([{ id: 5 }]))
  })

  it('a downloading torrent offers it on its row menu, asked of the shell by id', async () => {
    await renderWith(<MainWindow />, { view: view([movie]) })
    const row = rowOf('Big Buck Bunny')
    fireEvent.mouseDown(row, { button: 0 })
    fireEvent.contextMenu(row)
    const preview = await screen.findByRole('menuitem', { name: 'Preview' })
    expect(preview.getAttribute('aria-disabled')).toBeNull()
    fireEvent.click(preview)
    await waitFor(() => expect(ipc.called('preview_download')).toEqual([{ id: 7 }]))
  })

  it('a downloading torrent offers it from the keyboard: the menu key, then Enter on Preview', async () => {
    await renderWith(<MainWindow />, { view: view([movie]) })
    const grid = screen.getByRole('grid')
    grid.focus()
    fireEvent.keyDown(grid, { key: 'Home' })
    await waitFor(() => expect(rowOf('Big Buck Bunny').getAttribute('aria-selected')).toBe('true'))
    fireEvent.keyDown(grid, { key: 'F10', shiftKey: true })
    const menu = await screen.findByRole('menu')
    const preview = within(menu).getByRole('menuitem', { name: 'Preview' })
    expect(preview.getAttribute('aria-disabled')).toBeNull()
    for (let n = 0; n < 10 && !preview.classList.contains('active'); n++) fireEvent.keyDown(menu, { key: 'ArrowDown' })
    expect(preview.classList.contains('active')).toBe(true)
    fireEvent.keyDown(menu, { key: 'Enter' })
    await waitFor(() => expect(ipc.called('preview_download')).toEqual([{ id: 7 }]))
  })

  it('a torrent the Core says has nothing to preview does not offer it', async () => {
    await renderWith(<MainWindow />, { view: view([isos]) })
    const row = rowOf('distro-isos')
    fireEvent.mouseDown(row, { button: 0 })
    fireEvent.contextMenu(row)
    await screen.findByRole('menuitem', { name: 'Open' })
    const preview = screen.queryByRole('menuitem', { name: 'Preview' })
    expect(preview === null || preview.getAttribute('aria-disabled') === 'true').toBe(true)
    expect(ipc.called('preview_download')).toEqual([])
  })
})
