// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Archives in the windows: the settings page, what a row says while an
 * extraction runs, and the Archive tab.
 *
 * Only the frontend's part is under test — which command a control sends,
 * which status a state maps to, and which bar a row draws. That extraction
 * works is tested against real 7-Zip in `voltget-archive` and against a
 * scripted engine in `voltget-app-api`.
 */
import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import { OptionsWindow } from '../windows/OptionsWindow'
import { PropertiesWindow, tabsFor, ARCHIVE_STATES } from '../windows/PropertiesWindow'
import { extractPercent, progressMode, statusOf, STATUS } from '../model/status'
import type { ArchiveState, CoreArchiveSummary, CoreSettings } from '../tauri/contract'

const settings = (extra: Partial<NonNullable<CoreSettings['archive']>> = {}): CoreSettings =>
  ({
    global_limit_bps: null,
    global_upload_limit_bps: null,
    acceleration: 'automatic',
    metered_networks: 'ask',
    download_dir: null,
    category_folders: false,
    max_connections_per_download: null,
    proxy: null,
    debrid: null,
    archive: {
      policy: 'ask',
      conflict: 'rename',
      delete_after: false,
      concurrency: 1,
      engine_path: 'C:\\Program Files\\7-Zip\\7z.exe',
      engine_version: '22.01',
      engine_problem: null,
      ...extra
    }
  }) as CoreSettings

const summary = (state: ArchiveState, extra: Partial<CoreArchiveSummary> = {}): CoreArchiveSummary => ({
  state,
  permille: 0,
  tasks: 1,
  current: 1,
  ...extra
})

/** A finished download that holds an archive, as the store would build it. */
const withArchive = (state: ArchiveState, extra: Partial<CoreArchiveSummary> = {}) =>
  item({
    id: 1,
    name: 'Release.zip',
    state: 'completed',
    total: 4096,
    done: 4096,
    archive: summary(state, extra)
  })

const detailsFor = (state: ArchiveState, extra: Record<string, unknown> = {}) => ({
  final_url: null,
  content_type: null,
  range_capable: false,
  segmentation_note: null,
  validator: null,
  resumed_bytes: 0,
  sha256: null,
  per_interface: [],
  multi_link_active: false,
  multi_link_reason: null,
  archive: {
    state,
    permille: 0,
    current: 0,
    tasks: [{ name: 'Release.zip', format: 'ZIP', volumes: 1, total_bytes: 8192, encrypted: false, output: null, done: false }],
    output_dir: null,
    fault: null,
    engine_detail: null,
    ...extra
  }
})

// ── the settings page ──────────────────────────────────────────────────────

describe('the Archives page', () => {
  it('shows the engine that was found and offers the conservative defaults', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'options', download: null, args: { focus: 'archives' } }
    await renderWith(<OptionsWindow />, { view: view([], { settings: settings() }) })

    expect(screen.getByText('7-Zip 22.01 is ready')).toBeTruthy()
    expect(screen.getByText('C:\\Program Files\\7-Zip\\7z.exe')).toBeTruthy()
    expect((screen.getByLabelText('After downloading') as HTMLSelectElement).value).toBe('ask')
    expect((screen.getByLabelText('If a file already exists') as HTMLSelectElement).value).toBe('rename')
    expect((screen.getByLabelText('Extract at once') as HTMLSelectElement).value).toBe('1')
    expect((screen.getByRole('checkbox', { name: /Delete the archive/ }) as HTMLInputElement).checked).toBe(false)
  })

  it('says so when there is no engine, rather than failing at the first archive', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'options', download: null, args: { focus: 'archives' } }
    const missing = settings({ engine_path: null, engine_version: null, engine_problem: '7-Zip was not found' })
    await renderWith(<OptionsWindow />, { view: view([], { settings: missing }) })

    // Once as the status, once as the reason: both say the same thing.
    expect(screen.getAllByText('7-Zip was not found').length).toBeGreaterThan(0)
    // And where to get it: VoltGet does not include it.
    expect(screen.getByText(/does not include 7-Zip/)).toBeTruthy()
  })

  it('lets the user choose a 7-Zip, which the Core checks, and go back to searching', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'options', download: null, args: { focus: 'archives' } }
    ipc.handlers.set('choose_seven_zip', () => 'D:/Tools/7-Zip/7z.exe')
    await renderWith(<OptionsWindow />, { view: view([], { settings: settings() }) })
    // Searching is what is already happening: nothing to go back to.
    expect(screen.queryByRole('button', { name: 'Find automatically' })).toBeNull()

    fireEvent.click(screen.getByRole('button', { name: 'Choose 7-Zip…' }))
    await waitFor(() => expect(ipc.called('set_archive_engine_path')).toEqual([{ path: 'D:/Tools/7-Zip/7z.exe' }]))
    // The picker starts where the current one is.
    expect(ipc.called('choose_seven_zip')[0]).toEqual({ initial: 'C:\\Program Files\\7-Zip\\7z.exe' })
  })

  it('offers to search again once a 7-Zip was chosen, and a cancelled pick changes nothing', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'options', download: null, args: { focus: 'archives' } }
    ipc.handlers.set('choose_seven_zip', () => null)
    await renderWith(<OptionsWindow />, { view: view([], { settings: settings({ custom_engine: 'D:/7z.exe' }) }) })
    expect(screen.getByText('Using the 7-Zip you chose.')).toBeTruthy()

    fireEvent.click(screen.getByRole('button', { name: 'Choose 7-Zip…' }))
    await waitFor(() => expect(ipc.called('choose_seven_zip').length).toBe(1))
    expect(ipc.called('set_archive_engine_path')).toEqual([])

    fireEvent.click(screen.getByRole('button', { name: 'Find automatically' }))
    await waitFor(() => expect(ipc.called('set_archive_engine_path')).toEqual([{ path: null }]))
  })

  it('each control sends the whole settings blob, with only its own field changed', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'options', download: null, args: { focus: 'archives' } }
    await renderWith(<OptionsWindow />, { view: view([], { settings: settings() }) })

    fireEvent.change(screen.getByLabelText('After downloading'), { target: { value: 'auto' } })
    await waitFor(() => expect(ipc.called('set_archive_settings').length).toBe(1))
    const sent = ipc.called('set_archive_settings')[0].settings as Record<string, unknown>
    expect(sent.policy).toBe('auto')
    expect(sent.conflict).toBe('rename')
    expect(sent.delete_after).toBe(false)
    expect(sent.concurrency).toBe(1)

    fireEvent.click(screen.getByRole('checkbox', { name: /Delete the archive/ }))
    await waitFor(() => expect(ipc.called('set_archive_settings').length).toBe(2))
    expect((ipc.called('set_archive_settings')[1].settings as Record<string, unknown>).delete_after).toBe(true)
  })
})

// ── the row ────────────────────────────────────────────────────────────────

describe('a row while its archive is extracted', () => {
  it('every archive state has a status, and each one belongs to a finished download', () => {
    for (const state of ARCHIVE_STATES) {
      const key = statusOf(withArchive(state))
      expect(STATUS[key], state).toBeTruthy()
      // Extraction never moves the download out of Completed, so every one
      // of these stays in the Completed bucket.
      expect(STATUS[key].bucket, state).toBe('completed')
    }
    // Done and cancelled are an ordinary finished download again.
    expect(statusOf(withArchive('complete'))).toBe('completed')
    expect(statusOf(withArchive('cancelled'))).toBe('completed')
  })

  it('says Extracting rather than pretending the download is still running', async () => {
    await renderWith(<MainWindow />, { view: view([withArchive('extracting', { permille: 420 })]) })
    const row = screen.getAllByRole('row')[1]
    expect(within(row).getByText('Extracting')).toBeTruthy()
    expect(within(row).queryByText('Downloading')).toBeNull()
  })

  it('draws extraction on its own bar, never mixed into the download’s', () => {
    const d = withArchive('extracting', { permille: 420 })
    expect(progressMode(d)).toBe('extract')
    expect(extractPercent(d)).toBeCloseTo(0.42)
    // The download's own numbers are untouched and still say 100%.
    expect(d.done).toBe(d.total)

    // A finished download with no extraction running has no second bar.
    expect(progressMode(withArchive('complete'))).toBe('full')
    expect(extractPercent(withArchive('complete'))).toBeNull()
    expect(extractPercent(withArchive('pending'))).toBeNull()
  })

  it('labels the bar so it is not read as the download’s progress', async () => {
    await renderWith(<MainWindow />, { view: view([withArchive('extracting', { permille: 420 })]) })
    const bar = screen.getAllByRole('progressbar')[0]
    expect(bar.getAttribute('aria-label')).toBe('Extracting')
    expect(bar.getAttribute('aria-valuenow')).toBe('42')
    expect(bar.className).toContain('extract')
  })

  it('offers Extract where it applies and Stop where it does not', async () => {
    const pending = withArchive('pending')
    const running = withArchive('extracting')
    expect(STATUS[statusOf(pending)].commands.has('extract')).toBe(true)
    expect(STATUS[statusOf(pending)].commands.has('stopExtract')).toBe(false)
    expect(STATUS[statusOf(running)].commands.has('stopExtract')).toBe(true)
    expect(STATUS[statusOf(running)].commands.has('extract')).toBe(false)
    // A finished extraction is done: there is nothing to offer.
    expect(STATUS[statusOf(withArchive('complete'))].commands.has('extract')).toBe(false)

    await renderWith(<MainWindow />, { view: view([pending]) })
    fireEvent.contextMenu(screen.getAllByRole('row')[1])
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Extract' }))
    await waitFor(() => expect(ipc.called('extract_archive')).toEqual([{ id: 1, password: null }]))
  })
})

// ── the tab ────────────────────────────────────────────────────────────────

describe('the Archive tab', () => {
  it('is part of Security & Content, which a download still transferring does not have', () => {
    expect(tabsFor(withArchive('pending')).map((x) => x.id)).toContain('content')
    expect(tabsFor(item({ id: 2 })).map((x) => x.id)).not.toContain('content')
  })

  it('shows what was found and starts extraction from there', async () => {
    ipc.handlers.set('get_download', () => ({ summary: withArchive('pending'), ...detailsFor('pending') }))
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 1, args: null }
    await renderWith(<PropertiesWindow />, { view: view([withArchive('pending')]) })

    fireEvent.click(await screen.findByRole('tab', { name: 'Security & Content' }))
    const panel = await screen.findByRole('tabpanel')
    expect(within(panel).getByText('Release.zip')).toBeTruthy()
    expect(within(panel).getByText('ZIP')).toBeTruthy()

    fireEvent.click(screen.getByRole('button', { name: 'Extract' }))
    await waitFor(() => expect(ipc.called('extract_archive')).toEqual([{ id: 1, password: null }]))
  })

  it('asks for a password only when one is needed, and sends it once', async () => {
    const d = withArchive('waiting_for_password')
    ipc.handlers.set('get_download', () => ({
      summary: d,
      ...detailsFor('waiting_for_password', { fault: { code: 'password_required' } })
    }))
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 1, args: null }
    await renderWith(<PropertiesWindow />, { view: view([d]) })

    fireEvent.click(await screen.findByRole('tab', { name: 'Security & Content' }))
    expect(screen.getByText('This archive needs a password.')).toBeTruthy()
    const field = (await screen.findByLabelText('Password')) as HTMLInputElement
    expect(field.type).toBe('password')

    fireEvent.change(field, { target: { value: 'open sesame' } })
    fireEvent.click(screen.getByRole('button', { name: 'Try Again' }))
    await waitFor(() => expect(ipc.called('extract_archive')).toEqual([{ id: 1, password: 'open sesame' }]))
    // The field is cleared: nothing here holds on to it.
    await waitFor(() => expect((screen.getByLabelText('Password') as HTMLInputElement).value).toBe(''))
  })

  it('says why in the user’s words, with the numbers the failure carried', async () => {
    const d = withArchive('failed')
    ipc.handlers.set('get_download', () => ({
      summary: d,
      ...detailsFor('failed', { fault: { code: 'missing_volume', detail: 'Game.part3.rar' } })
    }))
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 1, args: null }
    await renderWith(<PropertiesWindow />, { view: view([d]) })

    fireEvent.click(await screen.findByRole('tab', { name: 'Security & Content' }))
    expect(screen.getByText('Part of this archive is missing: Game.part3.rar')).toBeTruthy()
  })

  it('shows where it went once it worked, and stops offering to do it again', async () => {
    const d = withArchive('complete', { permille: 1000 })
    ipc.handlers.set('get_download', () => ({
      summary: d,
      ...detailsFor('complete', {
        permille: 1000,
        output_dir: 'C:\\dl\\Release',
        tasks: [{ name: 'Release.zip', format: 'ZIP', volumes: 1, total_bytes: 8192, encrypted: false, output: 'C:\\dl\\Release', done: true }]
      })
    }))
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 1, args: null }
    await renderWith(<PropertiesWindow />, { view: view([d]) })

    fireEvent.click(await screen.findByRole('tab', { name: 'Security & Content' }))
    expect(screen.getByText('C:\\dl\\Release')).toBeTruthy()
    expect((screen.getByRole('button', { name: 'Try Again' }) as HTMLButtonElement).disabled).toBe(true)
  })

  it('stops an extraction that is running', async () => {
    const d = withArchive('extracting', { permille: 300 })
    ipc.handlers.set('get_download', () => ({ summary: d, ...detailsFor('extracting', { permille: 300 }) }))
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 1, args: null }
    await renderWith(<PropertiesWindow />, { view: view([d]) })

    fireEvent.click(await screen.findByRole('tab', { name: 'Security & Content' }))
    fireEvent.click(screen.getByRole('button', { name: 'Stop Extracting' }))
    await waitFor(() => expect(ipc.called('cancel_extraction')).toEqual([{ id: 1 }]))
  })
})
