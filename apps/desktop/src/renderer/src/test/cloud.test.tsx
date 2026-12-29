// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Cloud Export in the window: the row menu sends a completed file to a
 * destination, Properties shows each export's own state in the user's
 * language, and the Cloud page (Options › Cloud) shows the services this
 * build ships and adds one through a guided flow without any secret coming
 * back or staying behind. A manual export never asks for the local copy to
 * be removed; only a rule can.
 */
import { describe, expect, it } from 'vitest'
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import { PropertiesWindow } from '../windows/PropertiesWindow'
import { CloudPanel } from '../windows/CloudPanel'
import { EMPTY_VIEW } from '../tauri/store'
import type { CloudProviderFacts, CloudProviderInfo, CloudSettings, CoreExportSummary, S3Preset } from '../tauri/cloud'
import { exportErrorKey } from '../model/cloud'
import { enabled } from '../model/commands'

const cloud: CloudSettings = {
  destinations: [
    { id: 4, label: 'Team Drive', target: { provider: 'google_drive', folder: 'VoltGet' }, conflict: 'keep_both' },
    { id: 5, label: 'Backups', target: { provider: 's3', endpoint: 'https://s3.example.com', region: 'us-east-1', bucket: 'b', prefix: '', path_style: true }, conflict: 'keep_both' }
  ],
  max_concurrent: 2,
  upload_limit_bps: null
}
const withCloud = (c: CloudSettings | null) => ({ settings: { ...EMPTY_VIEW.settings, cloud: c } })

const exp = (p: Partial<CoreExportSummary> & { seq: number }): CoreExportSummary => ({
  destination: 4,
  label: 'Team Drive',
  provider: 'google_drive',
  state: 'waiting',
  committed: 0,
  total: 1000,
  delete_local: false,
  local_removed: false,
  ...p
})

const library = [
  item({ id: 1, name: 'running.iso', state: 'downloading' }),
  item({ id: 3, name: 'done.pdf', state: 'completed', done: 1000 })
]

const row = (name: string): HTMLElement => within(screen.getByRole('grid')).getByText(name).closest('[role="row"]') as HTMLElement

describe('Cloud Export', () => {
  it('the Inspector says where the latest export went and how it stands, and follows it (GUI-099)', async () => {
    const done = library[1]
    const r = await renderWith(<MainWindow />, { view: view([{ ...done, exports: [exp({ seq: 1, state: 'completed' }), exp({ seq: 2, destination: 5, label: 'Backups', state: 'uploading' })] }], withCloud(cloud)) })
    await screen.findByText('done.pdf')
    fireEvent.mouseDown(row('done.pdf'), { button: 0 })
    const region = await screen.findByRole('region', { name: 'Selected download' })
    await waitFor(() => expect(region.textContent).toContain('Backups: Uploading'))
    expect(region.textContent).not.toContain('Team Drive')
    // The export ends: the line follows the Core's summary.
    act(() => r.store.set({ ...view([{ ...done, exports: [exp({ seq: 1, state: 'completed' }), exp({ seq: 2, destination: 5, label: 'Backups', state: 'failed' })] }], withCloud(cloud)), structure: 99 }))
    await waitFor(() => expect(region.textContent).toContain('Backups: Failed'))
  })

  it('Downloads › Export to Cloud › a destination sends the selected file, from the menu bar (GUI-098)', async () => {
    ipc.handlers.set('export_download', () => 1)
    await renderWith(<MainWindow />, { view: view(library, withCloud(cloud)) })
    await screen.findByText('done.pdf')
    // Three clicks: the row, the menu, the place (the submenu opens on hover).
    fireEvent.mouseDown(row('done.pdf'), { button: 0 })
    fireEvent.mouseDown(screen.getByRole('menuitem', { name: 'Downloads' }))
    fireEvent.mouseEnter(await screen.findByRole('menuitem', { name: 'Export to Cloud' }))
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Backups' }))
    await waitFor(() => expect(ipc.called('export_download')).toEqual([{ id: 3, destination: 5, deleteLocal: false }]))
  })

  it('before any place is set up, the Downloads menu leads to the Cloud page (GUI-098)', async () => {
    await renderWith(<MainWindow />, { view: view(library, withCloud(null)) })
    await screen.findByText('done.pdf')
    fireEvent.mouseDown(screen.getByRole('menuitem', { name: 'Downloads' }))
    expect(screen.queryByRole('menuitem', { name: 'Export to Cloud' })).toBeNull()
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Cloud Settings…' }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'options' } }))
  })

  it('Export to Cloud sends a completed download to the chosen destination, never removing the local copy', async () => {
    ipc.handlers.set('export_download', () => 1)
    await renderWith(<MainWindow />, { view: view(library, withCloud(cloud)) })
    await screen.findByText('done.pdf')
    fireEvent.mouseDown(row('done.pdf'), { button: 0 })
    fireEvent.contextMenu(row('done.pdf'))
    fireEvent.mouseEnter(await screen.findByRole('menuitem', { name: 'Export to Cloud' }))
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Backups' }))
    await waitFor(() => expect(ipc.called('export_download')).toEqual([{ id: 3, destination: 5, deleteLocal: false }]))
    expect(await screen.findByText('Export started')).toBeTruthy()
  })

  it('an export waiting for a sign-in: Sign in again opens the Cloud page on its destination, Cancel stops only it (GUI-102)', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 3, args: null }
    ipc.handlers.set('get_download', () => null)
    const exports = [exp({ seq: 1, state: 'auth_required' }), exp({ seq: 2, destination: 5, label: 'Backups', provider: 's3', state: 'uploading', committed: 500 })]
    await renderWith(<PropertiesWindow />, { view: view([{ ...library[1], exports }], withCloud(cloud)) })
    const section = await screen.findByRole('region', { name: 'Exports' })
    const [waiting, other] = Array.from(section.querySelectorAll<HTMLElement>('.export-row'))
    expect(waiting.textContent).toContain('Sign in again')

    fireEvent.click(within(waiting).getByRole('button', { name: 'Sign in again: Team Drive' }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'options', args: { focus: 'cloud', destination: 4 } } }))
    fireEvent.click(within(waiting).getByRole('button', { name: 'Cancel: Team Drive' }))
    await waitFor(() => expect(ipc.called('cancel_export')).toEqual([{ id: 3, seq: 1 }]))

    // The other export is not held up by the one waiting: still uploading, its own Cancel, nothing sent for it.
    expect(other.textContent).toContain('Uploading')
    expect(other.textContent).toContain('50')
    expect(within(other).getByRole('button', { name: 'Cancel: Backups' })).toBeTruthy()
    expect(within(other).queryByRole('button', { name: /Sign in again/ })).toBeNull()
    expect(ipc.called('retry_export')).toEqual([])
    delete window.__VOLTGET_WINDOW__
  })

  it('an export waiting for a sign-in does not block another export of the same file (GUI-102)', async () => {
    ipc.handlers.set('export_download', () => 2)
    await renderWith(<MainWindow />, { view: view([library[0], { ...library[1], exports: [exp({ seq: 1, state: 'auth_required' })] }], withCloud(cloud)) })
    await screen.findByText('done.pdf')
    fireEvent.mouseDown(row('done.pdf'), { button: 0 })
    fireEvent.contextMenu(row('done.pdf'))
    fireEvent.mouseEnter(await screen.findByRole('menuitem', { name: 'Export to Cloud' }))
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Backups' }))
    await waitFor(() => expect(ipc.called('export_download')).toEqual([{ id: 3, destination: 5, deleteLocal: false }]))
  })

  it('a refused export says why and nothing else — no "Export started" (GUI-103)', async () => {
    ipc.handlers.set('export_download', () => {
      // The Core's own refusal (cloud.rs, add_export).
      throw { kind: 'invalid_request', message: 'a torrent of several files is a folder; Cloud Export sends single files' }
    })
    await renderWith(<MainWindow />, { view: view(library, withCloud(cloud)) })
    await screen.findByText('done.pdf')
    fireEvent.mouseDown(row('done.pdf'), { button: 0 })
    fireEvent.contextMenu(row('done.pdf'))
    fireEvent.mouseEnter(await screen.findByRole('menuitem', { name: 'Export to Cloud' }))
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Backups' }))
    await waitFor(() => expect(ipc.called('export_download')).toHaveLength(1))
    // The refusal is said, in the Core's words (GUI-103).
    expect(await screen.findByText(/several files is a folder/)).toBeTruthy()
    await new Promise((r) => setTimeout(r, 30))
    expect(screen.queryByText('Export started')).toBeNull()
  })

  it('is not offered for an unfinished download, nor when there is nowhere to send it', async () => {
    expect(enabled('exportTo', [library[0]], library)).toBe(false)
    expect(enabled('exportTo', [library[1]], library)).toBe(true)
    const r = await renderWith(<MainWindow />, { view: view(library, withCloud(cloud)) })
    await screen.findByText('running.iso')
    fireEvent.mouseDown(row('running.iso'), { button: 0 })
    fireEvent.contextMenu(row('running.iso'))
    await screen.findAllByRole('menuitem')
    expect(screen.queryByRole('menuitem', { name: 'Export to Cloud' })).toBeNull()
    r.unmount()

    await renderWith(<MainWindow />, { view: view(library, withCloud(null)) })
    await screen.findByText('done.pdf')
    fireEvent.mouseDown(row('done.pdf'), { button: 0 })
    fireEvent.contextMenu(row('done.pdf'))
    await screen.findAllByRole('menuitem')
    expect(screen.queryByRole('menuitem', { name: 'Export to Cloud' })).toBeNull()
  })

  it('Properties shows each export by itself: verified, failed with Retry, running with Cancel', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 3, args: null }
    ipc.handlers.set('get_download', () => null)
    const exports = [
      exp({ seq: 1, state: 'completed', committed: 1000, checked_by: 'sha256', local_removed: true }),
      exp({ seq: 2, destination: 5, label: 'Backups', provider: 's3', state: 'failed', error: { code: 'temporary', message: 'The connection was reset' } }),
      exp({ seq: 3, state: 'uploading', committed: 250 }),
      exp({ seq: 4, destination: 6, label: 'Channel', provider: 'telegram', state: 'completed', committed: 1000, delete_local: true, local_kept: 'size_only' })
    ]
    await renderWith(<PropertiesWindow />, { view: view([{ ...library[1], exports }], withCloud(cloud)) })
    const section = await screen.findByRole('region', { name: 'Exports' })
    const rows = section.querySelectorAll('.export-row')
    expect(rows).toHaveLength(4)
    expect(rows[0].textContent).toContain('Exported')
    expect(rows[0].textContent).toContain('verified at the destination')
    expect(rows[0].textContent).toContain('local copy removed')
    expect(rows[2].textContent).toContain('25')
    // Done, but only its size was confirmed: the user's copy stayed, and says why.
    expect(rows[3].textContent).toContain('local copy kept: the service confirms only the size')
    expect(rows[3].textContent).not.toContain('verified at the destination')

    // Each button names its destination (GUI-109).
    fireEvent.click(within(rows[1] as HTMLElement).getByRole('button', { name: 'Retry: Backups' }))
    await waitFor(() => expect(ipc.called('retry_export')).toEqual([{ id: 3, seq: 2 }]))
    fireEvent.click(within(rows[2] as HTMLElement).getByRole('button', { name: 'Cancel: Team Drive' }))
    await waitFor(() => expect(ipc.called('cancel_export')).toEqual([{ id: 3, seq: 3 }]))
    expect(within(rows[0] as HTMLElement).queryByRole('button')).toBeNull()
    delete window.__VOLTGET_WINDOW__
  })

  it('a failed export says what happened in the user’s language; the provider’s words are only a hover away', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 3, args: null }
    ipc.handlers.set('get_download', () => null)
    const exports = [
      exp({ seq: 1, state: 'failed', error: { code: 'temporary', message: 'The connection was reset' } }),
      exp({ seq: 2, state: 'quota_exceeded', error: { code: 'quota_exceeded', message: 'storageQuotaExceeded: 403' } }),
      // A code this build does not know reads as the generic refusal.
      exp({ seq: 3, state: 'failed', error: { code: 'something_new', message: 'HTTP 418 teapot' } })
    ]
    await renderWith(<PropertiesWindow />, { view: view([{ ...library[1], exports }], withCloud(cloud)) })
    const section = await screen.findByRole('region', { name: 'Exports' })
    const rows = [...section.querySelectorAll('.export-row')] as HTMLElement[]
    const said = [
      ["The service couldn't be reached. VoltGet will try again.", 'The connection was reset'],
      ['Your cloud storage is full. Free up space, then try again.', 'storageQuotaExceeded: 403'],
      ['The cloud service rejected the upload.', 'HTTP 418 teapot']
    ]
    said.forEach(([text, raw], i) => {
      const words = within(rows[i]).getByText(text)
      expect(words.getAttribute('title')).toBe(raw)
      expect(rows[i].textContent).not.toContain(raw)
    })
    expect(exportErrorKey('something_new')).toBe('cloud.error.permanent')
    expect(exportErrorKey('mismatch')).toBe('cloud.error.mismatch')
    delete window.__VOLTGET_WINDOW__
  })
})

const facts = (p: Partial<CloudProviderFacts> = {}): CloudProviderFacts => ({ class: 'storage', resumable: true, verification: 'content', conflict_fail: true, shipped: true, ...p })
const presets: S3Preset[] = [
  { id: 'aws', name: 'Amazon Web Services', endpoint: 'https://s3.{region}.amazonaws.com', region: 'us-east-1', path_style: false, needs_account: false },
  { id: 'r2', name: 'Cloudflare R2', endpoint: 'https://{account}.r2.cloudflarestorage.com', region: 'auto', path_style: false, needs_account: true },
  { id: 'custom', name: 'Custom', endpoint: '', region: 'us-east-1', path_style: true, needs_account: false }
]
const providers: CloudProviderInfo[] = [
  { provider: 'google_drive', sign_in: 'device', facts: facts({ verification: 'content_when_reported' }) },
  { provider: 'one_drive', sign_in: 'unavailable', facts: facts() },
  { provider: 's3', sign_in: 'keys', facts: facts(), presets },
  { provider: 'telegram', sign_in: 'bot_token', facts: facts({ class: 'chat_delivery', resumable: false, verification: 'size_only', conflict_fail: false, max_file_bytes: 50_000_000 }) },
  { provider: 'mega', sign_in: 'unavailable', facts: facts({ shipped: false }) }
]

const flow = (): HTMLElement => document.querySelector('.cloud-flow') as HTMLElement
const input = (label: string): HTMLInputElement => within(flow()).getByLabelText(label) as HTMLInputElement
const SECRET_FIELDS = ['Access key ID', 'Secret access key', 'Session token (temporary keys only)']

/** Opens the guided flow and goes to S3's sign-in step with the AWS preset. */
async function toS3SignIn(): Promise<void> {
  fireEvent.click(await screen.findByRole('button', { name: 'Add a service' }))
  expect(within(flow()).getByText('Step 1 of 3')).toBeTruthy()
  fireEvent.click(within(flow()).getByRole('button', { name: 'S3-compatible storage' }))
  expect(within(flow()).getByText('Step 2 of 3')).toBeTruthy()
  expect((input('Service') as unknown as HTMLSelectElement).value).toBe('aws')
  fireEvent.change(input('Bucket'), { target: { value: 'media' } })
  fireEvent.click(within(flow()).getByRole('button', { name: 'Next' }))
  // Next asks the Core about the fields first (GUI-105).
  expect(await within(flow()).findByText('Step 3 of 3')).toBeTruthy()
}

const typeKeys = (): void => {
  fireEvent.change(input('Access key ID'), { target: { value: 'AKIDEXAMPLE' } })
  fireEvent.change(input('Secret access key'), { target: { value: 'not-a-real-secret' } })
  fireEvent.change(input('Session token (temporary keys only)'), { target: { value: 'not-a-real-session-token' } })
}

describe('the Cloud page', () => {
  it('first run: explains itself, shows only the services this build ships, and how Cloud Export works', async () => {
    ipc.handlers.set('cloud_providers', () => providers)
    await renderWith(<CloudPanel />, { view: view([], withCloud(null)) })
    expect(await screen.findByRole('heading', { name: 'Connect a service to get started' })).toBeTruthy()
    const cards = await screen.findAllByRole('listitem', { name: /Google Drive|OneDrive|S3-compatible storage|Telegram|MEGA/ })
    expect(cards.map((c) => c.querySelector('strong')?.textContent)).toEqual(['Google Drive', 'OneDrive', 'S3-compatible storage', 'Telegram'])
    expect(screen.queryByText('MEGA')).toBeNull()
    // Telegram is said to be a delivery, not storage, with its limit.
    const telegram = screen.getByRole('listitem', { name: 'Telegram' })
    expect(telegram.textContent).toContain('Chat delivery, not storage')
    expect(telegram.textContent).toContain('Checked by size only')
    // A service this build cannot sign in to says so and offers no button.
    const oneDrive = screen.getByRole('listitem', { name: 'OneDrive' })
    // Not offered here, said as such (GUI-107) — not as a passing outage.
    expect(oneDrive.textContent).toContain('Not offered in this version')
    expect(within(oneDrive).queryByRole('button')).toBeNull()
    const how = screen.getByText('How Cloud Export works').closest('details') as HTMLElement
    expect(how.textContent).toContain('Your local copy stays where it is, unless a Rule you set up removes it')
    expect(how.textContent).toContain('never changes the download')
    // The guided flow offers only what can be connected here.
    fireEvent.click(screen.getByRole('button', { name: 'Add a service' }))
    expect(within(flow()).getAllByRole('button').map((b) => b.textContent)).toEqual(['Google Drive', 'S3-compatible storage', 'Telegram', 'Cancel'])
  })

  it('cards say each state in words, not colour alone', async () => {
    ipc.handlers.set('cloud_providers', () => providers)
    const places: CloudSettings = {
      ...cloud,
      destinations: [cloud.destinations![0], { ...cloud.destinations![1], attention: 'sign_in_again' }]
    }
    // The Core's status for Team Drive: reachable now, not checked again yet.
    ipc.handlers.set('cloud_connections', () => [{ destination: 4, state: 'offline', error: { code: 'temporary', message: 'timed out' } }])
    await renderWith(<CloudPanel />, { view: view([], withCloud(places)) })
    const card = async (name: string): Promise<HTMLElement> => await screen.findByRole('listitem', { name })
    await waitFor(async () => expect((await card('Google Drive')).querySelector('.cloud-status')?.textContent).toBe('Offline'))
    expect((await card('S3-compatible storage')).querySelector('.cloud-status')?.textContent).toBe('Sign-in required')
    expect((await card('Telegram')).querySelector('.cloud-status')).toBeNull()
    expect(within(await card('Telegram')).getByRole('button', { name: 'Connect' })).toBeTruthy()
    for (const chip of document.querySelectorAll('.cloud-status')) expect(chip.querySelector('svg')).toBeTruthy()
    // No onboarding once something is connected; the places are listed.
    expect(screen.queryByText('Connect a service to get started')).toBeNull()
    expect(screen.getByText('Team Drive')).toBeTruthy()
    expect(screen.getByRole('button', { name: 'Enter new keys' })).toBeTruthy()
  })

  it('opened for one destination, the page brings it into view with the keyboard on its sign-in (GUI-102)', async () => {
    ipc.handlers.set('cloud_providers', () => providers)
    window.__VOLTGET_WINDOW__ = { kind: 'options', download: null, args: { focus: 'cloud', destination: 4 } }
    const places: CloudSettings = { ...cloud, destinations: [{ ...cloud.destinations![0], attention: 'sign_in_again' }, cloud.destinations![1]] }
    await renderWith(<CloudPanel />, { view: view([], withCloud(places)) })
    const sign = await screen.findByRole('button', { name: 'Sign in again' })
    expect(sign.closest('.cloud-row')?.getAttribute('aria-label')).toBe('Team Drive')
    await waitFor(() => expect(document.activeElement).toBe(sign))
    delete window.__VOLTGET_WINDOW__
  })

  it('the guided flow adds S3 with a preset; every key field is hidden, never remembered, and forgotten when the connect fails', async () => {
    ipc.handlers.set('cloud_providers', () => providers)
    let refuse = true
    ipc.handlers.set('cloud_add_destination', () => {
      if (refuse) throw new Error('The keys were refused')
      return 6
    })
    await renderWith(<CloudPanel />, { view: view([], withCloud(null)) })
    await toS3SignIn()
    // Each step takes the focus, so it is announced.
    expect(document.activeElement).toBe(within(flow()).getByRole('heading', { name: 'Sign in' }))
    expect(flow().textContent).toContain('Your sign-in details are stored securely on this Windows account')

    for (const label of SECRET_FIELDS) expect(input(label).getAttribute('autocomplete')).toBe('off')
    expect(input('Secret access key').type).toBe('password')
    expect(input('Session token (temporary keys only)').type).toBe('password')

    typeKeys()
    fireEvent.click(within(flow()).getByRole('button', { name: 'Connect' }))
    await waitFor(() => expect(ipc.called('cloud_add_destination')).toHaveLength(1))
    // Refused (GUI-095): the reason is said under the fields, in full, and
    // only what is secret is cleared — the key ID (an identifier, not a
    // secret) and the bucket stay, so trying again is one paste.
    const refused = await within(flow()).findByRole('alert')
    expect(refused.textContent).toContain('The keys were refused')
    expect(input('Secret access key').getAttribute('aria-describedby')).toBe(refused.id)
    await waitFor(() => expect(input('Secret access key').value).toBe(''))
    expect(input('Session token (temporary keys only)').value).toBe('')
    expect(input('Access key ID').value).toBe('AKIDEXAMPLE')

    refuse = false
    typeKeys()
    fireEvent.click(within(flow()).getByRole('button', { name: 'Connect' }))
    await waitFor(() => expect(ipc.called('cloud_add_destination')).toHaveLength(2))
    const call = ipc.called('cloud_add_destination')[1] as { input: { label: string; target: unknown }; secret: unknown; id: unknown }
    expect(call.input.target).toEqual({ provider: 's3', endpoint: 'https://s3.us-east-1.amazonaws.com', region: 'us-east-1', bucket: 'media', prefix: 'VoltGet/', path_style: false })
    expect(call.secret).toEqual({ kind: 's3_keys', access_key_id: 'AKIDEXAMPLE', secret_access_key: 'not-a-real-secret', session_token: 'not-a-real-session-token' })
    expect(call.id).toBeNull()
    expect(await within(flow()).findByRole('heading', { name: 'S3-compatible storage is connected' })).toBeTruthy()
    for (const label of SECRET_FIELDS) expect(within(flow()).queryByLabelText(label)).toBeNull()
    // Nothing secret was put in the browser's storage.
    expect(JSON.stringify({ ...localStorage })).not.toContain('not-a-real')
    expect(JSON.stringify({ ...sessionStorage })).not.toContain('not-a-real')
  })

  it('closing the flow, or going back, forgets every key that was typed', async () => {
    ipc.handlers.set('cloud_providers', () => providers)
    await renderWith(<CloudPanel />, { view: view([], withCloud(null)) })
    await toS3SignIn()
    typeKeys()
    fireEvent.click(within(flow()).getByRole('button', { name: 'Back' }))
    fireEvent.click(within(flow()).getByRole('button', { name: 'Next' }))
    await within(flow()).findByText('Step 3 of 3')
    expectKeysEmpty()

    typeKeys()
    fireEvent.click(within(flow()).getByRole('button', { name: 'Cancel' }))
    expect(flow()).toBeNull()
    for (const label of SECRET_FIELDS) expect(screen.queryByLabelText(label)).toBeNull()
    await toS3SignIn()
    expectKeysEmpty()
  })

  it('Telegram takes a hidden bot token, forgets it when refused, and offers no "Don’t upload" it cannot honour', async () => {
    ipc.handlers.set('cloud_providers', () => providers)
    ipc.handlers.set('cloud_add_destination', () => {
      throw new Error('Unauthorized')
    })
    await renderWith(<CloudPanel />, { view: view([], withCloud(null)) })
    fireEvent.click(await screen.findByRole('button', { name: 'Add a service' }))
    fireEvent.click(within(flow()).getByRole('button', { name: 'Telegram' }))
    expect(within(flow()).queryByLabelText('If a file with the same name is already there')).toBeNull()
    fireEvent.change(input('Chat'), { target: { value: '-100123' } })
    fireEvent.click(within(flow()).getByRole('button', { name: 'Next' }))
    const token = (await within(flow()).findByLabelText('Bot token')) as HTMLInputElement
    expect(token.type).toBe('password')
    expect(token.getAttribute('autocomplete')).toBe('off')
    fireEvent.change(token, { target: { value: 'not-a-real-bot-token' } })
    fireEvent.click(within(flow()).getByRole('button', { name: 'Connect' }))
    await waitFor(() => expect(ipc.called('cloud_add_destination')).toHaveLength(1))
    await waitFor(() => expect(input('Bot token').value).toBe(''))
  })

  it('reads in Arabic with no untranslated key left, the guided flow included', async () => {
    ipc.handlers.set('cloud_providers', () => providers)
    await renderWith(<CloudPanel />, { view: view([], withCloud(null)), locale: 'ar' })
    await screen.findAllByRole('listitem')
    fireEvent.click(document.querySelector('.cloud-onboard .btn-primary') as HTMLElement)
    fireEvent.click(within(flow()).getAllByRole('button')[1])
    expect(document.body.textContent).not.toMatch(/cloud\.[a-z]/)
    expect(document.body.textContent).not.toContain('How Cloud Export works')
  })

  it('S3 offers "Don’t upload" where the service can honour it', async () => {
    ipc.handlers.set('cloud_providers', () => providers)
    await renderWith(<CloudPanel />, { view: view([], withCloud(null)) })
    fireEvent.click(await screen.findByRole('button', { name: 'Add a service' }))
    fireEvent.click(within(flow()).getByRole('button', { name: 'S3-compatible storage' }))
    expect(within(flow()).getByLabelText('If a file with the same name is already there')).toBeTruthy()
  })
})

function expectKeysEmpty(): void {
  for (const label of SECRET_FIELDS) expect(input(label).value, label).toBe('')
}
