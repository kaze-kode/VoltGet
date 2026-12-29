// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Cloud Connection Intelligence in the window: "Connected ✓" only on the
 * Core's word (never because something is saved), Test Connection for a
 * saved place and for a form before it is saved (the password not sent
 * twice), the states said in words and an icon, the 2FA / app password help,
 * Nextcloud's browser sign-in, MediaFire's one-time password, the export
 * menu's recovery path for a place that needs a sign-in, and the new strings
 * in every locale.
 */
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { describe, expect, it } from 'vitest'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { CloudPanel } from '../windows/CloudPanel'
import { MainWindow } from '../main/MainWindow'
import { EMPTY_VIEW } from '../tauri/store'
import { EV_CLOUD_CONNECTION, type CloudConnection, type CloudProviderFacts, type CloudProviderInfo, type CloudSettings } from '../tauri/cloud'
import { SUPPORTED_LOCALES as LOCALES } from '../i18n'

const facts = (p: Partial<CloudProviderFacts> = {}): CloudProviderFacts => ({ class: 'storage', resumable: true, verification: 'content', conflict_fail: true, shipped: true, ...p })
const providers: CloudProviderInfo[] = [
  { provider: 'google_drive', sign_in: 'device', facts: facts({ verification: 'content_when_reported' }) },
  { provider: 'nextcloud', sign_in: 'server_login', facts: facts({ verification: 'size_only', on_remove: 'revoked' }) },
  { provider: 'mediafire', sign_in: 'email_password', facts: facts({ verification: 'content_when_reported' }) },
  { provider: 'box', sign_in: 'paste_code', facts: facts({ verification: 'content_when_reported' }) },
  { provider: 'webdav', sign_in: 'user_password', facts: facts({ resumable: false, verification: 'size_only', on_remove: 'revoke_app_password' }) },
  { provider: 'pcloud', sign_in: 'unavailable', facts: facts({ resumable: false }) }
]
const places: CloudSettings = {
  destinations: [
    { id: 4, label: 'Team Drive', target: { provider: 'google_drive', folder: 'VoltGet' }, conflict: 'keep_both', account: 'me@example.com' },
    { id: 7, label: 'NAS', target: { provider: 'webdav', endpoint: 'https://nas.example/dav', folder: 'VoltGet', private_network: false }, conflict: 'keep_both', verified_unix: 1_700_000_000 }
  ],
  max_concurrent: 2,
  upload_limit_bps: null
}
const withCloud = (c: CloudSettings | null) => ({ settings: { ...EMPTY_VIEW.settings, cloud: c } })
const conn = (p: Partial<CloudConnection> & { destination: number }): CloudConnection => ({ state: 'connected', ...p })
const flow = (): HTMLElement => document.querySelector('.cloud-flow') as HTMLElement
const card = async (name: string): Promise<HTMLElement> => await screen.findByRole('listitem', { name })
const placeRow = (name: string): HTMLElement => document.querySelector(`.cloud-row[aria-label="${name}"]`) as HTMLElement

describe('connected means the Core verified it', () => {
  it('a full account: the row warns, and after an accepted export it says Connected and the warning goes (GUI-101)', async () => {
    ipc.handlers.set('cloud_providers', () => providers)
    ipc.handlers.set('cloud_connections', () => [conn({ destination: 4, state: 'failed', error: { code: 'quota_exceeded', message: 'full' } })])
    const [drive, nas] = places.destinations ?? []
    const full: CloudSettings = { ...places, destinations: [{ ...drive, attention: 'storage_full' }, nas] }
    const r = await renderWith(<CloudPanel />, { view: view([], withCloud(full)) })
    await waitFor(() => expect(placeRow('Team Drive').textContent).toContain("The account's storage is full"))
    // The Core accepted an export: it clears the attention and says Connected.
    await waitFor(() => expect(ipc.listeners.get(EV_CLOUD_CONNECTION)?.size ?? 0).toBeGreaterThan(0))
    act(() => r.store.set({ ...view([], withCloud(places)), structure: 77 }))
    act(() => ipc.emit(EV_CLOUD_CONNECTION, conn({ destination: 4, state: 'connected', account: 'me@example.com' })))
    await waitFor(() => expect(placeRow('Team Drive').querySelector('.cloud-status')?.textContent).toBe('Connected'))
    expect(placeRow('Team Drive').textContent).not.toContain("The account's storage is full")
  })

  it('a saved place is "Not checked yet" until the Core says otherwise; then the card says Connected ✓ in words and an icon', async () => {
    ipc.handlers.set('cloud_providers', () => providers)
    ipc.handlers.set('cloud_connections', () => [])
    await renderWith(<CloudPanel />, { view: view([], withCloud(places)) })
    // Opening the page asks the Core to check what is unverified.
    await waitFor(() => expect(ipc.called('cloud_refresh_connections')).toHaveLength(1))
    const drive = await card('Google Drive')
    expect(drive.querySelector('.cloud-status')?.textContent).toBe('Not checked yet')
    expect(placeRow('NAS').textContent).toContain('Previously connected')
    await waitFor(() => expect(ipc.listeners.get(EV_CLOUD_CONNECTION)?.size ?? 0).toBeGreaterThan(0))
    act(() => ipc.emit(EV_CLOUD_CONNECTION, { event: 'cloud_connection', ...conn({ destination: 4, access: { kind: 'writable' }, account: 'me@example.com', checked_unix: 1_700_000_100 }) }))
    const chip = (await card('Google Drive')).querySelector('.cloud-status.connected') as HTMLElement
    expect(chip.textContent).toBe('Connected')
    expect(chip.querySelector('svg')).toBeTruthy()
    expect(placeRow('Team Drive').textContent).toContain('Export permission verified')
    // A service with nothing saved offers Connect; one this build cannot connect says so.
    expect(within(await card('MediaFire')).getByRole('button', { name: 'Connect' })).toBeTruthy()
    expect((await card('pCloud')).textContent).toContain('Not offered in this version')
  })

  it('each state is said with what to do: sign in again, offline kept, limited with its reason', async () => {
    ipc.handlers.set('cloud_providers', () => providers)
    ipc.handlers.set('cloud_connections', () => [
      conn({ destination: 4, state: 'auth_required', error: { code: 'auth_required', message: 'the account needs to be connected again' } }),
      conn({ destination: 7, state: 'offline', error: { code: 'temporary', message: 'timed out' }, account: 'ana' })
    ])
    await renderWith(<CloudPanel />, { view: view([], withCloud(places)) })
    await waitFor(() => expect(placeRow('Team Drive').querySelector('.cloud-status')?.textContent).toBe('Sign-in required'))
    expect(within(placeRow('Team Drive')).getByRole('button', { name: 'Sign in again' })).toBeTruthy()
    expect(placeRow('NAS').textContent).toContain('Unable to reach the server. Your saved connection has been preserved.')
    expect(placeRow('NAS').querySelector('.cloud-status')?.textContent).toBe('Offline')
    act(() => ipc.emit(EV_CLOUD_CONNECTION, conn({ destination: 7, state: 'limited', access: { kind: 'unavailable', reason: 'this account may only read the folder' } })))
    await waitFor(() => expect(placeRow('NAS').textContent).toContain('this account may only read the folder'))
    expect(placeRow('NAS').querySelector('.cloud-status')?.textContent).toBe('Limited access')
    for (const chip of document.querySelectorAll('.cloud-status')) expect(chip.querySelector('svg')).toBeTruthy()
  })

  it('Test Connection checks a saved place, shows Testing with Cancel, and never toasts an outage', async () => {
    ipc.handlers.set('cloud_providers', () => providers)
    ipc.handlers.set('cloud_connections', () => [])
    ipc.handlers.set('cloud_test_destination', () => conn({ destination: 7, state: 'connected', access: { kind: 'exists' } }))
    await renderWith(<CloudPanel />, { view: view([], withCloud(places)) })
    await screen.findByText('NAS')
    fireEvent.click(within(placeRow('NAS')).getByRole('button', { name: 'Test Connection: NAS' }))
    await waitFor(() => expect(ipc.called('cloud_test_destination')).toEqual([{ id: 7 }]))
    await waitFor(() => expect(placeRow('NAS').textContent).toContain('Connection verified · export permission not yet verified'))
    // While the Core tests, the row says so and offers Cancel.
    await waitFor(() => expect(ipc.listeners.get(EV_CLOUD_CONNECTION)?.size ?? 0).toBeGreaterThan(0))
    act(() => ipc.emit(EV_CLOUD_CONNECTION, conn({ destination: 7, state: 'testing' })))
    fireEvent.click(within(placeRow('NAS')).getByRole('button', { name: 'Cancel: Test Connection' }))
    await waitFor(() => expect(ipc.called('cloud_cancel_test')).toEqual([{ id: 7 }]))
    expect(document.querySelector('.toast')).toBeNull()
  })
})

describe('the new services’ forms', () => {
  async function choose(name: string): Promise<void> {
    fireEvent.click(await screen.findByRole('button', { name: 'Add a service' }))
    fireEvent.click(within(flow()).getByRole('button', { name }))
  }

  it('WebDAV: address, folder, own-server consent; a test before saving, then saved from the test', async () => {
    ipc.handlers.set('cloud_providers', () => providers)
    ipc.handlers.set('cloud_connections', () => [])
    let password = ''
    ipc.handlers.set('cloud_test_connection', (a) => {
      password = ((a.secret as { password: string }).password)
      return password === 'right'
        ? { handle: 41, connection: conn({ destination: 0, state: 'connected', account: 'ana', access: { kind: 'will_be_created' } }) }
        : { connection: conn({ destination: 0, state: 'auth_required', error: { code: 'auth_required', message: '401' } }) }
    })
    ipc.handlers.set('cloud_add_destination', () => 9)
    await renderWith(<CloudPanel />, { view: view([], withCloud(null)) })
    await choose('WebDAV')
    const addr = within(flow()).getByLabelText('WebDAV address') as HTMLInputElement
    fireEvent.change(addr, { target: { value: 'https://nas.example/dav' } })
    const consent = within(flow()).getByRole('checkbox', { name: /This is my own server on my network/ }) as HTMLInputElement
    expect(consent.checked).toBe(false)
    fireEvent.click(within(flow()).getByRole('button', { name: 'Next' }))
    await within(flow()).findByText('Step 3 of 3')
    fireEvent.change(within(flow()).getByLabelText('User name'), { target: { value: 'ana' } })
    fireEvent.change(within(flow()).getByLabelText('Password or app password'), { target: { value: 'wrong' } })
    // The 2FA help is one click away.
    expect(within(flow()).getByText('My account uses 2FA')).toBeTruthy()
    fireEvent.click(within(flow()).getByRole('button', { name: 'Test Connection' }))
    expect(await within(flow()).findByText('The server did not accept the sign-in. Accounts that use two-factor authentication need an app password.')).toBeTruthy()
    fireEvent.change(within(flow()).getByLabelText('Password or app password'), { target: { value: 'right' } })
    fireEvent.click(within(flow()).getByRole('button', { name: 'Test Connection' }))
    expect(await within(flow()).findByText('Connection successful. Your account is verified.')).toBeTruthy()
    expect(within(flow()).getByText('The folder will be created by the first export')).toBeTruthy()
    fireEvent.click(within(flow()).getByRole('button', { name: 'Connect' }))
    await waitFor(() => expect(ipc.called('cloud_add_destination')).toHaveLength(1))
    const sent = ipc.called('cloud_add_destination')[0]
    expect(sent.secret).toEqual({ kind: 'tested', handle: 41 })
    expect(JSON.stringify(sent)).not.toContain('right')
    expect((sent.input as { target: unknown }).target).toEqual({ provider: 'webdav', endpoint: 'https://nas.example/dav', folder: 'VoltGet', private_network: false })
  })

  it('Nextcloud signs in on the server’s own page, or with an app password', async () => {
    ipc.handlers.set('cloud_providers', () => providers)
    ipc.handlers.set('cloud_connections', () => [])
    ipc.handlers.set('cloud_begin_sign_in', () => ({ kind: 'browser', handle: 3, login_url: 'https://cloud.example.com/login/v2/flow/x' }))
    await renderWith(<CloudPanel />, { view: view([], withCloud(null)) })
    await choose('Nextcloud')
    fireEvent.change(within(flow()).getByLabelText('Server address'), { target: { value: 'https://cloud.example.com' } })
    fireEvent.click(within(flow()).getByRole('button', { name: 'Next' }))
    await within(flow()).findByText('Step 3 of 3')
    expect(within(flow()).getByText(/two-factor authentication works there as usual/)).toBeTruthy()
    fireEvent.click(within(flow()).getByRole('button', { name: 'Sign in with browser' }))
    expect(await within(flow()).findByText('Waiting for you to finish signing in in your browser…')).toBeTruthy()
    await waitFor(() => expect(ipc.called('cloud_open_sign_in')).toEqual([{ handle: 3 }]))
    // Or an app password instead.
    fireEvent.click(within(flow()).getByRole('button', { name: 'Cancel' }))
    await choose('Nextcloud')
    fireEvent.change(within(flow()).getByLabelText('Server address'), { target: { value: 'https://cloud.example.com' } })
    fireEvent.click(within(flow()).getByRole('button', { name: 'Next' }))
    await within(flow()).findByText('Step 3 of 3')
    fireEvent.click(within(flow()).getByRole('button', { name: 'Use an app password instead' }))
    expect(within(flow()).getByLabelText('Password or app password')).toBeTruthy()
    expect(within(flow()).getByRole('button', { name: 'Test Connection' })).toBeTruthy()
  })

  it('MediaFire takes the password once, says so, and Box pastes the whole code', async () => {
    ipc.handlers.set('cloud_providers', () => providers)
    ipc.handlers.set('cloud_connections', () => [])
    ipc.handlers.set('cloud_begin_sign_in', () => ({ kind: 'paste_code', handle: 5, authorize_url: 'https://account.box.com/api/oauth2/authorize?x' }))
    await renderWith(<CloudPanel />, { view: view([], withCloud(null)) })
    await choose('MediaFire')
    fireEvent.click(within(flow()).getByRole('button', { name: 'Next' }))
    await within(flow()).findByText('Step 3 of 3')
    expect(within(flow()).getByText('Sent to MediaFire once, to sign in. VoltGet does not keep it.')).toBeTruthy()
    expect((within(flow()).getByLabelText('Password') as HTMLInputElement).type).toBe('password')
    fireEvent.click(within(flow()).getByRole('button', { name: 'Cancel' }))
    await choose('Box')
    fireEvent.click(within(flow()).getByRole('button', { name: 'Next' }))
    await within(flow()).findByText('Step 3 of 3')
    fireEvent.click(within(flow()).getByRole('button', { name: 'Sign in' }))
    expect(await within(flow()).findByText('Approve VoltGet on the page that opened, then paste everything the page shows here.')).toBeTruthy()
  })
})

describe('the export menu', () => {
  it('says each place’s connection, and offers a sign-in, never an export, to one that needs it', async () => {
    ipc.handlers.set('cloud_connections', () => [conn({ destination: 4, state: 'auth_required' }), conn({ destination: 7, state: 'connected' })])
    ipc.handlers.set('export_download', () => 1)
    const library = [item({ id: 3, name: 'done.pdf', state: 'completed', done: 1000 })]
    await renderWith(<MainWindow />, { view: view(library, withCloud(places)) })
    await screen.findByText('done.pdf')
    const row = within(screen.getByRole('grid')).getByText('done.pdf').closest('[role="row"]') as HTMLElement
    fireEvent.mouseDown(row, { button: 0 })
    await waitFor(() => expect(ipc.called('cloud_connections').length).toBeGreaterThan(0))
    fireEvent.click(within(screen.getByRole('toolbar')).getByRole('button', { name: /^Cloud$/ }))
    const menu = await screen.findByRole('menu')
    await waitFor(() => expect(within(menu).getAllByRole('menuitem').map((m) => m.textContent)).toEqual(['Team Drive — sign in again', 'NAS', 'Cloud Settings…']))
    expect(ipc.called('cloud_refresh_connections').length).toBeGreaterThan(0)
    fireEvent.click(within(menu).getByRole('menuitem', { name: 'Team Drive — sign in again' }))
    await waitFor(() => expect(ipc.called('open_window')).toHaveLength(1))
    expect(ipc.called('export_download')).toEqual([])
  })
})

describe('every locale', () => {
  it('has the connection strings, and leaves no key showing', async () => {
    for (const locale of LOCALES) {
      ipc.handlers.set('cloud_providers', () => providers)
      ipc.handlers.set('cloud_connections', () => [conn({ destination: 4, state: 'connected', access: { kind: 'exists' } }), conn({ destination: 7, state: 'offline' })])
      const { unmount } = await renderWith(<CloudPanel />, { view: view([], withCloud(places)), locale })
      await waitFor(() => expect(document.querySelector('.cloud-status.connected')).toBeTruthy())
      expect(document.body.textContent, locale).not.toMatch(/cloud\.[a-z]/)
      unmount()
    }
  })
})
