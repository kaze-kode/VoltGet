// SPDX-License-Identifier: AGPL-3.0-only
/**
 * A8 in the UI: every waiting row says what it waits for; a download waiting
 * for a login takes one in Properties; data quotas and watched addresses are
 * listed and edited against the Core's commands.
 */
import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import { PropertiesWindow } from '../windows/PropertiesWindow'
import { QuotasPanel } from '../windows/QuotasPanel'
import { WatchWindow } from '../windows/WatchWindow'
import { presentation, statusOf } from '../model/status'
import { enabled } from '../model/commands'
import type { QuotaStatus } from '../tauri/quota'
import type { Watch } from '../tauri/watch'

const until = Date.UTC(2026, 9, 1, 0, 0)
const scheduled = item({ id: 1, name: 'night.iso', state: 'queued', waiting: 'scheduled', waitingUntil: until })
const quota = item({ id: 2, name: 'capped.iso', state: 'queued', waiting: 'quota', waitingUntil: until })
const login = item({
  id: 3,
  name: 'members.zip',
  url: 'https://files.example/members.zip',
  state: 'queued',
  waiting: 'credentials',
  error: { kind: 'auth_required', message: 'HTTP 401 — probing', retryable: false }
})

describe('waiting reasons', () => {
  it('each is a wait, never a failure, with its own label', () => {
    expect(statusOf(scheduled)).toBe('scheduled')
    expect(statusOf(quota)).toBe('quotaWait')
    expect(statusOf(login)).toBe('loginWait')
    for (const d of [scheduled, quota, login]) expect(presentation(d).bucket).toBe('queued')
    // A login wait can be tried again by hand; a quota or schedule wait cannot jump the rule.
    expect(enabled('retryNow', [login], [login])).toBe(true)
    expect(enabled('retryNow', [quota], [quota])).toBe(false)
  })

  it('the list shows them', async () => {
    await renderWith(<MainWindow />, { view: view([scheduled, quota, login]) })
    const grid = screen.getByRole('grid')
    expect(within(grid).getByText('Scheduled')).toBeTruthy()
    expect(within(grid).getByText('Quota used up')).toBeTruthy()
    expect(within(grid).getByText('Waiting for a login')).toBeTruthy()
  })
})

describe('a download waiting for a login', () => {
  it('takes one in Properties, as its own or for the whole site', async () => {
    ipc.handlers.set('get_download', () => ({ summary: login }))
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 3, args: null }
    await renderWith(<PropertiesWindow />, { view: view([login]) })
    const box = await screen.findByRole('group', { name: 'Login' })
    fireEvent.change(within(box).getByLabelText('User name'), { target: { value: ' alice ' } })
    fireEvent.change(within(box).getByLabelText('Password'), { target: { value: 's3cret' } })
    fireEvent.click(within(box).getByRole('button', { name: 'Save and Try Again' }))
    await waitFor(() => expect(ipc.called('set_download_login')).toEqual([{ id: 3, login: { username: 'alice', password: 's3cret' } }]))
    // The password field is cleared; nothing here keeps it.
    await waitFor(() => expect((within(box).getByLabelText('Password') as HTMLInputElement).value).toBe(''))

    fireEvent.change(within(box).getByLabelText('Password'), { target: { value: 's3cret' } })
    fireEvent.click(within(box).getByRole('checkbox'))
    fireEvent.click(within(box).getByRole('button', { name: 'Save and Try Again' }))
    await waitFor(() =>
      expect(ipc.called('set_site_login')).toEqual([{ url: 'https://files.example/members.zip', username: 'alice', password: 's3cret' }])
    )
  })
})

const status = (over: Partial<QuotaStatus> = {}): QuotaStatus => ({
  quota: { id: 4, scope: { kind: 'all' }, period: { kind: 'monthly', reset_day: 1 }, limit_bytes: 10 * 1024 ** 3, enabled: true },
  used_bytes: 10 * 1024 ** 3,
  resets_at_unix: until / 1000,
  exhausted: true,
  overridden: false,
  ...over
})

describe('data quotas', () => {
  it('lists what each has used and lets a used-up one go over', async () => {
    ipc.handlers.set('quotas', () => [status()])
    await renderWith(<QuotasPanel />, { view: view([]) })
    expect(await screen.findByText('Every download')).toBeTruthy()
    expect(screen.getByText('Monthly, from day 1')).toBeTruthy()
    expect(screen.getByText(/Used up/)).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Allow More' }))
    await waitFor(() => expect(ipc.called('allow_quota_overrun')).toEqual([{ id: 4 }]))
  })

  it('adds one for a queue, in the unit chosen', async () => {
    ipc.handlers.set('quotas', () => [])
    await renderWith(<QuotasPanel />, { view: view([]) })
    fireEvent.click(await screen.findByRole('button', { name: 'Add Quota' }))
    fireEvent.change(screen.getByLabelText('Covers'), { target: { value: 'queue' } })
    fireEvent.change(screen.getByLabelText('Period'), { target: { value: 'daily' } })
    fireEvent.change(screen.getByLabelText('Limit'), { target: { value: '500' } })
    fireEvent.change(screen.getByLabelText('Unit'), { target: { value: 'mib' } })
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() =>
      expect(ipc.called('add_quota')).toEqual([
        { quota: { scope: { kind: 'queue', value: 1 }, period: { kind: 'daily' }, limit_bytes: 500 * 1024 * 1024, enabled: true, action: 'hold', warn_percent: null } }
      ])
    )
  })

  it('a metered-networks quota that only warns, at a share of its limit', async () => {
    ipc.handlers.set('quotas', () => [])
    await renderWith(<QuotasPanel />, { view: view([]) })
    fireEvent.click(await screen.findByRole('button', { name: 'Add Quota' }))
    fireEvent.change(screen.getByLabelText('Covers'), { target: { value: 'metered' } })
    fireEvent.change(screen.getByLabelText('When used up'), { target: { value: 'warn' } })
    fireEvent.change(screen.getByLabelText('Warn at (% of the limit)'), { target: { value: '80' } })
    fireEvent.change(screen.getByLabelText('Limit'), { target: { value: '5' } })
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() =>
      expect(ipc.called('add_quota')).toEqual([
        { quota: { scope: { kind: 'metered' }, period: { kind: 'monthly', reset_day: 1 }, limit_bytes: 5 * 1024 * 1024 * 1024, enabled: true, action: 'warn', warn_percent: 80 } }
      ])
    )
  })

  it('shows a quota past its warning level, and one that only warns', async () => {
    const s = status()
    ipc.handlers.set('quotas', () => [{ ...s, exhausted: false, warning: true, quota: { ...s.quota, scope: { kind: 'metered' }, action: 'warn' } }])
    await renderWith(<QuotasPanel />, { view: view([]) })
    expect(await screen.findByText('Metered networks')).toBeTruthy()
    expect(screen.getByText(/Warning level passed/)).toBeTruthy()
    expect(screen.getByText(/Only warn me/)).toBeTruthy()
    expect(screen.queryByRole('button', { name: 'Allow More' })).toBeNull()
  })
})

const watched = (over: Partial<Watch> = {}): Watch => ({
  id: 9,
  url: 'https://feeds.example/data.csv',
  folder: 'C:\\dl',
  file_name: 'data.csv',
  every_minutes: 60,
  policy: { kind: 'keep_last', count: 3 },
  queue: 1,
  enabled: true,
  created_at_unix: 1,
  last_check_unix: until / 1000,
  next_check_unix: until / 1000 + 3600,
  last_result: { kind: 'unreliable' },
  last_change_unix: null,
  versions: [{ path: 'C:\\dl\\data.csv', fetched_at_unix: 1, size: 10 }],
  pending: null,
  ...over
})

describe('watched downloads', () => {
  it('lists what each look found, and looks again on request', async () => {
    ipc.handlers.set('watches', () => [watched()])
    window.__VOLTGET_WINDOW__ = { kind: 'watch', download: null, args: null }
    await renderWith(<WatchWindow />, { view: view([]) })
    expect(await screen.findByText('data.csv')).toBeTruthy()
    expect(screen.getByText('Every hour')).toBeTruthy()
    expect(screen.getByText(/Only the size could be compared/)).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Look Now' }))
    await waitFor(() => expect(ipc.called('check_watch_now')).toEqual([{ id: 9 }]))
  })

  it('adds a watch with its interval and version policy', async () => {
    ipc.handlers.set('watches', () => [])
    window.__VOLTGET_WINDOW__ = { kind: 'watch', download: null, args: null }
    await renderWith(<WatchWindow />, { view: view([]) })
    fireEvent.click(await screen.findByRole('button', { name: 'Watch an Address' }))
    fireEvent.change(screen.getByLabelText('Address'), { target: { value: 'https://feeds.example/data.csv' } })
    fireEvent.change(screen.getByLabelText('Look every'), { target: { value: '6' } })
    fireEvent.change(screen.getByLabelText('Unit'), { target: { value: 'hours' } })
    fireEvent.change(screen.getByLabelText('When it changes'), { target: { value: 'replace' } })
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() =>
      expect(ipc.called('add_watch')).toEqual([
        {
          watch: {
            url: 'https://feeds.example/data.csv',
            folder: null,
            file_name: null,
            every_minutes: 360,
            policy: { kind: 'replace' },
            queue: 1,
            enabled: true
          }
        }
      ])
    )
  })
})

describe('a data quota warning', () => {
  it('is a toast in the main window, naming the quota and what it used', async () => {
    const { MainWindow } = await import('../main/MainWindow')
    const { act } = await import('@testing-library/react')
    const { store } = await renderWith(<MainWindow />, { view: view([]) })
    const s = status()
    act(() => {
      for (const cb of store.quotaWarnings) cb({ quota: { ...s.quota, scope: { kind: 'metered' }, action: 'warn' }, used_bytes: 5 * 1024 * 1024 * 1024, reached_limit: true, resets_at_unix: 1 })
    })
    expect(await screen.findByText(/Data quota \(Metered networks\): the limit of .* is reached/)).toBeTruthy()
  })
})
