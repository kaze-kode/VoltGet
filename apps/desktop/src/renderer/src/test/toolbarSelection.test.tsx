// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The main toolbar (Add Download ▾ | Resume · Pause · Pause All | Remove · Clear
 * Completed | tools), nothing on it that deletes a file, and Windows-style
 * multi-selection with commands that act on the part of a mixed selection
 * they apply to — and say how much of it that is.
 */
import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import { DEFAULT_TOOLBAR, loadToolbar, separatorBefore, TOOLBAR_ITEMS, TOOLBAR_KEY_V2, type ToolbarItem } from '../main/Toolbar'
import { reach } from '../model/commands'
import type { DownloadItem } from '../tauri/store'

const toolbar = (): HTMLElement => screen.getByRole('toolbar')
const labels = (): string[] => within(toolbar()).getAllByRole('button').map((b) => b.textContent?.trim() ?? '').filter(Boolean)
const tb = (name: string): HTMLElement => within(toolbar()).getByRole('button', { name: new RegExp(`^${name}$`) })
const row = (name: string): HTMLElement => within(screen.getByRole('grid')).getByText(name).closest('[role="row"]') as HTMLElement
const selectedNames = (): string[] =>
  within(screen.getByRole('grid'))
    .queryAllByRole('row')
    .filter((r) => r.getAttribute('aria-selected') === 'true')
    .map((r) => r.querySelector('.gc')?.textContent ?? '')
const press = (el: HTMLElement, mods: { ctrlKey?: boolean; shiftKey?: boolean } = {}): void => {
  fireEvent.mouseDown(el, { button: 0, ...mods })
  fireEvent.mouseUp(el, { button: 0, ...mods })
}

const MIXED: DownloadItem[] = [
  item({ id: 1, name: 'paused.iso', state: 'paused', done: 500, total: 2 * 1024 ** 3 }),
  item({ id: 2, name: 'running.iso', state: 'downloading', done: 100, total: 1024 ** 3 }),
  item({ id: 3, name: 'done.pdf', state: 'completed', done: 1000, total: 1024 ** 3 })
]

describe('the main toolbar', () => {
  it('is Add Download ▾ | Resume · Pause · Pause All | Remove · Clear Completed | the tool windows, in the owner’s order', async () => {
    await renderWith(<MainWindow />, { view: view([]) })
    expect(labels()).toEqual(['Add Download', 'Resume', 'Pause', 'Pause All', 'Remove', 'Clear Completed', 'Scheduler', 'Queues', 'Torrent', 'Cloud', 'Insights', 'Network', 'Browser', 'Options'])
    // A subtle separator before each of the owner's groups: Add Download |
    // Resume · Pause · Pause All | Remove · Clear Completed | Scheduler ·
    // Queues | Torrent · Cloud | Insights · Network · Browser | Options.
    const after = Array.from(toolbar().querySelectorAll('.tb-sep')).map((s) => s.parentElement?.querySelector('.tb-label')?.textContent)
    expect(after).toEqual(['Resume', 'Remove', 'Scheduler', 'Torrent', 'Insights', 'Options'])
    // Each separator is the first thing in its button's slot: never at an end, never two together.
    const bar = Array.from(toolbar().children)
    expect(bar[0].querySelector('.tb-sep')).toBeNull()
    expect(bar[bar.length - 1].querySelector('.tb-sep')).not.toBeNull()
    expect(bar[bar.length - 1].textContent).toBe('Options')
    // Add Download is the primary command: an outlined button with its arrow inside.
    expect(toolbar().querySelector('.tb-add')?.textContent).toBe('Add Download')
  })

  it('has nothing that deletes a file or discards data, and nothing red', async () => {
    await renderWith(<MainWindow />, { view: view(MIXED) })
    expect(within(toolbar()).queryByRole('button', { name: /^(Cancel|Stop)$/ })).toBeNull()
    expect(toolbar().querySelector('.danger')).toBeNull()
    expect(tb('Remove').title).toContain('Finished files stay on disk')
    expect(tb('Clear Completed').title).toContain('Their files stay on disk')
  })

  it('a toolbar saved as the old default becomes the new one; a customised one loses Cancel and gains Clear Completed after Remove', () => {
    const store = (v: unknown): Pick<Storage, 'getItem'> => ({ getItem: (k) => (k === TOOLBAR_KEY_V2 ? JSON.stringify(v) : null) })
    const oldDefault = ['add', 'resume', 'pause', 'cancel', 'remove', 'pauseAll', 'scheduler', 'queues', 'browser', 'insights', 'network', 'options']
    expect(loadToolbar(store(oldDefault))).toEqual(DEFAULT_TOOLBAR)
    // (And Cloud and Torrent, which came later still, before the first tool window.)
    expect(loadToolbar(store(['add', 'cancel', 'remove', 'options']))).toEqual(['add', 'remove', 'removeCompleted', 'torrentSettings', 'cloud', 'options'])
  })

  it('Clear Completed is for the whole list, whatever is selected, and keeps the files', async () => {
    ipc.handlers.set('remove_completed', () => 1)
    await renderWith(<MainWindow />, { view: view(MIXED) })
    press(row('paused.iso'))
    fireEvent.click(tb('Clear Completed'))
    const dialog = await screen.findByRole('alertdialog')
    expect(within(dialog).getByText('The files stay where they are. Only the entries in the list are removed.')).toBeTruthy()
    fireEvent.click(within(dialog).getByRole('button', { name: 'Remove from List' }))
    await waitFor(() => expect(ipc.called('remove_completed')).toHaveLength(1))
    expect(ipc.called('remove_download')).toEqual([])
    expect(ipc.called('remove_download_undoable')).toEqual([])
  })

  it('Remove takes every selected download off the list and never deletes a file', async () => {
    const done = [item({ id: 1, name: 'a.pdf', state: 'completed', done: 1000 }), item({ id: 2, name: 'b.pdf', state: 'completed', done: 1000 })]
    await renderWith(<MainWindow />, { view: view(done) })
    await screen.findByText('a.pdf')
    fireEvent.keyDown(screen.getByRole('grid'), { key: 'a', ctrlKey: true })
    fireEvent.click(tb('Remove'))
    // Off the list in a way Undo can take back (GUI-048); never a file deleted.
    await waitFor(() => expect(ipc.called('remove_download_undoable')).toHaveLength(2))
    expect(ipc.called('remove_download_undoable')).toEqual(expect.arrayContaining([{ id: 1 }, { id: 2 }]))
    expect(ipc.called('remove_download')).toEqual([])
  })
})

describe('a mixed selection', () => {
  it('Resume and Pause act on the downloads they apply to, and say how many of the selection that is', async () => {
    await renderWith(<MainWindow />, { view: view(MIXED) })
    await screen.findByText('paused.iso')
    fireEvent.keyDown(screen.getByRole('grid'), { key: 'a', ctrlKey: true })
    expect(tb('Resume').getAttribute('aria-disabled')).toBeNull()
    expect(tb('Resume').title).toBe('Resume the selected downloads — 1 of 3 selected')
    expect(tb('Pause').title).toBe('Pause the selected downloads — 1 of 3 selected')
    expect(tb('Remove').title).toContain('3 selected')
    fireEvent.click(tb('Resume'))
    await waitFor(() => expect(ipc.called('resume_download')).toEqual([{ id: 1 }]))
    fireEvent.click(tb('Pause'))
    await waitFor(() => expect(ipc.called('pause_download')).toEqual([{ id: 2 }]))
  })

  it('the context menu says the same', async () => {
    await renderWith(<MainWindow />, { view: view(MIXED) })
    await screen.findByText('paused.iso')
    fireEvent.keyDown(screen.getByRole('grid'), { key: 'a', ctrlKey: true })
    fireEvent.contextMenu(row('done.pdf'))
    expect(await screen.findByRole('menuitem', { name: 'Resume (1 of 3)' })).toBeTruthy()
    expect(screen.getByRole('menuitem', { name: 'Pause (1 of 3)' })).toBeTruthy()
    // All three can be removed: nothing to qualify.
    expect(screen.getByRole('menuitem', { name: /^Remove$/ })).toBeTruthy()
  })

  it('a count is only said for several downloads, and only for commands that take a selection', () => {
    expect(reach('resume', MIXED.slice(0, 1))).toBeNull()
    expect(reach('pauseAll', MIXED)).toBeNull()
    expect(reach('resume', MIXED)).toEqual({ count: 1, total: 3 })
  })

  it('the panel under the table sums the selection', async () => {
    await renderWith(<MainWindow />, { view: view(MIXED) })
    await screen.findByText('paused.iso')
    fireEvent.keyDown(screen.getByRole('grid'), { key: 'a', ctrlKey: true })
    expect(await screen.findByText('3 downloads selected · 4.00 GB total')).toBeTruthy()
    press(row('running.iso'), { ctrlKey: true })
    expect(await screen.findByText('2 downloads selected · 3.00 GB total')).toBeTruthy()
  })

  it('a size nobody knows yet makes the sum a floor, and no size at all is not shown', async () => {
    const lib = [item({ id: 1, name: 'known.iso', total: 1024 ** 3 }), item({ id: 2, name: 'unknown.bin', total: null }), item({ id: 3, name: 'also.bin', total: null })]
    await renderWith(<MainWindow />, { view: view(lib) })
    await screen.findByText('known.iso')
    fireEvent.keyDown(screen.getByRole('grid'), { key: 'a', ctrlKey: true })
    expect(await screen.findByText('3 downloads selected · at least 1.00 GB')).toBeTruthy()
    press(row('known.iso'), { ctrlKey: true })
    expect(await screen.findByText('2 downloads selected')).toBeTruthy()
  })
})

describe('selecting rows', () => {
  const LIST = [1, 2, 3, 4, 5].map((id) => item({ id, name: `f${id}.zip`, state: id === 5 ? 'completed' : 'paused', done: id === 5 ? 1000 : 10 }))

  it('click, Ctrl+click, Shift+click, and empty space, as in Windows', async () => {
    await renderWith(<MainWindow />, { view: view(LIST) })
    await screen.findByText('f1.zip')
    press(row('f2.zip'))
    expect(selectedNames()).toEqual(['f2.zip'])
    press(row('f4.zip'), { shiftKey: true })
    expect(selectedNames().sort()).toEqual(['f2.zip', 'f3.zip', 'f4.zip'])
    press(row('f3.zip'), { ctrlKey: true })
    expect(selectedNames().sort()).toEqual(['f2.zip', 'f4.zip'])
    press(row('f1.zip'), { ctrlKey: true })
    expect(selectedNames().sort()).toEqual(['f1.zip', 'f2.zip', 'f4.zip'])
    fireEvent.mouseDown(screen.getByRole('grid'), { button: 0 })
    expect(selectedNames()).toEqual([])
  })

  it('a press on a selected row keeps the selection for a drag, and narrows it on release', async () => {
    await renderWith(<MainWindow />, { view: view(LIST) })
    await screen.findByText('f1.zip')
    fireEvent.keyDown(screen.getByRole('grid'), { key: 'a', ctrlKey: true })
    fireEvent.mouseDown(row('f3.zip'), { button: 0 })
    expect(selectedNames()).toHaveLength(5)
    // A drag began: the whole selection goes, nothing narrows.
    const data: Record<string, string> = {}
    fireEvent.dragStart(row('f3.zip'), { dataTransfer: { setData: (k: string, v: string) => void (data[k] = v), types: [] } })
    fireEvent.mouseUp(row('f3.zip'), { button: 0 })
    expect(selectedNames()).toHaveLength(5)
    expect(JSON.parse(data['application/x-voltget-downloads']).sort()).toEqual([1, 2, 3, 4, 5])
    // No drag: release narrows to the row.
    press(row('f3.zip'))
    expect(selectedNames()).toEqual(['f3.zip'])
  })

  it('a right-click keeps a selection it lands in, and selects a row outside it', async () => {
    await renderWith(<MainWindow />, { view: view(LIST) })
    await screen.findByText('f1.zip')
    press(row('f1.zip'))
    press(row('f2.zip'), { ctrlKey: true })
    fireEvent.contextMenu(row('f2.zip'))
    expect(selectedNames().sort()).toEqual(['f1.zip', 'f2.zip'])
    fireEvent.keyDown(document.activeElement ?? document.body, { key: 'Escape' })
    fireEvent.contextMenu(row('f4.zip'))
    expect(selectedNames()).toEqual(['f4.zip'])
  })

  it('Ctrl+A selects what the filtered list shows, not what it hides', async () => {
    await renderWith(<MainWindow />, { view: view(LIST) })
    await screen.findByText('f1.zip')
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'f5' } })
    await waitFor(() => expect(within(screen.getByRole('grid')).queryByText('f1.zip')).toBeNull())
    fireEvent.keyDown(screen.getByRole('grid'), { key: 'a', ctrlKey: true })
    expect(selectedNames()).toEqual(['f5.zip'])
  })

  it('Ctrl+arrows move the focus, and Ctrl+Space adds the focused row', async () => {
    await renderWith(<MainWindow />, { view: view(LIST) })
    await screen.findByText('f1.zip')
    const grid = screen.getByRole('grid')
    // Newest first: f5 is the top row.
    press(row('f5.zip'))
    fireEvent.keyDown(grid, { key: 'ArrowDown', ctrlKey: true })
    fireEvent.keyDown(grid, { key: 'ArrowDown', ctrlKey: true })
    expect(selectedNames()).toEqual(['f5.zip'])
    fireEvent.keyDown(grid, { key: ' ', ctrlKey: true })
    expect(selectedNames().sort()).toEqual(['f3.zip', 'f5.zip'])
    fireEvent.keyDown(grid, { key: ' ', ctrlKey: true })
    expect(selectedNames()).toEqual(['f5.zip'])
    // Nothing was paused or resumed by those keys.
    expect(ipc.called('pause_download')).toEqual([])
    expect(ipc.called('resume_download')).toEqual([])
  })
})

describe('toolbar separators, for any toolbar a user can make', () => {
  const seps = (items: ToolbarItem[]): number[] => items.map((_, i) => i).filter((i) => separatorBefore(items, i))

  it('fall between two shown buttons of different groups, and nowhere else', () => {
    const group = (id: ToolbarItem): string => TOOLBAR_ITEMS.find((d) => d.id === id)!.group
    // Every subset of one button from each group, in order and reversed:
    // what hiding and reordering in Customize can make.
    const sample: ToolbarItem[] = ['add', 'resume', 'remove', 'queues', 'cloud', 'network', 'options']
    for (let mask = 1; mask < 1 << sample.length; mask++) {
      const pick = sample.filter((_, i) => mask & (1 << i))
      for (const order of [pick, [...pick].reverse()]) {
        // Never before the first button or after the last one.
        expect(separatorBefore(order, 0)).toBe(false)
        expect(separatorBefore(order, order.length)).toBe(false)
        // Between two neighbours exactly when their groups differ — so one
        // separator per change of group, and never two together.
        for (let i = 1; i < order.length; i++) expect(separatorBefore(order, i)).toBe(group(order[i - 1]) !== group(order[i]))
      }
    }
  })

  it('is the owner grouping on the default toolbar, and nothing for a group the user thinned to one button', () => {
    expect(seps(DEFAULT_TOOLBAR).map((i) => DEFAULT_TOOLBAR[i])).toEqual(['resume', 'remove', 'scheduler', 'torrentSettings', 'insights', 'options'])
    // Torrent alone (Cloud hidden): still one separator either side of it.
    const noCloud = DEFAULT_TOOLBAR.filter((x) => x !== 'cloud')
    expect(seps(noCloud).map((i) => noCloud[i])).toEqual(['resume', 'remove', 'scheduler', 'torrentSettings', 'insights', 'options'])
    // Options hidden: no separator left dangling at the end.
    const noOptions = DEFAULT_TOOLBAR.filter((x) => x !== 'options')
    expect(seps(noOptions).map((i) => noOptions[i])).toEqual(['resume', 'remove', 'scheduler', 'torrentSettings', 'insights'])
    // One button, or two of a group: none.
    expect(seps(['options'])).toEqual([])
    expect(seps(['insights', 'network'])).toEqual([])
  })

  it('follows a reordered toolbar as it is, and is not stored with it', () => {
    const mine: ToolbarItem[] = ['options', 'add', 'cloud', 'torrentSettings', 'pause']
    expect(seps(mine).map((i) => mine[i])).toEqual(['add', 'cloud', 'pause'])
    // The saved toolbar is the list of buttons only: loading it back gives the same list.
    const store: Pick<Storage, 'getItem'> = { getItem: (k) => (k === 'voltget.toolbar.v5' ? JSON.stringify(mine) : null) }
    expect(loadToolbar(store)).toEqual(mine)
  })
})
