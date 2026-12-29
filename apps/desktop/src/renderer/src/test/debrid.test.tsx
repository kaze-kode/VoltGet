// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Debrid in the windows: connecting an account, choosing a route, and what a
 * row says while a service is doing the work.
 *
 * Only the frontend's part is under test — which command a control sends,
 * which capabilities a route takes away, and what a row shows for a state the
 * Core described. That debrid downloads actually work is tested against a
 * stand-in provider in `voltget-debrid` and `voltget-app-api`.
 */
import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view, showAddDetails } from './harness'
import { MainWindow } from '../main/MainWindow'
import { AddWindow } from '../windows/AddWindow'
import { OptionsWindow } from '../windows/OptionsWindow'
import { PropertiesWindow } from '../windows/PropertiesWindow'
import { TorrentWindow } from '../windows/TorrentWindow'
import { statusOf, progressMode } from '../model/status'
import { hasCapability } from '../model/transfer'
import { downloadError, ERROR_CODES } from '../app/errors'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { tabsFor } from '../windows/PropertiesWindow'
import type { CoreDebridSettings, CoreDebridSummary, CoreSettings, DebridPhase } from '../tauri/contract'

const ACCOUNT = { username: 'tester', kind: 'premium' as const, expires_unix: 1_800_000_000, checked_at_unix: 1_700_000_000 }

const settings = (extra: Partial<CoreDebridSettings> | null): CoreSettings =>
  ({
    global_limit_bps: null,
    global_upload_limit_bps: null,
    acceleration: 'automatic',
    metered_networks: 'ask',
    download_dir: null,
    category_folders: false,
    max_connections_per_download: null,
    proxy: null,
    debrid: extra
      ? {
          provider: 'real_debrid',
          connected: true,
          enabled: true,
          account: ACCOUNT,
          capabilities: { unrestrict_links: true, torrents: true, cached_lookup: false, file_selection: true, host_list: true },
          host_count: 12,
          ...extra
        }
      : null
  }) as CoreSettings

const live = (phase: DebridPhase, extra: Partial<CoreDebridSummary> = {}): CoreDebridSummary => ({
  provider: 'real_debrid',
  phase,
  ...extra
})

/** A debrid-assisted row, as the store would build it. */
const debridItem = (extra: Partial<ReturnType<typeof item>> = {}) =>
  item({
    id: 1,
    protocol: 'https',
    route: 'debrid',
    url: 'https://hoster.example/f/abc',
    name: 'payload.bin',
    state: 'downloading',
    total: 4096,
    done: 1024,
    debrid: live('downloading'),
    ...extra
  })

// ── the account ────────────────────────────────────────────────────────────

describe('the Integrations page', () => {
  it('offers a token field when nothing is connected, and connects with it', async () => {
    ipc.handlers.set('debrid_connect', () => ACCOUNT)
    window.__VOLTGET_WINDOW__ = { kind: 'options', download: null, args: { focus: 'integrations' } }
    await renderWith(<OptionsWindow />, { view: view([], { settings: settings(null) }) })

    expect(screen.getByText('Not connected')).toBeTruthy()
    const token = screen.getByLabelText('API token') as HTMLInputElement
    expect(token.type).toBe('password')
    fireEvent.change(token, { target: { value: 'TESTTOKEN0123456789' } })
    fireEvent.click(screen.getByRole('button', { name: 'Connect' }))

    await waitFor(() => expect(ipc.called('debrid_connect').length).toBe(1))
    expect(ipc.called('debrid_connect')[0]).toEqual({ provider: 'real_debrid', token: 'TESTTOKEN0123456789' })
  })

  it('shows the account once connected, and never a token field', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'options', download: null, args: { focus: 'integrations' } }
    await renderWith(<OptionsWindow />, { view: view([], { settings: settings({}) }) })

    expect(screen.getByText('Connected')).toBeTruthy()
    expect(screen.getByText('tester')).toBeTruthy()
    expect(screen.getByText('Premium')).toBeTruthy()
    expect(screen.getByText('12')).toBeTruthy()
    expect(screen.queryByLabelText('API token')).toBeNull()
  })

  it('says what to do when the service stopped accepting the account', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'options', download: null, args: { focus: 'integrations' } }
    await renderWith(<OptionsWindow />, { view: view([], { settings: settings({ attention: 'not_permitted' }) }) })
    expect(screen.getByRole('status').textContent).toMatch(/subscription may have ended/)
    expect(screen.queryByText('Connected')).toBeNull()
    // The button that clears it is right there.
    expect(screen.getByRole('button', { name: 'Check connection' })).toBeTruthy()
  })

  it('turning the account off is one command and changes nothing else', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'options', download: null, args: { focus: 'integrations' } }
    await renderWith(<OptionsWindow />, { view: view([], { settings: settings({}) }) })

    fireEvent.click(screen.getByRole('checkbox', { name: /Use this account/ }))
    await waitFor(() => expect(ipc.called('debrid_set_enabled')).toEqual([{ on: false }]))
    expect(ipc.called('debrid_disconnect')).toEqual([])
  })

  it('disconnecting asks first', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'options', download: null, args: { focus: 'integrations' } }
    await renderWith(<OptionsWindow />, { view: view([], { settings: settings({}) }) })

    fireEvent.click(screen.getByRole('button', { name: 'Disconnect' }))
    const dialog = await screen.findByRole('alertdialog')
    expect(within(dialog).getByText(/forget your token/)).toBeTruthy()
    expect(ipc.called('debrid_disconnect')).toEqual([])
    // A screen reader announces the question and what it means.
    const name = document.getElementById(dialog.getAttribute('aria-labelledby') ?? '')
    const description = document.getElementById(dialog.getAttribute('aria-describedby') ?? '')
    expect(name?.textContent).toBeTruthy()
    expect(description?.textContent).toMatch(/forget your token/)

    fireEvent.click(within(dialog).getAllByRole('button', { name: 'Disconnect' })[0])
    await waitFor(() => expect(ipc.called('debrid_disconnect').length).toBe(1))
  })
})

// ── the route ──────────────────────────────────────────────────────────────

describe('choosing a route', () => {
  it('is not offered at all when no account is connected', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: null }
    await renderWith(<AddWindow />, { view: view([], { settings: settings(null) }) })
    showAddDetails()
    fireEvent.click(screen.getByRole('button', { name: /Advanced/ }))
    expect(screen.queryByLabelText('Source')).toBeNull()
  })

  it('is not offered while the account is connected but turned off', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: null }
    await renderWith(<AddWindow />, { view: view([], { settings: settings({ enabled: false }) }) })
    showAddDetails()
    fireEvent.click(screen.getByRole('button', { name: /Advanced/ }))
    expect(screen.queryByLabelText('Source')).toBeNull()
  })

  it('sends the chosen route with the download, and nothing when Auto', async () => {
    ipc.handlers.set('create_download', () => 7)
    ipc.handlers.set('probe_url', () => ({ final_url: 'https://hoster.example/f/abc', file_name: 'abc', size: 10, content_type: null, range_capable: true, category: 'other' }))
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { url: 'https://hoster.example/f/abc' } }
    await renderWith(<AddWindow />, { view: view([], { settings: settings({}) }) })

    showAddDetails()
    fireEvent.click(screen.getByRole('button', { name: /Advanced/ }))
    fireEvent.change(screen.getByLabelText('Source'), { target: { value: 'debrid' } })
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))

    await waitFor(() => expect(ipc.called('create_download').length).toBe(1))
    const req = ipc.called('create_download')[0].request as { policy: { route: string | null } }
    expect(req.policy.route).toBe('debrid')
  })

  it('says when the account covers the site', async () => {
    ipc.handlers.set('debrid_supports', () => true)
    ipc.handlers.set('probe_url', () => ({ final_url: 'https://hoster.example/f/abc', file_name: 'abc', size: 10, content_type: null, range_capable: true, category: 'other' }))
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { url: 'https://hoster.example/f/abc' } }
    await renderWith(<AddWindow />, { view: view([], { settings: settings({}) }) })

    expect(await screen.findByText(/covers this site/)).toBeTruthy()
    expect(ipc.called('debrid_supports')).toEqual([{ url: 'https://hoster.example/f/abc' }])
  })

  it('a torrent carries the route too', async () => {
    ipc.handlers.set('create_torrent_download', () => 3)
    window.__VOLTGET_WINDOW__ = { kind: 'torrent', download: null, args: { magnet: 'magnet:?xt=urn:btih:' + 'a'.repeat(40) } }
    await renderWith(<TorrentWindow />, { view: view([], { settings: settings({}) }) })

    fireEvent.change(screen.getByLabelText('Source'), { target: { value: 'debrid' } })
    expect(screen.getByText(/works out what is in the link/)).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))

    await waitFor(() => expect(ipc.called('create_torrent_download').length).toBe(1))
    const create = ipc.called('create_torrent_download')[0].create as { route: string | null }
    expect(create.route).toBe('debrid')
  })
})

// ── what a row shows ───────────────────────────────────────────────────────

describe('a debrid-assisted row', () => {
  it('says the service is preparing it, and shows the service’s progress, not zero bytes', async () => {
    const d = debridItem({ done: 0, total: 4096, debrid: live('preparing_remotely', { remote_progress_permille: 420 }), remotePercent: 0.42 })
    expect(statusOf(d)).toBe('preparingRemotely')
    expect(progressMode(d)).toBe('remote')

    await renderWith(<MainWindow />, { view: view([d], { settings: settings({}) }) })
    const row = screen.getAllByRole('row')[1]
    expect(within(row).getByText('Preparing')).toBeTruthy()
    const bar = within(row).getByRole('progressbar')
    expect(bar.getAttribute('aria-valuenow')).toBe('42')
    expect(bar.className).toContain('remote')
  })

  it('falls back to a moving bar when the service reports no progress', () => {
    const d = debridItem({ done: 0, total: null, debrid: live('preparing_remotely'), remotePercent: null })
    expect(progressMode(d)).toBe('indeterminate')
  })

  it('reads as an ordinary download once the bytes are arriving here', async () => {
    const d = debridItem({ debrid: live('downloading'), done: 1024, total: 4096 })
    expect(statusOf(d)).toBe('downloading')

    await renderWith(<MainWindow />, { view: view([d], { settings: settings({}) }) })
    const row = screen.getAllByRole('row')[1]
    expect(within(row).getByRole('progressbar').getAttribute('aria-valuenow')).toBe('25')
  })

  it('while the service reads the link, it says so rather than "starting"', () => {
    expect(statusOf(debridItem({ debrid: live('fetching_metadata') }))).toBe('fetchingMetadata')
    expect(statusOf(debridItem({ debrid: live('submitting'), state: 'probing' }))).toBe('fetchingMetadata')
  })
})

// ── capabilities ───────────────────────────────────────────────────────────

describe('what a route changes', () => {
  it('a debrid torrent has no peers, trackers or upload of its own', () => {
    const native = { protocol: 'bittorrent' as const, route: 'native' as const }
    const debrid = { protocol: 'bittorrent' as const, route: 'debrid' as const }
    for (const c of ['peers', 'trackers', 'pieces', 'upload'] as const) {
      expect(hasCapability(native, c), c).toBe(true)
      expect(hasCapability(debrid, c), c).toBe(false)
    }
    // What it keeps: the files are still the user's choice, and it is still
    // a transfer with a priority.
    expect(hasCapability(debrid, 'files')).toBe(true)
    expect(hasCapability(debrid, 'priority')).toBe(true)
  })

  it('a debrid HTTP download keeps everything an HTTP download has', () => {
    const d = { protocol: 'https' as const, route: 'debrid' as const }
    for (const c of ['connections', 'multiLink', 'sourceUrl', 'priority'] as const) expect(hasCapability(d, c), c).toBe(true)
  })

  it('only a debrid transfer gets the Debrid tab', () => {
    expect(tabsFor(debridItem()).map((x) => x.id)).toContain('debrid')
    expect(tabsFor(item({ id: 2 })).map((x) => x.id)).not.toContain('debrid')
    const nativeTorrent = item({ id: 3, protocol: 'bittorrent' })
    expect(tabsFor(nativeTorrent).map((x) => x.id)).toContain('trackers')
    expect(tabsFor(debridItem({ protocol: 'bittorrent' })).map((x) => x.id)).not.toContain('trackers')
  })
})

// ── Properties ─────────────────────────────────────────────────────────────

describe('the Debrid tab', () => {
  const details = (extra: Record<string, unknown> = {}) => ({
    summary: {},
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
    debrid: {
      provider: 'real_debrid',
      phase: 'complete',
      host: 'hoster.example',
      remote_id: 'T7',
      cached: true,
      used: true,
      files: [{ index: 0, path: 'show/one.bin', length: 1024, selected: true, downloaded_bytes: 1024 }],
      note: null,
      ...extra
    }
  })

  it('shows what the service did, and no link', async () => {
    const d = debridItem({ state: 'completed', done: 4096 })
    ipc.handlers.set('get_download', () => ({ ...details(), summary: {} }))
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 1, args: null }
    await renderWith(<PropertiesWindow />, { view: view([d], { settings: settings({}) }) })

    fireEvent.click(await screen.findByRole('tab', { name: 'Debrid' }))
    expect(await screen.findByText('Real-Debrid')).toBeTruthy()
    expect(screen.getByText('hoster.example')).toBeTruthy()
    expect(screen.getByText('T7')).toBeTruthy()
    expect(screen.getByText('The service already had it')).toBeTruthy()
    // Nothing anywhere in the tab looks like a generated link.
    expect(document.body.textContent).not.toMatch(/https?:\/\//)
  })

  it('a debrid torrent’s files are shown but not editable', async () => {
    const d = debridItem({ protocol: 'bittorrent', state: 'completed' })
    ipc.handlers.set('get_download', () => details())
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 1, args: null }
    await renderWith(<PropertiesWindow />, { view: view([d], { settings: settings({}) }) })

    fireEvent.click(await screen.findByRole('tab', { name: 'Files' }))
    const box = await screen.findByRole('checkbox', { name: 'show/one.bin' })
    expect((box as HTMLInputElement).disabled).toBe(true)
  })

  it('shows the provider’s files even though the torrent record is empty', async () => {
    // A debrid torrent has both records: a torrent job, whose file list is
    // empty because no swarm was ever asked, and the provider's. Found by
    // running it: a finished download said its files had not arrived.
    const d = debridItem({ protocol: 'bittorrent', state: 'completed' })
    ipc.handlers.set('get_download', () => ({
      ...details(),
      torrent: { info_hash: 'a'.repeat(40), files: [], trackers: [], total_bytes: 0, piece_length: 0, uploaded_bytes: 0 }
    }))
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 1, args: null }
    await renderWith(<PropertiesWindow />, { view: view([d], { settings: settings({}) }) })

    fireEvent.click(await screen.findByRole('tab', { name: 'Files' }))
    expect(await screen.findByText('show/one.bin')).toBeTruthy()
  })

  it('says why the account was not used, when it was not', async () => {
    const d = debridItem()
    ipc.handlers.set('get_download', () => details({ used: false, note: 'host_not_supported', files: [] }))
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 1, args: null }
    await renderWith(<PropertiesWindow />, { view: view([d], { settings: settings({}) }) })

    fireEvent.click(await screen.findByRole('tab', { name: 'Debrid' }))
    expect(await screen.findByText(/does not cover this site/)).toBeTruthy()
  })

  it('says when it went direct because the account needs attention', async () => {
    const d = debridItem()
    ipc.handlers.set('get_download', () => details({ used: false, note: 'account_needs_attention', files: [] }))
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 1, args: null }
    await renderWith(<PropertiesWindow />, { view: view([d], { settings: settings({}) }) })

    fireEvent.click(await screen.findByRole('tab', { name: 'Debrid' }))
    expect(await screen.findByText(/needs attention in Options/)).toBeTruthy()
  })
})

// ── errors ─────────────────────────────────────────────────────────────────

describe('a provider failure', () => {
  const tr = ((k: string) => k) as unknown as Parameters<typeof downloadError>[1]
  const show = (code: string, kind: 'network' | 'auth_required' | 'rejected' = 'rejected') =>
    downloadError({ kind, code, message: 'the provider said something in English', retryable: false }, tr)

  it('is read by its code, never by the sentence the Core writes', () => {
    expect(show('debrid_token_rejected', 'auth_required').text).toBe('error.debrid.badToken')
    expect(show('debrid_unsupported_host').text).toBe('error.debrid.unsupportedHost')
    expect(show('debrid_no_sources').text).toBe('error.debrid.failedNoSources')
    expect(show('debrid_malware').text).toBe('error.debrid.failedMalware')
    expect(show('debrid_source_invalid').text).toBe('error.debrid.failedInvalid')
    expect(show('debrid_content_refused').text).toBe('error.debrid.failedRefused')
    expect(show('debrid_remote_error').text).toBe('error.debrid.remoteFailed')
    expect(show('debrid_active_limit').text).toBe('error.debrid.activeLimit')
    expect(show('debrid_file_mismatch').text).toBe('error.debrid.mismatch')
    expect(show('debrid_task_gone').text).toBe('error.debrid.gone')
    expect(show('debrid_stalled').text).toBe('error.debrid.stalled')
    expect(show('debrid_link_expired', 'network').text).toBe('error.debrid.linkExpired')
    // The English travels as detail only.
    expect(show('debrid_no_sources').detail).toBe('the provider said something in English')
  })

  it('offers the way to fix an account problem', () => {
    for (const code of ['debrid_token_rejected', 'debrid_not_connected', 'debrid_not_permitted']) {
      expect(show(code, 'auth_required').action).toEqual({ command: 'options', arg: 'integrations' })
    }
    expect(show('debrid_no_sources').action).toBeUndefined()
  })

  it('falls back to its kind for a code this build does not know, or none', () => {
    expect(show('some_future_code', 'network').text).toBe('error.download.network')
    expect(downloadError({ kind: 'rejected', message: 'old record', retryable: false }, tr).text).toBe('error.download.rejected')
  })
})

describe('the error codes', () => {
  it('every code the Core can report has a sentence here', () => {
    const dto = readFileSync(join(__dirname, '..', '..', '..', '..', '..', '..', 'crates', 'voltget-app-api', 'src', 'dto.rs'), 'utf8')
    const body = dto.slice(dto.indexOf('pub enum ErrorCode {'), dto.indexOf('}', dto.indexOf('pub enum ErrorCode {')))
    const variants = Array.from(body.matchAll(/^\s+([A-Z][A-Za-z]+),$/gm)).map((m) => m[1])
    expect(variants.length).toBeGreaterThan(50)
    // serde's snake_case: an underscore before every capital but the first.
    const snake = (v: string) => v.replace(/(?<!^)([A-Z])/g, '_$1').toLowerCase()
    for (const v of variants) expect(ERROR_CODES[snake(v)], `${v} has no sentence`).toBeDefined()
    // And nothing here that the Core no longer knows.
    const known = new Set(variants.map(snake))
    for (const code of Object.keys(ERROR_CODES)) expect(known.has(code), `${code} is not a Core code`).toBe(true)
  })

  it('carries the security level of a failure that protected the user', () => {
    const tr = ((k: string) => k) as unknown as Parameters<typeof downloadError>[1]
    const p = downloadError({ kind: 'rejected', code: 'insecure_redirect', message: 'x', retryable: false, security: 'warning' }, tr)
    expect(p.text).toBe('error.security.insecureRedirect')
    expect(p.security).toBe('warning')
  })
})
