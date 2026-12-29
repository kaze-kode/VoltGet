// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Refresh Download Address (GUI-120, ENG-045): a new link for the same file
 * continues the download only when the Core shows it is the same file;
 * otherwise it starts over only when the user says so, or changes nothing.
 * The link can be pasted, or taken from the browser again, with what the
 * browser sends with it (its cookie, page and user agent).
 */
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { describe, expect, it } from 'vitest'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import { canRefreshAddress } from '../model/commands'

const expired = item({ id: 9, name: 'video.mkv', state: 'failed', done: 400, total: 1000, url: 'https://cdn.example/v.mkv?sig=old' })
const verdict = (compatibility: string, reason: string | null = null) => () => ({ compatibility, size: 1000, reason })

async function open(): Promise<HTMLElement> {
  await renderWith(<MainWindow />, { view: view([expired]) })
  const row = document.getElementById('row-9') as HTMLElement
  fireEvent.contextMenu(row, { clientX: 10, clientY: 10 })
  fireEvent.click(await screen.findByRole('menuitem', { name: 'Refresh Download Address…' }))
  return screen.findByRole('dialog', { name: 'Refresh Download Address' })
}

describe('who can be given a new link', () => {
  it('a file download that stopped short — not a running, finished or torrent one', () => {
    expect(canRefreshAddress(expired)).toBe(true)
    expect(canRefreshAddress({ ...expired, state: 'paused' })).toBe(true)
    expect(canRefreshAddress({ ...expired, state: 'downloading' })).toBe(false)
    expect(canRefreshAddress({ ...expired, state: 'completed' })).toBe(false)
    expect(canRefreshAddress({ ...expired, protocol: 'bittorrent', torrent: {} as never })).toBe(false)
  })
})

describe('Refresh Download Address', () => {
  it('the same file, proven: it continues from what is downloaded', async () => {
    ipc.handlers.set('refresh_check', verdict('same_by_validator'))
    const dialog = await open()
    fireEvent.change(within(dialog).getByLabelText('New link'), { target: { value: 'https://cdn.example/v.mkv?sig=new' } })
    fireEvent.click(within(dialog).getByRole('button', { name: 'Check Link' }))
    expect(await within(dialog).findByText(/the server's version tag matches/)).toBeTruthy()
    // A pasted link carries nothing from the browser.
    expect(ipc.called('refresh_check')).toEqual([{ id: 9, url: 'https://cdn.example/v.mkv?sig=new', context: null }])
    fireEvent.click(within(dialog).getByRole('button', { name: 'Continue with This Link' }))
    await waitFor(() => expect(ipc.called('refresh_apply')).toEqual([{ id: 9, restart: false }]))
    expect(await screen.findByText('Continuing with the new link')).toBeTruthy()
    expect(ipc.called('refresh_cancel')).toEqual([])
  })

  it('not provably the same: only Start Over, and only when chosen; Cancel forgets the checked link', async () => {
    ipc.handlers.set('refresh_check', verdict('unproven'))
    const dialog = await open()
    fireEvent.change(within(dialog).getByLabelText('New link'), { target: { value: 'https://other.example/v.mkv' } })
    fireEvent.click(within(dialog).getByRole('button', { name: 'Check Link' }))
    expect(await within(dialog).findByText(/cannot prove this is the same file/)).toBeTruthy()
    expect(within(dialog).queryByRole('button', { name: 'Continue with This Link' })).toBeNull()
    expect(within(dialog).getByRole('button', { name: 'Start Over with This Link' })).toBeTruthy()
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }))
    await waitFor(() => expect(ipc.called('refresh_cancel')).toEqual([{ id: 9 }]))
    expect(ipc.called('browser_refresh_disarm')).toEqual([{ id: 9 }])
    expect(ipc.called('refresh_apply')).toEqual([])
  })

  it('Start Over with an unproven link starts again only when chosen', async () => {
    ipc.handlers.set('refresh_check', verdict('unproven'))
    const dialog = await open()
    fireEvent.change(within(dialog).getByLabelText('New link'), { target: { value: 'https://other.example/v.mkv' } })
    fireEvent.click(within(dialog).getByRole('button', { name: 'Check Link' }))
    fireEvent.click(await within(dialog).findByRole('button', { name: 'Start Over with This Link' }))
    await waitFor(() => expect(ipc.called('refresh_apply')).toEqual([{ id: 9, restart: true }]))
    expect(await screen.findByText('Starting over with the new link')).toBeTruthy()
  })

  it('a different file changes nothing', async () => {
    ipc.handlers.set('refresh_check', verdict('different'))
    const dialog = await open()
    fireEvent.change(within(dialog).getByLabelText('New link'), { target: { value: 'https://cdn.example/other.mkv' } })
    fireEvent.click(within(dialog).getByRole('button', { name: 'Check Link' }))
    expect(await within(dialog).findByText('This link holds a different file. Nothing was changed.')).toBeTruthy()
    expect(within(dialog).queryByRole('button', { name: /Start Over|Continue|Add as New/ })).toBeNull()
    fireEvent.click(within(dialog).getByRole('button', { name: 'Close' }))
    await waitFor(() => expect(ipc.called('refresh_cancel')).toEqual([{ id: 9 }]))
    expect(ipc.called('refresh_apply')).toEqual([])
  })

  it('an expired or refused link says it could not be checked, and why', async () => {
    ipc.handlers.set('refresh_check', verdict('unknown', 'the server answered 403 Forbidden'))
    const dialog = await open()
    fireEvent.change(within(dialog).getByLabelText('New link'), { target: { value: 'https://cdn.example/v.mkv?sig=stale' } })
    fireEvent.click(within(dialog).getByRole('button', { name: 'Check Link' }))
    expect(await within(dialog).findByText(/could not be checked/)).toBeTruthy()
    expect(within(dialog).getByText('the server answered 403 Forbidden')).toBeTruthy()
    expect(within(dialog).queryByRole('button', { name: 'Continue with This Link' })).toBeNull()
  })

  it('says why Check is unavailable: no link, the same link, not a link', async () => {
    const dialog = await open()
    const check = within(dialog).getByRole('button', { name: 'Check Link' }) as HTMLButtonElement
    expect(check.disabled).toBe(true)
    fireEvent.change(within(dialog).getByLabelText('New link'), { target: { value: expired.url } })
    expect(within(dialog).getByText('That is the address the download already has.')).toBeTruthy()
    fireEvent.change(within(dialog).getByLabelText('New link'), { target: { value: 'not a link' } })
    expect(within(dialog).getByText('Enter an http, https or ftp link.')).toBeTruthy()
    expect(check.disabled).toBe(true)
  })

  it('a refusal from the Core is said in the dialog', async () => {
    ipc.handlers.set('refresh_check', () => Promise.reject({ kind: 'invalid_request', message: 'pause the download before refreshing its link' }))
    const dialog = await open()
    fireEvent.change(within(dialog).getByLabelText('New link'), { target: { value: 'https://cdn.example/v.mkv?sig=new' } })
    fireEvent.click(within(dialog).getByRole('button', { name: 'Check Link' }))
    expect(await within(dialog).findByRole('alert')).toBeTruthy()
    expect(ipc.called('refresh_apply')).toEqual([])
  })
})

describe('Refresh Download Address from the browser (ENG-045)', () => {
  const captured = { download_id: 9, url: 'https://cdn.example/v.mkv?sig=fresh', referrer: 'https://site.example/watch/1', cookie: 'session=fresh', user_agent: 'Browser/1' }

  it('waits for the browser, then checks its link with what the browser sent', async () => {
    ipc.handlers.set('browser_refresh_arm', () => true)
    ipc.handlers.set('refresh_check', verdict('same_by_fingerprint'))
    const dialog = await open()
    fireEvent.click(within(dialog).getByRole('button', { name: 'Get It from the Browser' }))
    expect(await within(dialog).findByText(/is open in your browser/)).toBeTruthy()
    expect(ipc.called('browser_refresh_arm')).toEqual([{ id: 9 }])
    // Another download's link is not this dialog's.
    act(() => ipc.emit('voltget://browser_refresh_captured', { ...captured, download_id: 8 }))
    expect(ipc.called('refresh_check')).toEqual([])
    act(() => ipc.emit('voltget://browser_refresh_captured', captured))
    await waitFor(() =>
      expect(ipc.called('refresh_check')).toEqual([{ id: 9, url: captured.url, context: { referrer: captured.referrer, cookie: captured.cookie, user_agent: captured.user_agent } }])
    )
    expect(await within(dialog).findByText(/matches it byte for byte/)).toBeTruthy()
    expect(within(dialog).getByText('The browser sent a new link.')).toBeTruthy()
    fireEvent.click(within(dialog).getByRole('button', { name: 'Continue with This Link' }))
    await waitFor(() => expect(ipc.called('refresh_apply')).toEqual([{ id: 9, restart: false }]))
    expect(ipc.called('browser_refresh_disarm')).toEqual([{ id: 9 }])
  })

  it('with no page to open, says where to take the link from', async () => {
    ipc.handlers.set('browser_refresh_arm', () => false)
    const dialog = await open()
    fireEvent.click(within(dialog).getByRole('button', { name: 'Get It from the Browser' }))
    expect(await within(dialog).findByText(/Open the page this file came from in your browser/)).toBeTruthy()
  })

  it('a link the browser sent that is another file can be added as a new download instead', async () => {
    ipc.handlers.set('browser_refresh_arm', () => true)
    ipc.handlers.set('refresh_check', verdict('different'))
    const dialog = await open()
    fireEvent.click(within(dialog).getByRole('button', { name: 'Get It from the Browser' }))
    await within(dialog).findByText(/is open in your browser/)
    act(() => ipc.emit('voltget://browser_refresh_captured', captured))
    fireEvent.click(await within(dialog).findByRole('button', { name: 'Add as New Download' }))
    await waitFor(() => expect(ipc.called('open_window')).toHaveLength(1))
    const req = ipc.called('open_window')[0].request as { kind: string; args: Record<string, unknown> }
    expect(req.kind).toBe('add')
    expect(req.args).toEqual({ url: captured.url, referrer: captured.referrer, cookie: captured.cookie, user_agent: captured.user_agent })
    expect(ipc.called('refresh_apply')).toEqual([])
  })

  it('Cancel after the browser’s link forgets it, and the cookie with it', async () => {
    ipc.handlers.set('browser_refresh_arm', () => true)
    ipc.handlers.set('refresh_check', verdict('unproven'))
    const dialog = await open()
    fireEvent.click(within(dialog).getByRole('button', { name: 'Get It from the Browser' }))
    await within(dialog).findByText(/is open in your browser/)
    act(() => ipc.emit('voltget://browser_refresh_captured', captured))
    await within(dialog).findByText(/cannot prove this is the same file/)
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }))
    await waitFor(() => expect(ipc.called('refresh_cancel')).toEqual([{ id: 9 }]))
  })
})
