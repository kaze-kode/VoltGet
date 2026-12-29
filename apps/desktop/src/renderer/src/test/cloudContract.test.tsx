// SPDX-License-Identifier: AGPL-3.0-only
/**
 * GUI-097 / GUI-107 and the Phase 5 Cloud UI contract, in the windows: the
 * toolbar's Cloud button exports a finished download in two clicks; the
 * Cloud page uses the Core's field checks, Edit, the Remove question (rules,
 * access), rules left without a place, ends its sign-ins when it goes, and
 * says when the service list cannot be read; the main window says how each
 * export ended, with Retry or Sign in again, and never claims an export the
 * Core did not verify.
 */
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { describe, expect, it } from 'vitest'
import { ipc, windowApi } from './setup'
import { item, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import { CloudPanel } from '../windows/CloudPanel'
import { EMPTY_VIEW } from '../tauri/store'
import type { CloudProviderFacts, CloudProviderInfo, CloudSettings } from '../tauri/cloud'

const cloud: CloudSettings = {
  destinations: [
    { id: 4, label: 'Team Drive', target: { provider: 'google_drive', folder: 'VoltGet' }, conflict: 'keep_both', account: 'me@example.com' },
    { id: 5, label: 'Backups', target: { provider: 's3', endpoint: 'https://s3.example.com', region: 'us-east-1', bucket: 'b', prefix: '', path_style: true }, conflict: 'keep_both' }
  ],
  max_concurrent: 2,
  upload_limit_bps: null
}
const withCloud = (c: CloudSettings | null) => ({ settings: { ...EMPTY_VIEW.settings, cloud: c } })
const facts = (p: Partial<CloudProviderFacts> = {}): CloudProviderFacts => ({ class: 'storage', resumable: true, verification: 'content', conflict_fail: true, shipped: true, ...p })
const providers: CloudProviderInfo[] = [
  { provider: 'google_drive', sign_in: 'device', facts: facts({ on_remove: 'revoked' }) },
  { provider: 's3', sign_in: 'keys', facts: facts({ on_remove: 'delete_keys_at_provider' }), presets: [] }
]
const library = [item({ id: 1, name: 'running.iso', state: 'downloading' }), item({ id: 3, name: 'done.pdf', state: 'completed', done: 1000 })]
const toolbar = (): HTMLElement => screen.getByRole('toolbar')
const row = (name: string): HTMLElement => within(screen.getByRole('grid')).getByText(name).closest('[role="row"]') as HTMLElement

describe('the toolbar’s Cloud button (GUI-097)', () => {
  it('with a finished download selected, exports it in two clicks: Cloud, then where', async () => {
    ipc.handlers.set('export_download', () => 1)
    await renderWith(<MainWindow />, { view: view(library, withCloud(cloud)) })
    await screen.findByText('done.pdf')
    fireEvent.mouseDown(row('done.pdf'), { button: 0 })
    const button = within(toolbar()).getByRole('button', { name: /^Cloud$/ })
    expect(button.getAttribute('aria-haspopup')).toBe('menu')
    fireEvent.click(button)
    const menu = await screen.findByRole('menu')
    expect(within(menu).getAllByRole('menuitem').map((m) => m.textContent)).toEqual(['Team Drive', 'Backups', 'Cloud Settings…'])
    fireEvent.click(within(menu).getByRole('menuitem', { name: 'Team Drive' }))
    await waitFor(() => expect(ipc.called('export_download')).toEqual([{ id: 3, destination: 4, deleteLocal: false }]))
    expect(ipc.called('open_window')).toEqual([])
  })

  it('with nothing to export, opens Cloud settings as before', async () => {
    await renderWith(<MainWindow />, { view: view(library, withCloud(cloud)) })
    await screen.findByText('running.iso')
    fireEvent.mouseDown(row('running.iso'), { button: 0 })
    const button = within(toolbar()).getByRole('button', { name: /^Cloud$/ })
    expect(button.getAttribute('aria-haspopup')).toBeNull()
    fireEvent.click(button)
    await waitFor(() => expect(ipc.called('open_window')).toHaveLength(1))
    expect(ipc.called('open_window')[0]).toMatchObject({ request: { kind: 'options', args: { focus: 'cloud' } } })
  })
})

describe('the Cloud page (GUI-107, GUI-105, GUI-100, GUI-104, GUI-110, GUI-106)', () => {
  it('a service list that cannot be read is said, with Retry', async () => {
    let fail = true
    ipc.handlers.set('cloud_providers', () => {
      if (fail) throw { kind: 'io', message: 'cloud facts unreadable' }
      return providers
    })
    await renderWith(<CloudPanel />, { view: view([], withCloud(cloud)) })
    const alert = await screen.findByRole('alert')
    expect(alert.textContent).toContain('VoltGet could not read the list of cloud services.')
    fail = false
    fireEvent.click(within(alert).getByRole('button', { name: 'Retry' }))
    expect(await screen.findByRole('listitem', { name: 'Google Drive' })).toBeTruthy()
    expect(screen.queryByText('VoltGet could not read the list of cloud services.')).toBeNull()
  })

  it('shows each place’s account', async () => {
    ipc.handlers.set('cloud_providers', () => providers)
    await renderWith(<CloudPanel />, { view: view([], withCloud(cloud)) })
    expect(await screen.findByText('me@example.com')).toBeTruthy()
  })

  it('Next asks the Core first and marks the field it would refuse; nothing goes on', async () => {
    ipc.handlers.set('cloud_providers', () => providers)
    ipc.handlers.set('cloud_check_destination', () => ({ field: 'folder', message: 'a folder name cannot contain ":"' }))
    await renderWith(<CloudPanel />, { view: view([], withCloud(null)) })
    fireEvent.click(await screen.findByRole('button', { name: 'Add a service' }))
    const flow = document.querySelector('.cloud-flow') as HTMLElement
    fireEvent.click(within(flow).getByRole('button', { name: 'Google Drive' }))
    fireEvent.change(within(flow).getByLabelText('Folder'), { target: { value: 'a:b' } })
    fireEvent.click(within(flow).getByRole('button', { name: 'Next' }))
    expect(await within(flow).findByText('a folder name cannot contain ":"')).toBeTruthy()
    expect(within(flow).getByLabelText('Folder').getAttribute('aria-invalid')).toBe('true')
    expect(within(flow).getByText('Step 2 of 3')).toBeTruthy()
    expect(ipc.called('cloud_check_destination')[0]).toMatchObject({ input: { target: { provider: 'google_drive', folder: 'a:b' } } })
  })

  it('a bucket the Core refuses marks the bucket field, and Next stays on step 2 (GUI-105)', async () => {
    ipc.handlers.set('cloud_providers', () => [{ provider: 's3', sign_in: 'keys', facts: { class: 'storage', resumable: true, verification: 'content', conflict_fail: true, shipped: true }, presets: [] }])
    ipc.handlers.set('cloud_check_destination', () => ({ field: 'bucket', message: 'the bucket is not a bucket name' }))
    await renderWith(<CloudPanel />, { view: view([], withCloud(null)) })
    fireEvent.click(await screen.findByRole('button', { name: 'Add a service' }))
    const flow = document.querySelector('.cloud-flow') as HTMLElement
    fireEvent.click(within(flow).getByRole('button', { name: 'S3-compatible storage' }))
    const bucket = (await within(flow).findByLabelText('Bucket')) as HTMLInputElement
    // A service of its own (no preset): its address and region, then the bucket.
    fireEvent.change(within(flow).getByLabelText('Endpoint'), { target: { value: 'https://s3.example.com' } })
    fireEvent.change(within(flow).getByLabelText('Region'), { target: { value: 'us-east-1' } })
    fireEvent.change(bucket, { target: { value: 'My_Bucket' } })
    fireEvent.click(within(flow).getByRole('button', { name: 'Next' }))
    expect(await within(flow).findByText('the bucket is not a bucket name')).toBeTruthy()
    expect(bucket.id).toBe('cl-bucket')
    expect(bucket.getAttribute('aria-invalid')).toBe('true')
    expect(within(flow).getByText('Step 2 of 3')).toBeTruthy()
  })

  it('Edit changes a place without signing in again; a refusal is said', async () => {
    ipc.handlers.set('cloud_providers', () => providers)
    let refuse = true
    ipc.handlers.set('cloud_update_destination', () => {
      if (refuse) throw { kind: 'invalid_request', message: 'an export to it is running' }
    })
    await renderWith(<CloudPanel />, { view: view([], withCloud(cloud)) })
    fireEvent.click(await screen.findByRole('button', { name: 'Edit: Team Drive' }))
    const flow = document.querySelector('.cloud-flow') as HTMLElement
    expect(within(flow).queryByText(/Step \d of 3/)).toBeNull()
    expect((within(flow).getByLabelText('Name') as HTMLInputElement).value).toBe('Team Drive')
    fireEvent.change(within(flow).getByLabelText('Folder'), { target: { value: 'VoltGet/Media' } })
    fireEvent.click(within(flow).getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(ipc.called('cloud_update_destination')).toHaveLength(1))
    expect(ipc.called('cloud_update_destination')[0]).toMatchObject({ id: 4, input: { label: 'Team Drive', target: { provider: 'google_drive', folder: 'VoltGet/Media' } } })
    expect(document.querySelector('.cloud-flow')).toBeTruthy()
    refuse = false
    fireEvent.click(within(flow).getByRole('button', { name: 'Save' }))
    expect(await screen.findByText('Changes saved')).toBeTruthy()
    await waitFor(() => expect(document.querySelector('.cloud-flow')).toBeNull())
    expect(ipc.called('cloud_begin_sign_in')).toEqual([])
  })

  it('Remove says which rules stop and what happens to the access, before it removes', async () => {
    ipc.handlers.set('cloud_providers', () => providers)
    ipc.handlers.set('cloud_destination_rules', () => [{ rule: 2, name: 'Videos to Drive', enabled: true, destination: 4 }])
    await renderWith(<CloudPanel />, { view: view([], withCloud(cloud)) })
    await screen.findByRole('listitem', { name: 'Google Drive' })
    fireEvent.click(screen.getByRole('button', { name: 'Remove destination: Team Drive' }))
    const dialog = await screen.findByRole('alertdialog')
    expect(dialog.textContent).toContain('Rules that send here will stop sending: Videos to Drive.')
    expect(dialog.textContent).toContain('VoltGet ends the access it was given to your Google Drive account.')
    expect(ipc.called('cloud_remove_destination')).toEqual([])
    fireEvent.click(within(dialog).getByRole('button', { name: 'Remove destination' }))
    await waitFor(() => expect(ipc.called('cloud_remove_destination')).toEqual([{ id: 4 }]))
  })

  it('rules whose place was removed are named', async () => {
    ipc.handlers.set('cloud_providers', () => providers)
    ipc.handlers.set('cloud_rules_without_destination', () => [{ rule: 7, name: 'Old backups', enabled: true, destination: 9 }])
    await renderWith(<CloudPanel />, { view: view([], withCloud(cloud)) })
    expect(await screen.findByText(/These rules send to a place that was removed: Old backups/)).toBeTruthy()
  })

  it('leaving the page ends the sign-ins it started', async () => {
    ipc.handlers.set('cloud_providers', () => providers)
    const r = await renderWith(<CloudPanel />, { view: view([], withCloud(cloud)) })
    await screen.findByRole('listitem', { name: 'Google Drive' })
    expect(ipc.called('cloud_cancel_all_sign_ins')).toEqual([])
    r.unmount()
    expect(ipc.called('cloud_cancel_all_sign_ins')).toHaveLength(1)
  })
})

describe('how an export ended (GUI-099)', () => {
  const ended = (p: Record<string, unknown>) => ({ event: 'export_ended', id: 3, seq: 1, destination: 4, label: 'Team Drive', local_removed: false, ...p })
  // In front: in the window, as a toast.
  const inFront = () => {
    windowApi.isVisible.mockResolvedValue(true)
    windowApi.isMinimized.mockResolvedValue(false)
    windowApi.isFocused.mockResolvedValue(true)
  }

  it('a verified export says it was sent; a removed local copy is said too', async () => {
    inFront()
    await renderWith(<MainWindow />, { view: view(library, withCloud(cloud)) })
    await screen.findByText('done.pdf')
    await waitFor(() => expect(ipc.listeners.get('voltget://export_ended')?.size ?? 0).toBeGreaterThan(0))
    act(() => ipc.emit('voltget://export_ended', ended({ state: 'completed', remote_name: 'done.pdf' })))
    expect(await screen.findByText('Sent done.pdf to Team Drive')).toBeTruthy()
    act(() => ipc.emit('voltget://export_ended', ended({ seq: 2, state: 'completed', remote_name: 'done.pdf', local_removed: true })))
    expect(await screen.findByText('Sent done.pdf to Team Drive; the copy on this computer was removed')).toBeTruthy()
  })

  it('a failure says why, with Retry; a sign-in request offers Sign in again; a removed place offers no Retry', async () => {
    inFront()
    await renderWith(<MainWindow />, { view: view(library, withCloud(cloud)) })
    await screen.findByText('done.pdf')
    await waitFor(() => expect(ipc.listeners.get('voltget://export_ended')?.size ?? 0).toBeGreaterThan(0))
    act(() => ipc.emit('voltget://export_ended', ended({ state: 'failed', error: { code: 'temporary', message: 'HTTP 503' } })))
    const failed = (await screen.findByText(/Could not send done.pdf to Team Drive/)).closest('.toast') as HTMLElement
    expect(screen.queryByText(/^Sent /)).toBeNull()
    fireEvent.click(within(failed).getByRole('button', { name: 'Retry' }))
    await waitFor(() => expect(ipc.called('retry_export')).toEqual([{ id: 3, seq: 1 }]))

    act(() => ipc.emit('voltget://export_ended', ended({ seq: 3, state: 'auth_required', error: { code: 'auth_required', message: '401' } })))
    const signIn = (await screen.findByText(/Team Drive needs you to sign in again/)).closest('.toast') as HTMLElement
    expect(within(signIn).queryByRole('button', { name: 'Retry' })).toBeNull()
    fireEvent.click(within(signIn).getByRole('button', { name: 'Sign in again' }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'options', args: { focus: 'cloud' } } }))

    act(() => ipc.emit('voltget://export_ended', ended({ seq: 4, state: 'failed', error: { code: 'destination_removed', message: 'gone' } })))
    const gone = (await screen.findByText(/This service was removed/)).closest('.toast') as HTMLElement
    expect(within(gone).queryByRole('button', { name: 'Retry' })).toBeNull()
  })
})
