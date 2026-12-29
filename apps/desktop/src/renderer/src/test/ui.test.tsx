// SPDX-License-Identifier: AGPL-3.0-only
import { describe, expect, it, vi } from 'vitest'
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc, windowApi } from './setup'
import { item, MAIN_QUEUE, openSidebarQueues, renderWith, view, showAddDetails } from './harness'
import { MainWindow } from '../main/MainWindow'
import { AddWindow } from '../windows/AddWindow'
import { SchedulerWindow } from '../windows/SchedulerWindow'
import { CoreStore } from '../tauri/store'
import { LAYOUT_KEY } from '../model/columns'

const library = [
  item({ id: 1, name: 'ubuntu.iso', state: 'downloading', done: 400, speed: 5_000_000, eta: 12, categoryId: 'archives', boost: { mode: 'automatic', state: 'active', active_connections: 8, active_segments: 8, active_interfaces: 1, useful_bps: 5e6, interfaces: [], reason: null } }),
  item({ id: 2, name: 'report.pdf', state: 'completed', done: 1000, categoryId: 'documents' }),
  item({ id: 3, name: 'movie.mkv', state: 'paused', done: 500, categoryId: 'video' }),
  item({ id: 4, name: 'ubuntu-server.iso', state: 'completed', done: 1000, categoryId: 'archives' })
]

const row = (name: string): HTMLElement => within(screen.getByRole('grid')).getByText(name).closest('[role="row"]') as HTMLElement
const button = (name: RegExp | string): HTMLButtonElement => screen.getByRole('button', { name }) as HTMLButtonElement
const menuItem = (name: RegExp | string): HTMLElement => screen.getByRole('menuitem', { name }) as HTMLElement

async function main(downloads = library) {
  const r = await renderWith(<MainWindow />, { view: view(downloads) })
  await screen.findByText('ubuntu.iso')
  return r
}

describe('main window', () => {
  it('toolbar commands follow the selection', async () => {
    await main()
    const pause = screen.getByTitle('Pause the selected downloads') as HTMLButtonElement
    const resume = screen.getByTitle('Resume the selected downloads') as HTMLButtonElement
    // aria-disabled, not disabled: the arrows still reach a button that
    // cannot act now, and a screen reader still says it is there.
    const off = (b: HTMLButtonElement): boolean => b.getAttribute('aria-disabled') === 'true'
    expect(off(pause)).toBe(true)
    expect(off(resume)).toBe(true)
    fireEvent.click(pause)
    expect(ipc.called('pause_download')).toEqual([])
    fireEvent.mouseDown(row('ubuntu.iso'), { button: 0 })
    expect(off(pause)).toBe(false)
    expect(off(resume)).toBe(true)
    fireEvent.mouseDown(row('movie.mkv'), { button: 0 })
    expect(off(pause)).toBe(true)
    expect(off(resume)).toBe(false)
    fireEvent.click(resume)
    await waitFor(() => expect(ipc.called('resume_download')).toEqual([{ id: 3 }]))
  })

  it('a menu gives the keyboard back to what opened it', async () => {
    await main()
    const arrow = screen.getByRole('button', { name: /more ways to add/i })
    arrow.focus()
    fireEvent.click(arrow)
    const menu = await screen.findByRole('menu')
    fireEvent.keyDown(menu, { key: 'Escape' })
    await waitFor(() => expect(screen.queryByRole('menu')).toBeNull())
    expect(document.activeElement).toBe(arrow)
  })

  it('the toolbar is one tab stop, and the arrows move along it', async () => {
    await main()
    const bar = screen.getByRole('toolbar')
    const buttons = Array.from(bar.querySelectorAll('button'))
    expect(buttons.filter((b) => b.tabIndex === 0)).toHaveLength(1)
    buttons[0].focus()
    fireEvent.keyDown(buttons[0], { key: 'ArrowRight' })
    expect(document.activeElement).toBe(buttons[1])
    fireEvent.keyDown(buttons[1], { key: 'End' })
    expect(document.activeElement).toBe(buttons[buttons.length - 1])
    fireEvent.keyDown(buttons[buttons.length - 1], { key: 'Home' })
    expect(document.activeElement).toBe(buttons[0])
    expect(buttons.filter((b) => b.tabIndex === 0)).toEqual([buttons[0]])
  })

  it('Ctrl+F focuses search; search, sidebar and quick filter compose', async () => {
    await main()
    fireEvent.keyDown(window, { key: 'f', ctrlKey: true })
    const search = screen.getByRole('searchbox')
    expect(document.activeElement).toBe(search)
    fireEvent.change(search, { target: { value: 'ubuntu' } })
    await waitFor(() => expect(screen.queryByText('report.pdf')).toBeNull())
    expect(screen.getByText('ubuntu.iso')).toBeTruthy()
    expect(screen.getByText('ubuntu-server.iso')).toBeTruthy()
    // Sidebar: Archives; quick filter: Completed. Search stays.
    fireEvent.click(within(screen.getByRole('navigation')).getByText('Archives'))
    fireEvent.click(screen.getByRole('radio', { name: 'Completed' }))
    await waitFor(() => expect(screen.queryByText('ubuntu.iso')).toBeNull())
    expect(screen.getByText('ubuntu-server.iso')).toBeTruthy()
    expect((screen.getByRole('searchbox') as HTMLInputElement).value).toBe('ubuntu')
    fireEvent.keyDown(search, { key: 'Escape' })
    expect((screen.getByRole('searchbox') as HTMLInputElement).value).toBe('')
  })

  it('the context menu enables what applies and runs the same command', async () => {
    await main()
    fireEvent.mouseDown(row('ubuntu.iso'), { button: 0 })
    fireEvent.contextMenu(row('ubuntu.iso'), { clientX: 50, clientY: 50 })
    await screen.findByRole('menu')
    expect(menuItem('Open').getAttribute('aria-disabled')).toBe('true')
    expect(menuItem('Resume').getAttribute('aria-disabled')).toBe('true')
    expect(menuItem('Pause').getAttribute('aria-disabled')).toBeNull()
    fireEvent.click(menuItem('Pause'))
    await waitFor(() => expect(ipc.called('pause_download')).toEqual([{ id: 1 }]))
  })

  it('a multi-selection menu leaves out single-file commands', async () => {
    await main()
    fireEvent.mouseDown(row('report.pdf'), { button: 0 })
    fireEvent.mouseDown(row('ubuntu-server.iso'), { button: 0, ctrlKey: true })
    fireEvent.contextMenu(row('report.pdf'), { clientX: 50, clientY: 50 })
    await screen.findByRole('menu')
    expect(screen.queryByRole('menuitem', { name: 'Open' })).toBeNull()
    expect(screen.queryByRole('menuitem', { name: 'Properties' })).toBeNull()
    expect(menuItem('Remove')).toBeTruthy()
  })

  it('Remove keeps the file; Remove and Delete asks, then deletes', async () => {
    await main()
    fireEvent.mouseDown(row('report.pdf'), { button: 0 })
    fireEvent.keyDown(screen.getByRole('grid'), { key: 'Delete' })
    await waitFor(() => expect(ipc.called('remove_download_undoable')).toEqual([{ id: 2 }]))
    expect(ipc.called('remove_download')).toEqual([])
    fireEvent.keyDown(screen.getByRole('grid'), { key: 'Delete', shiftKey: true })
    const dialog = await screen.findByRole('alertdialog')
    expect(within(dialog).getByText(/deleted from your disk/)).toBeTruthy()
    // Focus starts on Cancel: Enter is never destructive.
    expect((document.activeElement as HTMLElement).textContent).toBe('Cancel')
    fireEvent.click(within(dialog).getByText('Remove and Delete'))
    await waitFor(() => expect(ipc.called('remove_download')).toContainEqual({ id: 2, deleteFile: true }))
  })

  it('removing an unfinished download asks first', async () => {
    await main()
    fireEvent.mouseDown(row('movie.mkv'), { button: 0 })
    fireEvent.keyDown(screen.getByRole('grid'), { key: 'Delete' })
    const dialog = await screen.findByRole('alertdialog')
    fireEvent.click(within(dialog).getByText('Cancel'))
    expect(ipc.called('remove_download')).toEqual([])
  })

  it('columns can be shown, and reset; the layout is remembered', async () => {
    await main()
    // Queue is offered, not shown, in a fresh layout.
    expect(screen.queryByRole('columnheader', { name: 'Queue' })).toBeNull()
    fireEvent.contextMenu(screen.getAllByRole('columnheader')[0], { clientX: 10, clientY: 10 })
    fireEvent.click(await screen.findByRole('menuitemcheckbox', { name: 'Queue' }))
    await waitFor(() => expect(JSON.parse(localStorage.getItem(LAYOUT_KEY) ?? '{}').hidden).not.toContain('queue'))
    expect(screen.getByRole('columnheader', { name: 'Queue' })).toBeTruthy()
    fireEvent.contextMenu(screen.getAllByRole('columnheader')[0], { clientX: 10, clientY: 10 })
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Reset Columns' }))
    await waitFor(() => expect(screen.queryByRole('columnheader', { name: 'Queue' })).toBeNull())
  })

  it('clicking a header sorts', async () => {
    await main()
    fireEvent.click(within(screen.getByRole('columnheader', { name: 'Name' })).getByRole('button'))
    await waitFor(() => expect(screen.getByRole('columnheader', { name: 'Name' }).getAttribute('aria-sort')).toBe('ascending'))
    const names = screen.getAllByRole('row').slice(1).map((r) => r.querySelector('bdi')?.textContent)
    expect(names).toEqual(['movie.mkv', 'report.pdf', 'ubuntu-server.iso', 'ubuntu.iso'])
  })

  it('density and inspector choices are saved as preferences', async () => {
    await main()
    fireEvent.mouseDown(screen.getByRole('menuitem', { name: 'View' }))
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Row Density' }))
    fireEvent.click(await screen.findByRole('menuitemcheckbox', { name: 'Compact' }))
    await waitFor(() => expect(ipc.called('ui_prefs_set')).toContainEqual({ patch: { density: 'compact' } }))
    expect(document.documentElement.dataset.density).toBe('compact')
    fireEvent.mouseDown(screen.getByRole('menuitem', { name: 'View' }))
    fireEvent.click(await screen.findByRole('menuitemcheckbox', { name: 'Inspector' }))
    await waitFor(() => expect(ipc.called('ui_prefs_set')).toContainEqual({ patch: { showInspector: false } }))
  })

  it('a queue is a desktop object: its menu starts and stops it', async () => {
    await renderWith(<MainWindow />, { view: view(library, { queues: [{ ...MAIN_QUEUE, order: [1, 2, 3, 4] }, { id: 2, name: 'Night', max_active: 1, limit_bps: null, running: false, order: [] }] }) })
    openSidebarQueues()
    fireEvent.contextMenu(within(screen.getByRole('navigation')).getByText('Night'), { clientX: 5, clientY: 5 })
    expect(menuItem('Stop').getAttribute('aria-disabled')).toBe('true')
    fireEvent.click(menuItem('Start'))
    await waitFor(() => expect(ipc.called('start_queue')).toEqual([{ id: 2 }]))
  })

  it('selected downloads dropped on a queue move there', async () => {
    await renderWith(<MainWindow />, { view: view(library, { queues: [{ ...MAIN_QUEUE, order: [1, 2, 3, 4] }, { id: 2, name: 'Night', max_active: 1, limit_bps: null, running: false, order: [] }] }) })
    openSidebarQueues()
    const target = within(screen.getByRole('navigation')).getByText('Night').closest('button')!
    const data = new Map<string, string>([['application/x-voltget-downloads', JSON.stringify([2, 3])]])
    const dataTransfer = { types: [...data.keys()], getData: (k: string) => data.get(k) ?? '', dropEffect: 'none' }
    fireEvent.dragOver(target, { dataTransfer })
    fireEvent.drop(target, { dataTransfer })
    await waitFor(() => expect(ipc.called('set_download_queue')).toEqual([{ id: 2, queue: 2 }, { id: 3, queue: 2 }]))
  })

  it('double-click opens the Progress window of an active download, Properties for the rest', async () => {
    await main([...library, item({ id: 5, name: 'broken.bin', state: 'failed' })])
    fireEvent.doubleClick(row('report.pdf'))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'properties', download: 2 } }))
    expect(ipc.called('open_download')).toEqual([])
    fireEvent.doubleClick(row('ubuntu.iso'))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'progress', download: 1, title: 'ubuntu.iso — VoltGet' } }))
    fireEvent.doubleClick(row('movie.mkv'))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'properties', download: 3 } }))
    fireEvent.doubleClick(row('broken.bin'))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'properties', download: 5 } }))
  })

  it('the connections column is the live count, explained as adaptive', async () => {
    await main()
    fireEvent.contextMenu(screen.getAllByRole('columnheader')[0], { clientX: 10, clientY: 10 })
    fireEvent.click(await screen.findByRole('menuitemcheckbox', { name: /Connections/ }))
    const cell = within(row('ubuntu.iso')).getByText('8')
    expect(cell.closest('[title]')?.getAttribute('title')).toMatch(/chosen automatically · limit 64/)
  })

  it('tray commands run through the same command path', async () => {
    await main()
    act(() => ipc.emit('voltget://tray_command', 'pause_all'))
    await waitFor(() => expect(ipc.called('pause_all')).toHaveLength(1))
    // One authoritative Core command, not a loop over rows.
    expect(ipc.called('pause_download')).toEqual([])
  })

  it('Pause All and Resume All are one Core command each, from toolbar and menu', async () => {
    await main()
    fireEvent.click(screen.getByTitle('Pause every running download'))
    await waitFor(() => expect(ipc.called('pause_all')).toHaveLength(1))
    fireEvent.mouseDown(screen.getByRole('menuitem', { name: 'Downloads' }))
    fireEvent.click(menuItem('Resume All'))
    await waitFor(() => expect(ipc.called('resume_all')).toHaveLength(1))
  })

  it('the Add arrow offers Add URL, Batch Download and Import', async () => {
    await main()
    fireEvent.click(button('More ways to add downloads'))
    expect(menuItem(/Add URL/)).toBeTruthy()
    expect(menuItem(/Import URLs/)).toBeTruthy()
    fireEvent.click(menuItem(/Batch/))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'batch' } }))
  })

  it('a category menu opens its folder through the Core', async () => {
    await main()
    fireEvent.contextMenu(within(screen.getByRole('navigation')).getByText('Archives'))
    fireEvent.click(menuItem('Open Category Folder'))
    await waitFor(() => expect(ipc.called('open_category_folder')).toEqual([{ id: 'archives' }]))
  })

  it('with completion windows off, a finished download shows one toast: Open, Open Folder, Close', async () => {
    const { store } = await renderWith(<MainWindow />, { view: view(library), prefs: { showCompletionWindow: false } })
    await screen.findByText('ubuntu.iso')
    act(() => store.completed.forEach((cb) => cb(2)))
    const toast = await screen.findByText(/^Finished: \u2066?report\.pdf\u2069?$/, {}, { timeout: 2000 })
    const box = toast.closest('[role="status"], .toast') as HTMLElement
    expect(within(box).getAllByRole('button').map((b) => b.textContent)).toEqual(['Open', 'Open Folder', 'Close'])
    fireEvent.click(within(box).getByRole('button', { name: 'Open Folder' }))
    await waitFor(() => expect(ipc.called('reveal_download')).toEqual([{ id: 2 }]))
    fireEvent.click(within(box).getByRole('button', { name: 'Close' }))
    await waitFor(() => expect(screen.queryByText(/^Finished: \u2066?report\.pdf\u2069?$/)).toBeNull())
  })

  it('an empty library says what can be dropped, with Add URL and Open Torrent', async () => {
    await renderWith(<MainWindow />, { view: view([]) })
    expect(await screen.findByText('Drop something here to download')).toBeTruthy()
    expect(screen.getByText('URL, torrent file, or magnet link')).toBeTruthy()
    const empty = document.querySelector('.empty') as HTMLElement
    fireEvent.click(within(empty).getByRole('button', { name: 'Add URL' }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'add', title: 'Add Download — VoltGet' } }))
    fireEvent.click(within(empty).getByRole('button', { name: 'Open Torrent' }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'torrent' } }))
  })
})

describe('Add Download', () => {
  const probe = { final_url: 'https://example.com/a.zip', file_name: 'a.zip', size: 2048, content_type: 'application/zip', range_capable: true, category: 'archives' }

  it('shows what the probe found, then Download Later adds without starting', async () => {
    ipc.handlers.set('probe_url', () => probe)
    await renderWith(<AddWindow />, { view: view([]) })
    fireEvent.change(screen.getByLabelText('URL'), { target: { value: 'https://example.com/a.zip' } })
    expect(await screen.findByText('2.00 KB', {}, { timeout: 3000 })).toBeTruthy()
    showAddDetails()
    expect(screen.getByText('Automatic (Archives)')).toBeTruthy()
    fireEvent.click(button('Download Later'))
    await waitFor(() => expect(ipc.called('create_download')).toHaveLength(1))
    // No queue chosen: none is sent, so a rule may choose one (B3).
    expect(ipc.called('create_download')[0]).toMatchObject({ request: { url: 'https://example.com/a.zip', start_immediately: false, queue: null } })
    await waitFor(() => expect(windowApi.close).toHaveBeenCalled())
  })

  it('shows where the file will go, as the Core resolves it', async () => {
    ipc.handlers.set('probe_url', () => probe)
    ipc.handlers.set('preview_destination', () => ({ folder: String.raw`D:\Downloads\Archives`, file_name: 'a (1).zip', renamed: true, category: 'archives' }))
    await renderWith(<AddWindow />, { view: view([]) })
    fireEvent.change(screen.getByLabelText('URL'), { target: { value: 'https://example.com/a.zip' } })
    // A name already taken is said in Quick Add too: a file conflict is never hidden (GUI-018).
    expect(await screen.findByText('a (1).zip', {}, { timeout: 3000 })).toBeTruthy()
    expect(screen.getByText(/already exists/)).toBeTruthy()
    showAddDetails()
    expect((screen.getByLabelText('Save to') as HTMLInputElement).placeholder).toBe(String.raw`D:\Downloads\Archives`)
    expect(screen.getByText(/already exists/)).toBeTruthy()
  })

  it('calls off the probe of an address typed over, and only once it was asked', async () => {
    ipc.handlers.set('probe_url', ({ url }) => ({ ...probe, final_url: url }))
    await renderWith(<AddWindow />, { view: view([]) })
    const field = screen.getByLabelText('URL')
    fireEvent.change(field, { target: { value: 'https://example.com/a.zip' } })
    await waitFor(() => expect(ipc.called('probe_url')).toHaveLength(1), { timeout: 3000 })
    // Typed over: the first address's probe is let go (its connection, kept
    // for a download, is closed).
    fireEvent.change(field, { target: { value: 'https://example.com/b.zip' } })
    await waitFor(() => expect(ipc.called('release_probe')).toEqual([{ url: 'https://example.com/a.zip' }]))
    // Typed over again before it was probed: nothing to call off.
    fireEvent.change(field, { target: { value: 'https://example.com/c.zip' } })
    await waitFor(() => expect(ipc.called('release_probe')).toEqual([{ url: 'https://example.com/a.zip' }]))
    await waitFor(() => expect(ipc.called('probe_url').map((a) => a.url)).toEqual(['https://example.com/a.zip', 'https://example.com/c.zip']), { timeout: 3000 })
  })

  it('a failed probe still lets the link be downloaded', async () => {
    ipc.handlers.set('probe_url', () => Promise.reject({ kind: 'network', message: 'connection refused' }))
    await renderWith(<AddWindow />, { view: view([]) })
    fireEvent.change(screen.getByLabelText('URL'), { target: { value: 'https://example.com/a.zip' } })
    expect(await screen.findByText(/You can still download this URL/, {}, { timeout: 3000 })).toBeTruthy()
    expect(button('Download Now').disabled).toBe(false)
  })

  it('a link already in VoltGet asks, and Show Existing adds nothing', async () => {
    ipc.handlers.set('probe_url', () => probe)
    // "Already in VoltGet" is the Core's answer, by its duplicate rule.
    ipc.handlers.set('find_existing', ({ url }) => (url === 'https://example.com/a.zip' ? 7 : null))
    await renderWith(<AddWindow />, { view: view([item({ id: 7, url: 'https://example.com/a.zip', name: 'a.zip', state: 'completed' })]) })
    fireEvent.change(screen.getByLabelText('URL'), { target: { value: 'https://example.com/a.zip' } })
    fireEvent.click(button('Download Now'))
    const dialog = await screen.findByRole('alertdialog')
    expect(within(dialog).getByText(/saves a new copy under a new name/)).toBeTruthy()
    expect(within(dialog).queryByText('Resume Existing')).toBeNull()
    fireEvent.click(within(dialog).getByText('Show Existing'))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'properties', download: 7 } }))
    expect(ipc.called('create_download')).toEqual([])
  })

  it('Download Again goes ahead; a paused duplicate offers Resume Existing', async () => {
    ipc.handlers.set('probe_url', () => probe)
    ipc.handlers.set('find_existing', ({ url }) => (url === 'https://example.com/a.zip' ? 8 : null))
    await renderWith(<AddWindow />, { view: view([item({ id: 8, url: 'https://example.com/a.zip', state: 'paused' })]) })
    fireEvent.change(screen.getByLabelText('URL'), { target: { value: 'https://example.com/a.zip' } })
    fireEvent.click(button('Download Now'))
    const dialog = await screen.findByRole('alertdialog')
    expect(within(dialog).getByText('Resume Existing')).toBeTruthy()
    fireEvent.click(within(dialog).getByText('Download Again'))
    await waitFor(() => expect(ipc.called('create_download')[0]).toMatchObject({ request: { start_immediately: true } }))
  })

  it('Escape closes a tool window', async () => {
    await renderWith(<SchedulerWindow />, { view: view([]) })
    fireEvent.keyDown(window, { key: 'Escape' })
    expect(windowApi.close).toHaveBeenCalled()
  })
})

describe('the Core store', () => {
  it('re-reads the snapshot when the configuration changes', async () => {
    let n = 0
    ipc.handlers.set('contract_version', () => 3)
    ipc.handlers.set('get_snapshot', () => {
      n++
      return { contract_version: 3, downloads: [], interfaces: [], settings: { global_limit_bps: null, acceleration: 'automatic', metered_networks: 'ask', download_dir: null, category_folders: false, max_connections_per_download: null, proxy: null }, aggregate_speed_bps: 0, queues: [], schedule: [], categories: [], default_download_dir: '' }
    })
    const store = new CoreStore()
    await store.start({ progress: false })
    expect(n).toBe(1)
    vi.useFakeTimers()
    ipc.emit('voltget://configuration_changed', null)
    ipc.emit('voltget://configuration_changed', null)
    await vi.advanceTimersByTimeAsync(200)
    vi.useRealTimers()
    await waitFor(() => expect(n).toBe(2))
    store.dispose()
  })

  it('refuses a Core it does not understand', async () => {
    ipc.handlers.set('contract_version', () => 2)
    await expect(new CoreStore().start({ progress: false })).rejects.toThrow(/contract version 2/)
  })
})

describe('Options › Categories: physical folders are the Core’s, not the UI language’s', () => {
  // Folder values chosen so they cannot come from the renderer: they appear
  // nowhere in its source and differ from every display label.
  const fromCore = [
    { id: 'video', name: 'Video', extensions: ['mkv'], mime_prefixes: [], folder: null, builtin: true, default_folder: 'core-video-dir' },
    { id: 'documents', name: 'Documents', extensions: ['pdf'], mime_prefixes: [], folder: null, builtin: true, default_folder: 'core/docs' },
    { id: 'custom-1', name: 'كتب', extensions: ['epub'], mime_prefixes: [], folder: null, builtin: false, default_folder: 'core-books' },
    { id: 'other', name: 'Other', extensions: [], mime_prefixes: [], folder: 'somewhere', builtin: true, default_folder: null }
  ]

  async function bulkPayload(locale: 'ar-EG' | 'en', label: string): Promise<[unknown, unknown][]> {
    const { CategoriesPanel } = await import('../windows/OptionsPanels')
    ipc.reset()
    const r = await renderWith(<CategoriesPanel />, { view: view([], { categories: fromCore }), locale })
    fireEvent.click(await screen.findByRole('button', { name: label }))
    // The categories it changes are named first (GUI-079).
    fireEvent.click(within(await screen.findByRole('alertdialog')).getByRole('button', { name: label }))
    // One Core command (GUI-079): the folders are the Core's own rule.
    await waitFor(() => expect(ipc.called('put_categories_in_subfolders')).toHaveLength(1))
    expect(ipc.called('update_category')).toEqual([])
    const sent = ipc.called('put_categories_in_subfolders').map((c) => [Object.keys(c).length, JSON.stringify(c)] as [unknown, unknown])
    r.unmount()
    return sent
  }

  it('the Arabic UI sends no folder at all, so never a translated label', async () => {
    const ar = await bulkPayload('ar-EG', 'مجلد فرعي لكل تصنيف')
    // Nothing the user sees, in any language, is in what is sent: the Core
    // takes each category's folder from its own rule (default_folder).
    expect(ar).toEqual([[0, '{}']])
    const arabic = /[؀-ۿ]/
    for (const [, payload] of ar) expect(arabic.test(String(payload))).toBe(false)
  })

  it('switching the language does not change the folder payload', async () => {
    const ar = await bulkPayload('ar-EG', 'مجلد فرعي لكل تصنيف')
    const en = await bulkPayload('en', 'Use a Subfolder for Each Category')
    expect(en).toEqual(ar)
  })
})

describe('a 10,000-download library in the main window', () => {
  it('renders only the rows in view', async () => {
    const big = Array.from({ length: 10_000 }, (_, i) => item({ id: i + 1, name: `bulk-${i}.bin`, state: 'queued' }))
    await renderWith(<MainWindow />, { view: view(big) })
    await screen.findByText('bulk-9999.bin')
    const rows = within(screen.getByRole('grid')).getAllByRole('row')
    // A 600 px viewport holds a few dozen rows plus overscan, never ten thousand.
    expect(rows.length).toBeLessThan(80)
    expect(screen.getByRole('grid').getAttribute('aria-rowcount')).toBe('10001')
  })
})

describe('many downloads finishing together', () => {
  it('with completion windows off, collapse into one toast, not a pile of popups', async () => {
    const { store } = await renderWith(<MainWindow />, { view: view(library), prefs: { showCompletionWindow: false } })
    await screen.findByText('ubuntu.iso')
    act(() => {
      for (const id of [1, 2, 3, 4]) store.completed.forEach((cb) => cb(id))
    })
    expect(await screen.findByText('4 downloads finished', {}, { timeout: 2000 })).toBeTruthy()
    expect(screen.queryByText(/^Finished: /)).toBeNull()
    expect(document.querySelectorAll('.toast').length).toBe(1)
    expect(screen.queryByRole('dialog')).toBeNull()
  })

  it('with completion windows on, each has its window and the main window adds no toast', async () => {
    const { store } = await main()
    act(() => {
      for (const id of [1, 2, 3, 4]) store.completed.forEach((cb) => cb(id))
    })
    await new Promise((r) => setTimeout(r, 900))
    expect(document.querySelectorAll('.toast').length).toBe(0)
    expect(screen.queryByRole('dialog')).toBeNull()
  })

  it('completions past the window limit are counted in one toast, never twice', async () => {
    const { store } = await main()
    act(() => {
      for (const id of [1, 2, 3, 4]) store.completed.forEach((cb) => cb(id))
      // The shell opened windows for 1 and 2 and had no room for 3 and 4.
      ipc.emit('voltget://completion_overflow', 3)
      ipc.emit('voltget://completion_overflow', 4)
    })
    expect(await screen.findByText('2 downloads finished', {}, { timeout: 2000 })).toBeTruthy()
    expect(document.querySelectorAll('.toast').length).toBe(1)
  })
})

describe('Exit', () => {
  it('File › Exit and tray › Exit are one path: asked while downloads run, then one real shutdown', async () => {
    await main()
    // Tray › Exit
    act(() => ipc.emit('voltget://tray_command', 'exit'))
    fireEvent.click(await screen.findByRole('button', { name: 'Exit VoltGet' }))
    await waitFor(() => expect(ipc.called('app_exit')).toHaveLength(1))

    // File › Exit reaches the same question and the same command.
    fireEvent.mouseDown(screen.getByRole('menuitem', { name: 'File' }))
    fireEvent.click(menuItem('Exit VoltGet'))
    fireEvent.click(await screen.findByRole('button', { name: 'Exit VoltGet' }))
    await waitFor(() => expect(ipc.called('app_exit')).toHaveLength(2))
  })

  it('with nothing running, Exit does not ask', async () => {
    await renderWith(<MainWindow />, { view: view(library.filter((d) => d.state !== 'downloading')) })
    await screen.findByText('report.pdf')
    act(() => ipc.emit('voltget://tray_command', 'exit'))
    await waitFor(() => expect(ipc.called('app_exit')).toHaveLength(1))
    expect(screen.queryByRole('dialog')).toBeNull()
  })
})
