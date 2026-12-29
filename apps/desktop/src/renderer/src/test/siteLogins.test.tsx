// SPDX-License-Identifier: AGPL-3.0-only
/** Saved site logins in Options: listed without passwords, added, removed. */
import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor } from '@testing-library/react'
import { ipc } from './setup'
import { renderWith, view } from './harness'
import { OptionsWindow } from '../windows/OptionsWindow'
import type { CoreSettings } from '../tauri/contract'

const settings = {
  global_limit_bps: null,
  acceleration: 'automatic',
  metered_networks: 'ask',
  download_dir: null,
  category_folders: false,
  max_connections_per_download: null,
  proxy: null
} as CoreSettings

describe('site logins', () => {
  it('lists saved logins, saves a new one and removes one', async () => {
    let saved = [{ origin: 'https://nas.example', username: 'bob' }]
    ipc.handlers.set('site_logins', () => saved)
    ipc.handlers.set('set_site_login', (a) => {
      saved = [...saved, { origin: 'https://files.example', username: String(a.username) }]
      return saved.at(-1)
    })
    ipc.handlers.set('remove_site_login', (a) => {
      saved = saved.filter((l) => l.origin !== a.origin)
    })
    window.__VOLTGET_WINDOW__ = { kind: 'options', download: null, args: { focus: 'privacy' } }
    await renderWith(<OptionsWindow />, { view: view([], { settings }) })
    expect(await screen.findByText('https://nas.example')).toBeTruthy()

    fireEvent.change(screen.getByLabelText('Site'), { target: { value: 'https://files.example/private/' } })
    fireEvent.change(screen.getByLabelText('User name'), { target: { value: 'alice' } })
    fireEvent.change(screen.getByLabelText('Password'), { target: { value: 'pw' } })
    fireEvent.click(screen.getByRole('button', { name: 'Save login' }))
    await waitFor(() => expect(ipc.called('set_site_login')).toEqual([{ url: 'https://files.example/private/', username: 'alice', password: 'pw' }]))
    expect(await screen.findByText('https://files.example')).toBeTruthy()
    // The password does not linger in the form.
    expect((screen.getByLabelText('Password') as HTMLInputElement).value).toBe('')

    fireEvent.click(screen.getAllByRole('button', { name: 'Remove' })[0])
    await waitFor(() => expect(ipc.called('remove_site_login')).toEqual([{ origin: 'https://nas.example' }]))
  })

  it('Windows sign-in: the intranet switch and the site list go to the Core as a policy, never a credential', async () => {
    ipc.handlers.set('site_logins', () => [])
    ipc.handlers.set('set_windows_sign_in', (a) => a.policy)
    window.__VOLTGET_WINDOW__ = { kind: 'options', download: null, args: { focus: 'privacy' } }
    const withPolicy = { ...settings, windows_sign_in: { intranet: true, sites: ['*.corp.example'] } } as CoreSettings
    await renderWith(<OptionsWindow />, { view: view([], { settings: withPolicy }) })
    const intranet = (await screen.findByLabelText('Sign in to intranet sites with my Windows account')) as HTMLInputElement
    expect(intranet.checked).toBe(true)
    const list = screen.getByLabelText('Also sign in to these sites') as HTMLTextAreaElement
    expect(list.value).toBe('*.corp.example')
    const save = screen.getByRole('button', { name: 'Save sites' }) as HTMLButtonElement
    expect(save.disabled).toBe(true)
    fireEvent.change(list, { target: { value: '*.corp.example\n  portal.partner.example \n' } })
    fireEvent.click(save)
    await waitFor(() =>
      expect(ipc.called('set_windows_sign_in')).toEqual([{ policy: { intranet: true, sites: ['*.corp.example', 'portal.partner.example'] } }])
    )
    fireEvent.click(intranet)
    await waitFor(() => expect(ipc.called('set_windows_sign_in').at(-1)).toEqual({ policy: { intranet: false, sites: ['*.corp.example'] } }))
  })
})
