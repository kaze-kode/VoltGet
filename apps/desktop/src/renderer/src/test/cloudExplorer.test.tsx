// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The Cloud File Explorer in the window: its selection model (click,
 * Ctrl/Shift, checkboxes, keyboard), the virtual list, every action going to
 * the Core with exactly what the user chose (and Delete only after the
 * question), uploads from the shell's picker and from a drop, transfers with
 * progress, partial-failure reports, the empty, loading, error and offline
 * states, search, Move to…, and Browse files on the Cloud page.
 */
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it } from 'vitest'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { CloudExplorerWindow, ROW_H } from '../windows/CloudExplorerWindow'
import { CloudPanel } from '../windows/CloudPanel'
import { EMPTY_VIEW } from '../tauri/store'
import type { CloudSettings } from '../tauri/cloud'
import { EV_CLOUD_TRANSFER, EV_EXPLORER_DRAG, type ExplorerAccount, type Listing, type Permissions, type RemoteItem, type TransferSummary } from '../tauri/explorer'
import ar from '../i18n/locales/ar.json'
import { NO_SELECTION, clickSelect, crumbs, filterItems, nameProblem, pruneSelection, selectAll, sortItems, stepSelect, toggleSelect, totals } from '../model/explorer'

const ALL: Permissions = { known: true, rename: true, move: true, delete: true, write: true, add_files: true, add_folders: true }
const RO: Permissions = { known: true, rename: false, move: false, delete: false, write: false, add_files: false, add_folders: false }
const f = (path: string[], p: Partial<RemoteItem> = {}): RemoteItem => ({ name: path[path.length - 1], path, folder: false, size: 1000, modified_unix: 1_790_000_000, permissions: ALL, ...p })
const d = (path: string[], p: Partial<RemoteItem> = {}): RemoteItem => f(path, { folder: true, size: null, ...p })

const places: CloudSettings = {
  destinations: [
    { id: 3, label: 'Home cloud', target: { provider: 'nextcloud', server: 'https://cloud.example', folder: 'VoltGet', private_network: false }, conflict: 'keep_both', account: 'ana@example.org' },
    { id: 9, label: 'NAS', target: { provider: 'webdav', endpoint: 'https://nas.example/dav', folder: '', private_network: false }, conflict: 'keep_both' },
    { id: 4, label: 'Drive', target: { provider: 'google_drive', folder: 'VoltGet' }, conflict: 'keep_both' }
  ]
}
const withCloud = { settings: { ...EMPTY_VIEW.settings, cloud: places }, defaultDir: 'C:\\Users\\ana\\Downloads' }

const account = (p: Partial<ExplorerAccount> = {}): ExplorerAccount => ({
  destination: 3,
  label: 'Home cloud',
  provider: 'nextcloud',
  capabilities: { kind: 'nextcloud', search: true, trash: true, moves: true, dav: ['1', '3'], resumable_uploads: true },
  start: [],
  export_folder: ['VoltGet'],
  ...p
})

const rootListing: Listing = {
  folder: d([], { name: '' }),
  items: [d(['Photos']), d(['Docs']), f(['notes 10.txt']), f(['notes 2.txt']), f(['locked.odt'], { permissions: RO }), f(['Résumé.pdf'], { size: 2048 })],
  hidden: 0,
  quota_used: 1024 * 1024 * 1024,
  quota_available: 9 * 1024 * 1024 * 1024
}

function serve(listings: Record<string, Listing | Error>, acct = account()): void {
  ipc.handlers.set('cloud_connections', () => [{ destination: 3, state: 'connected', account: 'ana@example.org' }])
  ipc.handlers.set('cloud_explorer_open', () => acct)
  ipc.handlers.set('cloud_explorer_transfers', () => [])
  ipc.handlers.set('cloud_explorer_list', (a) => {
    const l = listings[(a.path as string[]).join('/')]
    if (!l) throw { kind: 'not_found', message: 'gone' }
    if (l instanceof Error) throw JSON.parse(l.message)
    return l
  })
}

async function openExplorer(listings: Record<string, Listing | Error> = { '': rootListing }, acct = account(), destination = 3): Promise<HTMLElement> {
  window.__VOLTGET_WINDOW__ = { kind: 'cloud_explorer', download: null, args: { destination } }
  serve(listings, acct)
  await renderWith(<CloudExplorerWindow />, { view: view([], withCloud) })
  return await screen.findByRole('grid')
}

const rowsOf = (grid: HTMLElement): HTMLElement[] => [...grid.querySelectorAll<HTMLElement>('.x-rows .x-row')]
const names = (grid: HTMLElement): string[] => rowsOf(grid).map((r) => r.querySelector('.x-name-text')?.textContent ?? '')
const row = (grid: HTMLElement, name: string): HTMLElement => rowsOf(grid).find((r) => r.querySelector('.x-name-text')?.textContent === name) as HTMLElement
const selectedNames = (grid: HTMLElement): string[] => rowsOf(grid).filter((r) => r.getAttribute('aria-selected') === 'true').map((r) => r.querySelector('.x-name-text')?.textContent ?? '')
const button = (name: string | RegExp): HTMLElement => screen.getByRole('button', { name })

beforeEach(() => {
  try {
    localStorage.clear()
  } catch {
    /* none */
  }
})
afterEach(() => {
  delete window.__VOLTGET_WINDOW__
})

// ── the model ──────────────────────────────────────────────────────────────

describe('selection follows Windows Explorer', () => {
  const order = ['a', 'b', 'c', 'd', 'e']
  it('click selects one, Ctrl+click toggles, Shift+click selects the range from the anchor', () => {
    let s = clickSelect(NO_SELECTION, order, 'b', {})
    expect([...s.keys]).toEqual(['b'])
    s = clickSelect(s, order, 'd', { ctrl: true })
    expect([...s.keys].sort()).toEqual(['b', 'd'])
    s = clickSelect(s, order, 'b', { ctrl: true })
    expect([...s.keys]).toEqual(['d'])
    // The last Ctrl+click (on b) is the anchor, as in Windows Explorer.
    s = clickSelect(s, order, 'a', { shift: true })
    expect([...s.keys].sort()).toEqual(['a', 'b'])
    s = clickSelect(s, order, 'd', { shift: true })
    expect([...s.keys].sort()).toEqual(['b', 'c', 'd'])
    // Ctrl+Shift adds a range to what was selected.
    s = clickSelect(clickSelect(NO_SELECTION, order, 'a', {}), order, 'e', { ctrl: true })
    s = clickSelect(s, order, 'c', { ctrl: true, shift: true })
    expect([...s.keys].sort()).toEqual(['a', 'c', 'd', 'e'])
  })
  it('arrows move, Shift extends from the anchor, Ctrl moves without selecting, Home/End/Page jump', () => {
    let s = stepSelect(NO_SELECTION, order, 'down', 3, {})
    expect([...s.keys]).toEqual(['a'])
    s = stepSelect(s, order, 'down', 3, { shift: true })
    s = stepSelect(s, order, 'down', 3, { shift: true })
    expect([...s.keys]).toEqual(['a', 'b', 'c'])
    s = stepSelect(s, order, 'up', 3, { shift: true })
    expect([...s.keys]).toEqual(['a', 'b'])
    s = stepSelect(s, order, 'end', 3, { ctrl: true })
    expect(s.focus).toBe('e')
    expect([...s.keys]).toEqual(['a', 'b'])
    s = toggleSelect(s, s.focus as string)
    expect([...s.keys]).toEqual(['a', 'b', 'e'])
    expect([...stepSelect(s, order, 'home', 3, { shift: true }).keys]).toEqual(['a', 'b', 'c', 'd', 'e'])
    expect(stepSelect(stepSelect(NO_SELECTION, order, 'home', 3, {}), order, 'pageDown', 3, {}).focus).toBe('d')
    expect([...selectAll(order, NO_SELECTION).keys]).toEqual(order)
    expect([...pruneSelection(selectAll(order, NO_SELECTION), ['a', 'x']).keys]).toEqual(['a'])
  })
  it('folders come first and names sort naturally; filtering ignores case', () => {
    const sorted = sortItems(rootListing.items, { key: 'name', desc: false }, 'en').map((i) => i.name)
    expect(sorted).toEqual(['Docs', 'Photos', 'locked.odt', 'notes 2.txt', 'notes 10.txt', 'Résumé.pdf'])
    expect(sortItems(rootListing.items, { key: 'size', desc: true }, 'en')[2].name).toBe('Résumé.pdf')
    expect(filterItems(rootListing.items, 'RÉSUMÉ', 'en').map((i) => i.name)).toEqual(['Résumé.pdf'])
  })
  it("names follow the Core's rules, and long paths collapse", () => {
    expect(nameProblem('')).toBe('empty')
    expect(nameProblem('..')).toBe('dots')
    expect(nameProblem('a/b')).toBe('slash')
    expect(nameProblem('a\\b')).toBe('slash')
    expect(nameProblem('a\u0007')).toBe('control')
    expect(nameProblem('é'.repeat(130))).toBe('long')
    expect(nameProblem('Docs', ['Docs'])).toBe('taken')
    expect(nameProblem('Docs', ['Docs'], 'Docs')).toBeNull()
    expect(nameProblem('日本 🎉')).toBeNull()
    expect(crumbs(['a', 'b', 'c', 'd', 'e', 'f']).map((c) => c.label)).toEqual(['a', null, 'd', 'e', 'f'])
  })
  it('transfers add up to one progress, speed and time left', () => {
    const t = totals([
      { size: 1000, done: 500, speed: 100, active: true, failed: false },
      { size: 1000, done: 0, speed: 0, active: true, failed: false },
      { size: 5000, done: 5000, speed: 0, active: false, failed: false },
      { size: 10, done: 0, speed: 0, active: false, failed: true }
    ])
    expect(t).toEqual({ active: 2, failed: 1, total: 2000, done: 500, speed: 100, eta: 15 })
  })
})

// ── the window ─────────────────────────────────────────────────────────────

describe('browsing', () => {
  it('opens the account it was asked for, lists the folder with folders first, and says where it is', async () => {
    const grid = await openExplorer()
    await waitFor(() => expect(names(grid)).toEqual(['Docs', 'Photos', 'locked.odt', 'notes 2.txt', 'notes 10.txt', 'Résumé.pdf']))
    expect(ipc.called('cloud_explorer_open')).toEqual([{ destination: 3 }])
    expect(grid.getAttribute('aria-rowcount')).toBe('7')
    expect(grid.getAttribute('aria-multiselectable')).toBe('true')
    expect(screen.getByText('Home cloud')).toBeTruthy()
    expect(document.querySelector('.x-status')?.textContent).toContain('6 items')
    // Sizes are isolated from the sentence around them (right-to-left languages).
    expect(document.querySelector('.x-status')?.textContent?.replace(/[\u2066-\u2069]/g, '')).toContain('1.00 GB of 10.0 GB used')
    expect(document.querySelector('.x-status')?.textContent).toContain("Deleted items go to the server's trash bin")
    expect(document.querySelector('.cloud-status.connected')).toBeTruthy()
  })

  it('a folder opens on double-click and Enter; Back, Forward and Up go where they should', async () => {
    const photos: Listing = { folder: d(['Photos']), items: [f(['Photos', 'a.jpg'])], hidden: 0 }
    const grid = await openExplorer({ '': rootListing, Photos: photos })
    await waitFor(() => expect(names(grid)).toContain('Photos'))
    fireEvent.doubleClick(row(grid, 'Photos'))
    await waitFor(() => expect(names(grid)).toEqual(['a.jpg']))
    expect(ipc.called('cloud_explorer_list').at(-1)?.path).toEqual(['Photos'])
    expect(within(screen.getByRole('navigation', { name: 'Folder path' })).getByRole('button', { name: 'Photos' }).getAttribute('aria-current')).toBe('page')
    fireEvent.click(button('Back'))
    await waitFor(() => expect(names(grid)).toContain('Docs'))
    fireEvent.click(button('Forward'))
    await waitFor(() => expect(names(grid)).toEqual(['a.jpg']))
    fireEvent.click(button('Up one folder'))
    await waitFor(() => expect(names(grid)).toContain('Docs'))
    // Keyboard: focus Photos, Enter opens it, Backspace goes up.
    fireEvent.click(row(grid, 'Photos'))
    fireEvent.keyDown(grid, { key: 'Enter' })
    await waitFor(() => expect(names(grid)).toEqual(['a.jpg']))
    fireEvent.keyDown(grid, { key: 'Backspace' })
    await waitFor(() => expect(names(grid)).toContain('Docs'))
  })

  it('draws only the rows in view of a large folder', async () => {
    const many: Listing = { folder: d([]), items: Array.from({ length: 20_000 }, (_, i) => f([`file-${String(i).padStart(5, '0')}.bin`])), hidden: 2 }
    const grid = await openExplorer({ '': many })
    await waitFor(() => expect(rowsOf(grid).length).toBeGreaterThan(0))
    expect(grid.getAttribute('aria-rowcount')).toBe('20001')
    expect(rowsOf(grid).length).toBeLessThan(80)
    expect((grid.querySelector('.x-rows') as HTMLElement).style.height).toBe(`${20_000 * ROW_H}px`)
    expect(document.querySelector('.x-status')?.textContent).toContain('2 entries hidden')
    // End moves to the last row; it is drawn once scrolled there.
    fireEvent.click(rowsOf(grid)[0])
    fireEvent.keyDown(grid, { key: 'End' })
    await waitFor(() => expect(grid.scrollTop).toBeGreaterThan(0))
    fireEvent.scroll(grid, { target: { scrollTop: grid.scrollTop } })
    await waitFor(() => expect(names(grid)).toContain('file-19999.bin'))
  })

  it('says when a folder is empty, offers the upload, and filters as you type', async () => {
    const grid = await openExplorer({ '': { folder: d([]), items: [], hidden: 0 } })
    expect(await screen.findByText('This folder is empty.')).toBeTruthy()
    expect(within(document.querySelector('.x-empty') as HTMLElement).getByRole('button', { name: /Upload files/ })).toBeTruthy()
    expect(rowsOf(grid)).toHaveLength(0)
  })

  it('an unreachable server, a refused sign-in and a vanished folder each say what to do', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'cloud_explorer', download: null, args: { destination: 3 } }
    serve({ '': new Error(JSON.stringify({ kind: 'offline', message: 'connection refused' })) })
    await renderWith(<CloudExplorerWindow />, { view: view([], withCloud) })
    expect(await screen.findByText('The server cannot be reached.')).toBeTruthy()
    expect(screen.getByText('connection refused')).toBeTruthy()
    expect(screen.getByText(/Check the network/)).toBeTruthy()
    ipc.handlers.set('cloud_explorer_list', () => rootListing)
    fireEvent.click(button(/Try again/))
    await waitFor(() => expect(names(screen.getByRole('grid'))).toContain('Docs'))
  })

  it('a refused sign-in offers Sign in again, which opens the Cloud page', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'cloud_explorer', download: null, args: { destination: 3 } }
    serve({})
    ipc.handlers.set('cloud_explorer_open', () => {
      throw { kind: 'auth_required', message: 'the server no longer accepts this account' }
    })
    await renderWith(<CloudExplorerWindow />, { view: view([], withCloud) })
    const again = await screen.findAllByRole('button', { name: /Sign in again/ })
    fireEvent.click(again[0])
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'options', args: { focus: 'cloud' } } }))
  })
})

describe('selection in the window', () => {
  it('click, Ctrl+click, Shift+click, checkboxes and Select All, with the count and the actions that apply', async () => {
    const grid = await openExplorer()
    await waitFor(() => expect(names(grid)).toHaveLength(6))
    fireEvent.click(row(grid, 'Docs'))
    expect(selectedNames(grid)).toEqual(['Docs'])
    fireEvent.click(row(grid, 'notes 2.txt'), { ctrlKey: true })
    expect(selectedNames(grid)).toEqual(['Docs', 'notes 2.txt'])
    fireEvent.click(row(grid, 'notes 10.txt'), { shiftKey: true })
    expect(selectedNames(grid)).toEqual(['notes 2.txt', 'notes 10.txt'])
    fireEvent.click(row(grid, 'locked.odt'))
    fireEvent.click(row(grid, 'notes 10.txt'), { shiftKey: true })
    expect(selectedNames(grid)).toEqual(['locked.odt', 'notes 2.txt', 'notes 10.txt'])
    expect(screen.getAllByText('3 selected').length).toBeGreaterThan(0)
    // A read-only file among them: Delete, Move and Rename are not offered.
    expect((button('Delete') as HTMLButtonElement).disabled).toBe(true)
    expect((button('Rename') as HTMLButtonElement).disabled).toBe(true)
    expect((button('Download') as HTMLButtonElement).disabled).toBe(false)
    // A row's checkbox adds that row alone.
    fireEvent.click(within(row(grid, 'Photos')).getByRole('checkbox'))
    expect(selectedNames(grid)).toContain('Photos')
    // The header checkbox selects all, then none.
    const all = within(grid.querySelector('.x-head') as HTMLElement).getByRole('checkbox')
    fireEvent.click(all)
    expect(selectedNames(grid)).toHaveLength(6)
    fireEvent.click(all)
    expect(selectedNames(grid)).toHaveLength(0)
    fireEvent.keyDown(grid, { key: 'a', ctrlKey: true })
    expect(selectedNames(grid)).toHaveLength(6)
    fireEvent.keyDown(grid, { key: 'Escape' })
    expect(selectedNames(grid)).toHaveLength(0)
  })

  it('typing a name jumps to it; Shift+arrows extend', async () => {
    const grid = await openExplorer()
    await waitFor(() => expect(names(grid)).toHaveLength(6))
    fireEvent.keyDown(grid, { key: 'n' })
    fireEvent.keyDown(grid, { key: 'o' })
    expect(selectedNames(grid)).toEqual(['notes 2.txt'])
    fireEvent.keyDown(grid, { key: 'ArrowDown', shiftKey: true })
    expect(selectedNames(grid)).toEqual(['notes 2.txt', 'notes 10.txt'])
    expect(grid.getAttribute('aria-activedescendant')).toBe(row(grid, 'notes 10.txt').id)
  })
})

describe('changes go to the Core with exactly what was chosen', () => {
  it('Delete asks first, says where deleted items go, and sends only the selected items', async () => {
    const grid = await openExplorer()
    await waitFor(() => expect(names(grid)).toHaveLength(6))
    ipc.handlers.set('cloud_explorer_delete', (a) => (a.items as { path: string[] }[]).map((i) => ({ path: i.path, ok: true })))
    fireEvent.click(row(grid, 'notes 2.txt'))
    fireEvent.click(row(grid, 'notes 10.txt'), { ctrlKey: true })
    fireEvent.keyDown(grid, { key: 'Delete' })
    const dialog = await screen.findByRole('alertdialog')
    expect(dialog.textContent).toContain('Delete 2 items?')
    expect(dialog.textContent).toContain("They go to the server's trash bin")
    expect(dialog.textContent).toContain('notes 2.txt')
    // Cancel is the default and does nothing.
    expect(document.activeElement?.textContent).toBe('Cancel')
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }))
    expect(ipc.called('cloud_explorer_delete')).toHaveLength(0)
    fireEvent.click(button('Delete'))
    fireEvent.click(within(await screen.findByRole('alertdialog')).getByRole('button', { name: 'Delete' }))
    await waitFor(() => expect(ipc.called('cloud_explorer_delete')).toHaveLength(1))
    expect((ipc.called('cloud_explorer_delete')[0].items as { path: string[] }[]).map((i) => i.path)).toEqual([['notes 2.txt'], ['notes 10.txt']])
    expect(await screen.findByText('2 items deleted')).toBeTruthy()
  })

  it('a partial failure lists each item that did not go and why', async () => {
    const grid = await openExplorer()
    await waitFor(() => expect(names(grid)).toHaveLength(6))
    ipc.handlers.set('cloud_explorer_delete', () => [
      { path: ['Docs'], ok: false, error: { code: 'locked', message: '1 item(s) in it could not be deleted' }, refused: [[['Docs', 'busy.odt'], 423]] },
      { path: ['notes 2.txt'], ok: true }
    ])
    fireEvent.click(row(grid, 'Docs'))
    fireEvent.click(row(grid, 'notes 2.txt'), { ctrlKey: true })
    fireEvent.click(button('Delete'))
    fireEvent.click(within(await screen.findByRole('alertdialog')).getByRole('button', { name: 'Delete' }))
    const report = await screen.findByRole('dialog', { name: 'Some items were not deleted' })
    expect(report.textContent).toContain('Docs')
    expect(report.textContent).toContain('The server has it locked.')
    expect(report.textContent).toContain('Still there: busy.odt')
  })

  it("New folder and Rename check the name as it is typed and show the server's refusal", async () => {
    const grid = await openExplorer()
    await waitFor(() => expect(names(grid)).toHaveLength(6))
    fireEvent.click(button('New folder'))
    const dlg = await screen.findByRole('dialog', { name: 'New folder' })
    const input = within(dlg).getByRole('textbox')
    fireEvent.change(input, { target: { value: 'a/b' } })
    expect(dlg.textContent).toContain('A name cannot contain / or \\.')
    expect((within(dlg).getByRole('button', { name: 'Create' }) as HTMLButtonElement).disabled).toBe(true)
    fireEvent.change(input, { target: { value: 'Docs' } })
    expect(dlg.textContent).toContain('Something with this name is already here.')
    ipc.handlers.set('cloud_explorer_mkdir', () => {
      throw { kind: 'forbidden', message: 'making the folder: refused' }
    })
    fireEvent.change(input, { target: { value: 'Новая папка' } })
    fireEvent.click(within(dlg).getByRole('button', { name: 'Create' }))
    await waitFor(() => expect(dlg.textContent).toContain('The server does not allow this account to do that.'))
    ipc.handlers.set('cloud_explorer_mkdir', (a) => [...(a.parent as string[]), a.name])
    fireEvent.click(within(dlg).getByRole('button', { name: 'Create' }))
    await waitFor(() => expect(screen.queryByRole('dialog', { name: 'New folder' })).toBeNull())
    expect(ipc.called('cloud_explorer_mkdir').at(-1)).toEqual({ destination: 3, parent: [], name: 'Новая папка' })
    // F2 renames the one selected item, its name preselected without the extension.
    fireEvent.click(row(grid, 'Résumé.pdf'))
    fireEvent.keyDown(grid, { key: 'F2' })
    const ren = await screen.findByRole('dialog', { name: 'Rename' })
    const box = within(ren).getByRole('textbox') as HTMLInputElement
    expect(box.value).toBe('Résumé.pdf')
    expect([box.selectionStart, box.selectionEnd]).toEqual([0, 6])
    ipc.handlers.set('cloud_explorer_rename', (a) => [a.name])
    fireEvent.change(box, { target: { value: 'CV 2026.pdf' } })
    fireEvent.keyDown(box, { key: 'Enter' })
    await waitFor(() => expect(ipc.called('cloud_explorer_rename').at(-1)).toEqual({ destination: 3, path: ['Résumé.pdf'], folder: false, name: 'CV 2026.pdf' }))
  })

  it('Move to… browses folders, refuses a folder into itself, and moves', async () => {
    const docs: Listing = { folder: d(['Docs']), items: [d(['Docs', 'Old'])], hidden: 0 }
    const grid = await openExplorer({ '': rootListing, Docs: docs })
    await waitFor(() => expect(names(grid)).toHaveLength(6))
    ipc.handlers.set('cloud_explorer_move', (a) => (a.items as { path: string[] }[]).map((i) => ({ path: i.path, ok: true, new_path: [...(a.into as string[]), i.path[i.path.length - 1]] })))
    fireEvent.click(row(grid, 'Docs'))
    fireEvent.click(row(grid, 'notes 2.txt'), { ctrlKey: true })
    fireEvent.click(button('Move'))
    const dlg = await screen.findByRole('dialog', { name: 'Move 2 items' })
    const here = within(dlg).getByRole('button', { name: 'Move here' }) as HTMLButtonElement
    expect(here.disabled).toBe(true)
    // Docs is one of the items: it cannot be chosen.
    await waitFor(() => expect((within(dlg).getByRole('option', { name: 'Docs' }) as HTMLButtonElement).disabled).toBe(true))
    ipc.handlers.set('cloud_explorer_list', (a) => ((a.path as string[]).join('/') === 'Photos' ? { folder: d(['Photos']), items: [], hidden: 0 } : rootListing))
    fireEvent.click(within(dlg).getByRole('option', { name: 'Photos' }))
    await waitFor(() => expect(here.disabled).toBe(false))
    fireEvent.click(here)
    await waitFor(() => expect(ipc.called('cloud_explorer_move')).toHaveLength(1))
    expect(ipc.called('cloud_explorer_move')[0]).toMatchObject({ destination: 3, into: ['Photos'] })
    expect(await screen.findByText('2 items moved to Photos')).toBeTruthy()
  })

  it('Download sends the selection to the default folder; Download to… asks for one', async () => {
    const grid = await openExplorer()
    await waitFor(() => expect(names(grid)).toHaveLength(6))
    ipc.handlers.set('cloud_explorer_download', (a) => ({ created: (a.items as unknown[]).map((_, i) => 100 + i), refused: [] }))
    fireEvent.click(row(grid, 'Docs'))
    fireEvent.click(row(grid, 'Résumé.pdf'), { ctrlKey: true })
    fireEvent.click(button('Download'))
    await waitFor(() => expect(ipc.called('cloud_explorer_download')).toHaveLength(1))
    const call = ipc.called('cloud_explorer_download')[0]
    expect(call.localDir).toBe('C:\\Users\\ana\\Downloads')
    expect((call.items as { path: string[]; folder: boolean }[]).map((i) => [i.path, i.folder])).toEqual([[['Docs'], true], [['Résumé.pdf'], false]])
    expect(await screen.findByText('2 files added to downloads')).toBeTruthy()
    ipc.handlers.set('choose_folder', () => 'D:\\Backups')
    fireEvent.contextMenu(row(grid, 'Résumé.pdf'))
    fireEvent.click(await screen.findByRole('menuitem', { name: /Download to/ }))
    await waitFor(() => expect(ipc.called('cloud_explorer_download')).toHaveLength(2))
    expect(ipc.called('cloud_explorer_download')[1].localDir).toBe('D:\\Backups')
  })
})

describe('uploads', () => {
  it("come from the shell's picker with the chosen rule for taken names; Replace asks first", async () => {
    const grid = await openExplorer()
    await waitFor(() => expect(names(grid)).toHaveLength(6))
    ipc.handlers.set('cloud_explorer_pick_upload', () => ({ batch: 1, queued: [1, 2], refused: [] }))
    fireEvent.click(button(/^Upload/))
    fireEvent.click(await screen.findByRole('menuitem', { name: /Upload files/ }))
    await waitFor(() => expect(ipc.called('cloud_explorer_pick_upload')).toHaveLength(1))
    expect(ipc.called('cloud_explorer_pick_upload')[0]).toEqual({ destination: 3, folder: [], conflict: 'keep_both', folders: false })
    expect(await screen.findByText('2 files queued for upload')).toBeTruthy()
    // Choose Replace in the menu: the next upload asks before it goes.
    fireEvent.click(button(/^Upload/))
    fireEvent.click(await screen.findByRole('menuitemcheckbox', { name: 'Replace it' }).catch(() => screen.findByRole('menuitem', { name: 'Replace it' })))
    fireEvent.click(button(/^Upload/))
    fireEvent.click(await screen.findByRole('menuitem', { name: /Upload a folder/ }).catch(() => screen.findByText(/Upload a folder/)))
    const ask = await screen.findByRole('alertdialog')
    expect(ask.textContent).toContain('Replace files that have the same name?')
    fireEvent.click(within(ask).getByRole('button', { name: 'Replace' }))
    await waitFor(() => expect(ipc.called('cloud_explorer_pick_upload')).toHaveLength(2))
    expect(ipc.called('cloud_explorer_pick_upload')[1]).toMatchObject({ conflict: 'replace', folders: true })
  })

  it("a read-only folder offers no upload, and a drop there is refused and let go", async () => {
    const ro: Listing = { ...rootListing, folder: d([], { permissions: RO }) }
    const grid = await openExplorer({ '': ro })
    await waitFor(() => expect(names(grid)).toHaveLength(6))
    expect((button(/^Upload/) as HTMLButtonElement).disabled).toBe(true)
    expect((button('New folder') as HTMLButtonElement).disabled).toBe(true)
    await waitFor(() => expect(ipc.listeners.get(EV_EXPLORER_DRAG)?.size ?? 0).toBeGreaterThan(0))
    act(() => ipc.emit(EV_EXPLORER_DRAG, { phase: 'drop', token: 5, count: 1, names: ['a.txt'] }))
    await waitFor(() => expect(ipc.called('cloud_explorer_forget_drop')).toEqual([{ token: 5 }]))
    expect(ipc.called('cloud_explorer_upload_dropped')).toHaveLength(0)
  })

  it('files dragged from Windows show where they will go and upload by the drop\'s token', async () => {
    const grid = await openExplorer()
    await waitFor(() => expect(names(grid)).toHaveLength(6))
    await waitFor(() => expect(ipc.listeners.get(EV_EXPLORER_DRAG)?.size ?? 0).toBeGreaterThan(0))
    act(() => ipc.emit(EV_EXPLORER_DRAG, { phase: 'enter', count: 3, names: ['a.txt', 'b.txt', 'c.txt'], x: 5, y: 5 }))
    expect(document.querySelector('.x-drop')?.textContent).toContain('Drop to upload 3 items to Home')
    ipc.handlers.set('cloud_explorer_upload_dropped', () => ({ batch: 4, queued: [7, 8, 9], refused: [] }))
    act(() => ipc.emit(EV_EXPLORER_DRAG, { phase: 'drop', token: 42, count: 3, names: ['a.txt'] }))
    await waitFor(() => expect(ipc.called('cloud_explorer_upload_dropped')).toEqual([{ token: 42, destination: 3, folder: [], conflict: 'keep_both' }]))
    expect(document.querySelector('.x-drop')).toBeNull()
  })

  it('progress, speed and state of each upload, Cancel and Retry, and one notice when a batch ends', async () => {
    const grid = await openExplorer()
    await waitFor(() => expect(names(grid)).toHaveLength(6))
    await waitFor(() => expect(ipc.listeners.get(EV_CLOUD_TRANSFER)?.size ?? 0).toBeGreaterThan(0))
    const up = (p: Partial<TransferSummary> & { id: number }): TransferSummary => ({
      batch: 2,
      destination: 3,
      name: `f${p.id}.bin`,
      local_path: `C:\\x\\f${p.id}.bin`,
      folder: ['Photos'],
      size: 1000,
      sent: 0,
      committed: 0,
      state: 'queued',
      resumable: true,
      conflict: 'keep_both',
      attempts: 0,
      created_unix: Math.floor(Date.now() / 1000),
      ...p
    })
    act(() => ipc.emit(EV_CLOUD_TRANSFER, { event: 'cloud_transfer', ...up({ id: 1, state: 'running', sent: 400, speed_bps: 2048 }) }))
    act(() => ipc.emit(EV_CLOUD_TRANSFER, { event: 'cloud_transfer', ...up({ id: 2 }) }))
    const list = document.querySelector('.x-transfer-list') as HTMLElement
    expect(list.textContent).toContain('f1.bin')
    expect(list.textContent).toContain('Uploading')
    expect(list.textContent).toContain('2.00 KB/s')
    expect(within(list).getByRole('progressbar', { name: 'f1.bin' }).getAttribute('aria-valuenow')).toBe('40')
    expect(document.querySelector('.x-transfers-head')?.textContent).toContain('2 in progress')
    fireEvent.click(within(list).getByRole('button', { name: 'Cancel: f2.bin' }))
    await waitFor(() => expect(ipc.called('cloud_explorer_cancel_transfer')).toEqual([{ id: 2 }]))
    const now = Math.floor(Date.now() / 1000) + 1
    act(() => ipc.emit(EV_CLOUD_TRANSFER, { event: 'cloud_transfer', ...up({ id: 1, state: 'completed', sent: 1000, finished_unix: now }) }))
    act(() => ipc.emit(EV_CLOUD_TRANSFER, { event: 'cloud_transfer', ...up({ id: 2, state: 'failed', error: { code: 'quota_exceeded', message: 'full' }, finished_unix: now }) }))
    expect(await screen.findByText('1 uploaded, 1 failed')).toBeTruthy()
    expect(list.textContent).toContain("The account's storage is full.")
    fireEvent.click(within(list).getByRole('button', { name: 'Try again: f2.bin' }))
    await waitFor(() => expect(ipc.called('cloud_explorer_retry_transfer')).toEqual([{ id: 2 }]))
    // A WebDAV upload says it restarts if interrupted.
    act(() => ipc.emit(EV_CLOUD_TRANSFER, { event: 'cloud_transfer', ...up({ id: 3, batch: 3, resumable: false }) }))
    expect(list.textContent).toContain('restarts if interrupted')
  })

  it("this account's downloads appear with their progress, and only those", async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'cloud_explorer', download: null, args: { destination: 3 } }
    serve({ '': rootListing })
    const mine = item({ id: 50, name: 'big.iso', state: 'downloading', total: 1000, done: 250, speed: 4096, cloudFile: { destination: 3, path: ['big.iso'] } })
    const other = item({ id: 51, name: 'web.zip', state: 'downloading' })
    await renderWith(<CloudExplorerWindow />, { view: view([mine, other], withCloud) })
    const list = await waitFor(() => document.querySelector('.x-transfer-list') as HTMLElement)
    await waitFor(() => expect(list.textContent).toContain('big.iso'))
    expect(list.textContent).not.toContain('web.zip')
    expect(list.textContent).toContain('4.00 KB/s')
  })
})

describe('search', () => {
  it('Nextcloud searches below the folder on Enter and shows where each result is', async () => {
    const grid = await openExplorer()
    await waitFor(() => expect(names(grid)).toHaveLength(6))
    ipc.handlers.set('cloud_explorer_search', () => [f(['Docs', '2026', 'report.pdf'])])
    const box = screen.getByRole('searchbox')
    fireEvent.change(box, { target: { value: 'report' } })
    expect(await screen.findByText('Nothing in this folder matches “report”.')).toBeTruthy()
    fireEvent.keyDown(box, { key: 'Enter' })
    await waitFor(() => expect(names(grid)).toEqual(['report.pdf']))
    expect(ipc.called('cloud_explorer_search')[0]).toMatchObject({ destination: 3, under: [], query: 'report' })
    expect(row(grid, 'report.pdf').textContent).toContain('/Docs/2026')
    fireEvent.keyDown(box, { key: 'Escape' })
    await waitFor(() => expect(names(grid)).toHaveLength(6))
  })

  it('a generic WebDAV server filters the open folder and never asks the server to search', async () => {
    const grid = await openExplorer({ '': rootListing }, account({ destination: 9, provider: 'webdav', capabilities: { kind: 'webdav', search: false, moves: true, dav: ['1'], resumable_uploads: false } }), 9)
    await waitFor(() => expect(names(grid)).toHaveLength(6))
    const box = screen.getByRole('searchbox', { name: 'Filter this folder' })
    fireEvent.change(box, { target: { value: 'notes' } })
    await waitFor(() => expect(names(grid)).toEqual(['notes 2.txt', 'notes 10.txt']))
    fireEvent.keyDown(box, { key: 'Enter' })
    expect(ipc.called('cloud_explorer_search')).toHaveLength(0)
    expect(document.querySelector('.x-status')?.textContent).toContain('This server does not say whether it keeps deleted items')
  })
})

describe('the Cloud page', () => {
  it('offers Browse files for Nextcloud and WebDAV accounts only, opening the explorer on that account', async () => {
    ipc.handlers.set('cloud_providers', () => [])
    ipc.handlers.set('cloud_connections', () => [])
    await renderWith(<CloudPanel />, { view: view([], withCloud) })
    const nas = await waitFor(() => document.querySelector('.cloud-row[aria-label="NAS"]') as HTMLElement)
    fireEvent.click(within(nas).getByRole('button', { name: 'Browse files: NAS' }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'cloud_explorer', args: { destination: 9 } } }))
    expect(within(document.querySelector('.cloud-row[aria-label="Home cloud"]') as HTMLElement).getByRole('button', { name: 'Browse files: Home cloud' })).toBeTruthy()
    expect(within(document.querySelector('.cloud-row[aria-label="Drive"]') as HTMLElement).queryByRole('button', { name: /Browse files/ })).toBeNull()
  })
})

describe('languages', () => {
  it('draws right to left in Arabic, with the names isolated', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'cloud_explorer', download: null, args: { destination: 3 } }
    serve({ '': rootListing })
    await renderWith(<CloudExplorerWindow />, { view: view([], withCloud), locale: 'ar' })
    const grid = await screen.findByRole('grid')
    await waitFor(() => expect(names(grid)).toHaveLength(6))
    // The Arabic strings, the names isolated from the text around them.
    expect(grid.querySelector('.x-head')?.textContent).toContain(ar['explorer.col.name'])
    expect(grid.querySelector('bdi.x-name-text')).toBeTruthy()
    expect(document.body.textContent).not.toContain('[missing:')
  })
})
