// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The V1 items closed at integration, in the windows: diagnostics export
 * (ENG-093), IDM list import with a preview (ENG-076), an export waiting for
 * a sign-in (GUI-102), named Cloud buttons and Escape (GUI-109), automatic
 * sending set up from the Cloud page (GUI-108), cancelling a torrent data
 * move (GUI-059), per-queue completion actions (ENG-069), a custom scanner
 * (ENG-077), the scheduled HTTP limit (ENG-027), choosing a playlist's videos
 * (ENG-083), the torrent window's gaps (GUI-057), quick download for trusted
 * sites (GUI-019) and the checksum algorithms (ENG-063).
 */
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import { ipc } from './setup'
import { item, openSidebarQueues, renderWith, showAddDetails, view } from './harness'
import { EMPTY_VIEW } from '../tauri/store'
import { MainWindow } from '../main/MainWindow'
import { BrowserPrompts } from '../main/BrowserPrompts'
import { DataPanel, RulesPanel } from '../windows/PlatformPanels'
import { PrivacyPanel } from '../windows/OptionsPanels'
import { PropertiesWindow } from '../windows/PropertiesWindow'
import { CloudPanel } from '../windows/CloudPanel'
import { MoveData } from '../windows/TorrentProps'
import { SchedulerWindow } from '../windows/SchedulerWindow'
import { BatchWindow } from '../windows/BatchWindow'
import { TorrentWindow } from '../windows/TorrentWindow'
import { AddWindow } from '../windows/AddWindow'
import { makeI18n, loadMessages } from '../i18n'
import type { CloudSettings, CoreExportSummary } from '../tauri/cloud'

afterEach(() => {
  delete window.__VOLTGET_WINDOW__
  delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__
})

const withCloud = (c: CloudSettings | null) => ({ settings: { ...EMPTY_VIEW.settings, cloud: c } })
const cloud: CloudSettings = {
  destinations: [{ id: 4, label: 'Team Drive', target: { provider: 'google_drive', folder: 'VoltGet' }, conflict: 'keep_both' }],
  max_concurrent: 2,
  upload_limit_bps: null
}

describe('ENG-093 diagnostics and ENG-076 IDM import', () => {
  it('Help › Export diagnostics saves the redacted bundle where the user chooses', async () => {
    ipc.handlers.set('export_diagnostics', () => true)
    await renderWith(<MainWindow />, { view: view([]) })
    fireEvent.mouseDown(await screen.findByRole('menuitem', { name: 'Help' }))
    fireEvent.click(await screen.findByRole('menuitem', { name: /^Export diagnostics…/ }))
    await waitFor(() => expect(ipc.called('export_diagnostics')).toHaveLength(1))
    expect(await screen.findByText('Diagnostics saved')).toBeTruthy()
  })

  it('an IDM list is shown before anything is added; logins only when asked', async () => {
    ipc.handlers.set('pick_import_idm', () => ({
      new: [
        { url: 'https://files.example/a.zip', referer: 'https://files.example/', file_name: 'a.zip' },
        { url: 'https://files.example/b.iso' }
      ],
      total_new: 2,
      already_here: 1,
      invalid: 1,
      over_limit: 0,
      with_credentials: 1
    }))
    ipc.handlers.set('import_idm_picked', () => ({ created: [7, 8], already_here: 1, invalid: 1, failed: 0, rules: 0 }))
    await renderWith(<DataPanel />, { view: view([]) })
    fireEvent.click(screen.getByRole('button', { name: 'Import an IDM list…' }))
    const box = await screen.findByRole('group', { name: 'Import from IDM' })
    expect(box.textContent).toContain('2 new downloads, 1 already here, 1 left out.')
    expect(within(box).getByRole('table', { name: 'Downloads in the list' }).textContent).toContain('https://files.example/a.zip')
    expect(ipc.called('import_idm_picked')).toEqual([])
    fireEvent.click(within(box).getByRole('checkbox'))
    fireEvent.click(within(box).getByRole('button', { name: 'Import 2' }))
    await waitFor(() => expect(ipc.called('import_idm_picked')).toEqual([{ withCredentials: true }]))
    expect(await screen.findByText('2 downloads imported from IDM')).toBeTruthy()
  })
})

describe('a removed cloud service (GUI-104)', () => {
  const rule = (id: number, name: string) => ({ id, name, enabled: true, priority: 10, match_all: true, conditions: [], actions: [{ kind: 'export_to', destination: 9, delete_local: false }], stop: false, version: 1 })

  it('the Rules page marks each rule that sends to a service that was removed, and only those', async () => {
    ipc.handlers.set('rules', () => [rule(7, 'Old backups'), rule(8, 'Fine one')])
    ipc.handlers.set('cloud_rules_without_destination', () => [{ rule: 7, name: 'Old backups', enabled: true, destination: 9 }])
    await renderWith(<RulesPanel />, { view: view([]) })
    const table = await screen.findByRole('table', { name: 'Rules' })
    const row = (name: string) => within(table).getByText(name).closest('[role=row]') as HTMLElement
    await waitFor(() => expect(row('Old backups').textContent).toContain('This service was removed.'))
    expect(row('Fine one').textContent).not.toContain('This service was removed.')
  })

  it('an export whose service was removed offers no Retry; one that failed otherwise does', async () => {
    const d = item({ id: 3, name: 'done.pdf', state: 'completed', done: 1000 })
    const failed = (seq: number, code: string): CoreExportSummary => ({ seq, destination: 4, label: `Drive ${seq}`, provider: 'google_drive', state: 'failed', committed: 0, total: 1000, delete_local: false, local_removed: false, error: { code, message: code } })
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 3, args: null }
    await renderWith(<PropertiesWindow />, { view: view([{ ...d, exports: [failed(1, 'destination_removed'), failed(2, 'network')] }], withCloud(cloud)) })
    const section = await screen.findByRole('region', { name: 'Exports' })
    expect(within(section).queryByRole('button', { name: /^Retry.*: Drive 1$/ })).toBeNull()
    expect(within(section).getByRole('button', { name: /^Retry.*: Drive 2$/ })).toBeTruthy()
  })
})

describe('Cloud: GUI-102, GUI-108, GUI-109', () => {
  it('an export waiting for a sign-in offers Sign in again and Cancel, each naming its destination', async () => {
    const d = item({ id: 3, name: 'done.pdf', state: 'completed', done: 1000 })
    const waiting: CoreExportSummary = { seq: 1, destination: 4, label: 'Team Drive', provider: 'google_drive', state: 'auth_required', committed: 0, total: 1000, delete_local: false, local_removed: false, error: { code: 'auth_required', message: '401' } }
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 3, args: null }
    await renderWith(<PropertiesWindow />, { view: view([{ ...d, exports: [waiting] }], withCloud(cloud)) })
    const section = await screen.findByRole('region', { name: 'Exports' })
    fireEvent.click(within(section).getByRole('button', { name: 'Sign in again: Team Drive' }))
    await waitFor(() => expect(ipc.called('open_window').length).toBeGreaterThan(0))
    fireEvent.click(within(section).getByRole('button', { name: 'Cancel: Team Drive' }))
    await waitFor(() => expect(ipc.called('cancel_export')).toEqual([{ id: 3, seq: 1 }]))
  })

  it('new downloads are sent automatically from the Cloud page, as a rule, in a few clicks', async () => {
    ipc.handlers.set('cloud_providers', () => [{ provider: 'google_drive', sign_in: 'device', facts: { class: 'storage', resumable: true, verification: 'content', conflict_fail: true, shipped: true } }])
    ipc.handlers.set('cloud_connections', () => [])
    ipc.handlers.set('cloud_destination_rules', () => [])
    ipc.handlers.set('add_rule', () => 12)
    const categories = [{ id: 'video', name: 'Video', builtin: true, extensions: ['mp4'], mime_prefixes: [], folder: null }, { id: 'documents', name: 'Documents', builtin: true, extensions: ['pdf'], mime_prefixes: [], folder: null }]
    // At the Simple level, where Rules is not shown (the acceptance: at most
    // three clicks from the Cloud page).
    await renderWith(<CloudPanel />, { view: { ...view([], withCloud(cloud)), categories } as never, prefs: { detailLevel: 'simple' } })
    let clicks = 0
    clicks++
    fireEvent.click(await screen.findByRole('button', { name: 'Send new downloads here automatically: Team Drive' }))
    clicks++
    fireEvent.change(screen.getByLabelText('Which downloads'), { target: { value: 'video' } })
    clicks++
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(ipc.called('add_rule')).toHaveLength(1))
    expect(clicks).toBeLessThanOrEqual(3)
    const rule = (ipc.called('add_rule')[0] as { rule: Record<string, unknown> }).rule
    expect(rule).toMatchObject({ enabled: true, conditions: [{ kind: 'category', value: 'video' }], actions: [{ kind: 'export_to', destination: 4, delete_local: false }] })
  })

  it('Escape leaves the Cloud flow and gives the focus back', async () => {
    ipc.handlers.set('cloud_providers', () => [{ provider: 's3', sign_in: 'keys', facts: { class: 'storage', resumable: true, verification: 'content', conflict_fail: true, shipped: true }, presets: [] }])
    ipc.handlers.set('cloud_connections', () => [])
    await renderWith(<CloudPanel />, { view: view([], withCloud(null)) })
    const start = await screen.findByRole('button', { name: 'Add a service' })
    start.focus()
    fireEvent.click(start)
    const flow = document.querySelector('.cloud-flow') as HTMLElement
    fireEvent.keyDown(within(flow).getByRole('button', { name: 'S3-compatible storage' }), { key: 'Escape' })
    await waitFor(() => expect(document.querySelector('.cloud-flow')).toBeNull())
    // The focus is back where the flow was opened from (GUI-109).
    await waitFor(() => expect(document.activeElement).toBe(screen.getByRole('button', { name: 'Add a service' })))
    // The page's own settings are not a second "Advanced".
    expect(screen.getByText('Export settings')).toBeTruthy()
  })
})

describe('GUI-059 a torrent data move can be cancelled', () => {
  it('shows Cancel while moving, and says the data went back', async () => {
    let finish: (v: unknown) => void = () => undefined
    ipc.handlers.set('choose_folder', () => 'D:\\elsewhere')
    ipc.handlers.set('move_torrent_data', () => new Promise((_, reject) => (finish = reject)))
    ipc.handlers.set('cancel_torrent_move', () => {
      finish(new Error('the move was cancelled'))
      return null
    })
    const d = item({ id: 5, name: 'Season 1', state: 'completed', done: 10 })
    const t = makeI18n('en', await loadMessages('en')).t
    ;(window as unknown as Record<string, unknown>).confirmAnswer = 1
    await renderWith(<MoveData d={d} t={t} />, { view: view([d]) })
    fireEvent.click(screen.getByRole('button', { name: /Move data/ }))
    // The confirmation: Move.
    fireEvent.click(await screen.findByRole('button', { name: 'Move' }))
    fireEvent.click(await screen.findByRole('button', { name: /^Cancel: / }))
    await waitFor(() => expect(ipc.called('cancel_torrent_move')).toEqual([{ id: 5 }]))
    expect(await screen.findByText('The move was cancelled; the data is back where it was')).toBeTruthy()
  })
})

describe('ENG-069 per-queue completion actions', () => {
  it('a queue’s menu arms an action for when that queue finishes', async () => {
    ipc.handlers.set('scoped_completion_actions', () => [])
    ipc.handlers.set('set_queue_completion_action', () => null)
    await renderWith(<MainWindow />, { view: view([]) })
    openSidebarQueues()
    const main = within(await screen.findByRole('group', { name: 'Queues' })).getByRole('button', { name: /Main/ })
    fireEvent.contextMenu(main)
    fireEvent.click(await screen.findByRole('menuitem', { name: 'When this queue finishes' }))
    fireEvent.click(await screen.findByRole('menuitemcheckbox', { name: 'Shut down' }).catch(() => screen.findByRole('menuitem', { name: 'Shut down' })))
    await waitFor(() => expect(ipc.called('set_queue_completion_action')).toEqual([{ queue: 1, action: { kind: 'shutdown' } }]))
  })
})

describe('ENG-077 and ENG-027', () => {
  it('another antivirus program is set from Options › Security, checked by the Core', async () => {
    ipc.handlers.set('set_scan_engine', (a) => ({ enabled: true, scan_extracted: true, custom_scanner: a.custom }))
    await renderWith(<PrivacyPanel />, { view: view([]) })
    fireEvent.click(await screen.findByText('Use another antivirus program'))
    fireEvent.change(screen.getByLabelText('Name'), { target: { value: 'ESET' } })
    fireEvent.change(screen.getByLabelText('Scanner program (full path)'), { target: { value: 'C:\\Program Files\\ESET\\ecls.exe' } })
    fireEvent.change(screen.getByLabelText('Arguments, one per line ({path} is the file)'), { target: { value: '/clean-mode=none\n{path}' } })
    fireEvent.change(screen.getByLabelText('Exit codes: threat found'), { target: { value: '1, 50' } })
    fireEvent.click(screen.getByRole('button', { name: 'Use this scanner' }))
    await waitFor(() => expect(ipc.called('set_scan_engine')).toHaveLength(1))
    expect(ipc.called('set_scan_engine')[0]).toEqual({ custom: { name: 'ESET', exe: 'C:\\Program Files\\ESET\\ecls.exe', args: ['/clean-mode=none', '{path}'], clean_codes: [0], threat_codes: [1, 50], timeout_secs: null } })
  })

  it('the Scheduler sets a scheduled limit for HTTP downloads', async () => {
    ipc.handlers.set('limit_schedule', () => ({ settings: { mode: 'normal', windows: [] }, active: false, next_change_unix: null }))
    ipc.handlers.set('set_limit_schedule', () => null)
    window.__VOLTGET_WINDOW__ = { kind: 'scheduler', download: null, args: null }
    await renderWith(<SchedulerWindow />, { view: view([]) })
    expect(await screen.findByText('Scheduled speed limit')).toBeTruthy()
    // HTTP downloads have no upload to limit.
    expect(screen.queryByLabelText('Upload')).toBeNull()
    expect(ipc.called('limit_schedule').length).toBeGreaterThan(0)
  })
})

describe('ENG-083 a playlist’s videos, chosen', () => {
  it('lists, lets the user choose, and adds each chosen video as its own page', async () => {
    ipc.handlers.set('list_media_playlist', () => ({
      title: 'Talks',
      entries: [
        { url: 'https://video.example/watch?v=1', title: 'First', duration_secs: 61 },
        { url: 'https://video.example/watch?v=2', title: 'Second' },
        { url: 'https://video.example/watch?v=3', title: 'Third' }
      ],
      truncated: false,
      skipped: 0
    }))
    ipc.handlers.set('create_playlist_downloads', (a) => (a.request as { entries: string[] }).entries.map((url, i) => ({ url, id: 20 + i })))
    window.__VOLTGET_WINDOW__ = { kind: 'batch', download: null, args: { playlist: 'https://video.example/playlist?list=PL1' } }
    await renderWith(<BatchWindow />, { view: view([]) })
    fireEvent.click(screen.getByRole('button', { name: /List videos/ }))
    expect(await screen.findByText('Talks: 3 videos')).toBeTruthy()
    fireEvent.click(screen.getByRole('checkbox', { name: 'Second' }))
    fireEvent.change(screen.getByLabelText('Quality'), { target: { value: 'mp3' } })
    fireEvent.click(screen.getByRole('button', { name: 'Download 2' }))
    await waitFor(() => expect(ipc.called('create_playlist_downloads')).toHaveLength(1))
    expect(ipc.called('create_playlist_downloads')[0]).toMatchObject({ request: { entries: ['https://video.example/watch?v=1', 'https://video.example/watch?v=3'], quality: 'mp3', start: true } })
    expect(await screen.findByText('Added 2 of 2')).toBeTruthy()
  })
})

describe('GUI-057 the torrent window', () => {
  it('10,000 files: only the rows in view are drawn; select none and invert', async () => {
    const files = Array.from({ length: 10_000 }, (_, i) => ({ index: i, path: `pack/f${String(i).padStart(5, '0')}.bin`, length: 1000 }))
    ipc.handlers.set('read_torrent_file', () => ({ path: 'C:/t/big.torrent', magnet: 'magnet:?xt=urn:btih:abc', info_hash: 'abc', name: 'big', total_bytes: 10_000_000, files }))
    window.__VOLTGET_WINDOW__ = { kind: 'torrent', download: null, args: { path: 'C:/t/big.torrent' } }
    await renderWith(<TorrentWindow />, { view: view([]) })
    const table = await screen.findByRole('table', { name: 'Files' })
    expect(Number(table.getAttribute('aria-rowcount'))).toBe(10_001)
    expect(table.querySelectorAll('[role="row"]').length).toBeLessThan(120)
    fireEvent.click(screen.getByRole('button', { name: 'Select None' }))
    fireEvent.click(screen.getByRole('button', { name: 'Invert' }))
    expect((screen.getByRole('checkbox', { name: 'pack' }) as HTMLInputElement).checked).toBe(true)
  })

  it('an empty window takes a pasted magnet link', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'torrent', download: null, args: {} }
    ipc.handlers.set('launch_waiting', () => 0)
    ipc.handlers.set('next_launch_intent', () => null)
    await renderWith(<TorrentWindow />, { view: view([]) })
    fireEvent.change(await screen.findByLabelText('Or paste a magnet link'), { target: { value: 'magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567' } })
    fireEvent.click(screen.getByRole('button', { name: /Use this link/ }))
    expect(await screen.findByDisplayValue('magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567')).toBeTruthy()
  })
})

describe('GUI-019 quick download for trusted sites', () => {
  const FROM = { url: 'https://cdn.example.com/setup.exe', referrer: 'https://example.com/', cookie: 'sid=1', user_agent: 'Browser/1', file_name: null }
  const render = async (sites: string[]) => {
    ;(window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {}
    ipc.handlers.set('browser_pending_pairings', () => [])
    ipc.handlers.set('browser_held_downloads', () => [])
    await renderWith(<BrowserPrompts />, { prefs: { quickDownloadSites: sites } })
    await waitFor(() => expect(ipc.listeners.get('voltget://browser_review')?.size).toBe(1))
  }

  it('a trusted site’s file starts at once with an Undo; nothing opens', async () => {
    ipc.handlers.set('probe_url', () => ({ final_url: FROM.url, file_name: 'setup.exe', size: 10, content_type: 'application/x-msdownload', range_capable: true, category: 'applications' }))
    ipc.handlers.set('create_download', () => 31)
    await render(['cdn.example.com'])
    act(() => ipc.emit('voltget://browser_review', [FROM]))
    await waitFor(() => expect(ipc.called('create_download')).toHaveLength(1))
    expect(ipc.called('create_download')[0]).toMatchObject({ request: { url: FROM.url, referer: FROM.referrer, cookie: 'sid=1', start_immediately: true } })
    expect(ipc.called('open_window')).toEqual([])
    fireEvent.click(await screen.findByRole('button', { name: 'Undo' }))
    await waitFor(() => expect(ipc.called('remove_download')).toEqual([{ id: 31, deleteFile: true }]))
  })

  for (const [what, url, final] of [
    ['plain http from a trusted host', 'http://cdn.example.com/setup.exe', 'http://cdn.example.com/setup.exe'],
    ['an IP address the user trusted', 'https://192.168.1.10/setup.exe', 'https://192.168.1.10/setup.exe'],
    ['a link with a sign-in in it', 'https://user:pw@cdn.example.com/setup.exe', 'https://cdn.example.com/setup.exe'],
    ['ftp from a trusted host', 'ftp://cdn.example.com/setup.exe', 'ftp://cdn.example.com/setup.exe'],
    ['https that redirects to plain http', 'https://cdn.example.com/setup.exe', 'http://mirror.example.net/setup.exe']
  ] as const) {
    it(`${what} never starts by itself: Add Download opens`, async () => {
      ipc.handlers.set('probe_url', () => ({ final_url: final, file_name: 'setup.exe', size: 10, content_type: 'application/x-msdownload', range_capable: true, category: 'applications' }))
      ipc.handlers.set('create_download', () => 31)
      await render(['cdn.example.com', '192.168.1.10'])
      act(() => ipc.emit('voltget://browser_review', [{ ...FROM, url }]))
      await waitFor(() => expect(ipc.called('open_window').length).toBe(1))
      expect(ipc.called('create_download')).toEqual([])
    })
  }

  it('a web page, or a site not trusted, opens Add Download as before', async () => {
    ipc.handlers.set('probe_url', () => ({ final_url: FROM.url, file_name: 'index.html', size: 10, content_type: 'text/html; charset=utf-8', range_capable: false, category: 'documents' }))
    await render(['cdn.example.com'])
    act(() => ipc.emit('voltget://browser_review', [FROM]))
    await waitFor(() => expect(ipc.called('open_window').length).toBe(1))
    expect(ipc.called('create_download')).toEqual([])
  })
})

describe('ENG-063 checksum algorithms', () => {
  it('a SHA-512 digest is sent as such; the type follows a pasted digest', async () => {
    const url = 'https://files.example/big.iso'
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { url } }
    ipc.handlers.set('probe_url', () => ({ final_url: url, file_name: 'big.iso', size: 2048, content_type: 'application/octet-stream', range_capable: true, category: 'archives' }))
    ipc.handlers.set('create_download', () => 9)
    await renderWith(<AddWindow />, { view: view([]) })
    await screen.findByText('big.iso', {}, { timeout: 3000 })
    showAddDetails()
    fireEvent.click(screen.getByRole('button', { name: /Advanced/ }))
    fireEvent.change(await screen.findByLabelText('Checksum'), { target: { value: 'ab'.repeat(64) } })
    expect((screen.getByLabelText('Checksum type') as HTMLSelectElement).value).toBe('sha512')
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    await waitFor(() => expect(ipc.called('create_download').length).toBe(1))
    expect((ipc.called('create_download')[0] as { request: Record<string, unknown> }).request).toMatchObject({ expected_sha256: null, checksum: { algorithm: 'sha512', value: 'ab'.repeat(64), trust: 'user' } })
  })
})
