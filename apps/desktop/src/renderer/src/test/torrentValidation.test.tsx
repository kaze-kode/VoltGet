// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Torrent settings the engine would refuse are said at the field and never
 * saved (V1 master register GUI-058).
 */
import { fireEvent, screen, waitFor } from '@testing-library/react'
import { describe, expect, it } from 'vitest'
import { ipc } from './setup'
import { renderWith, view } from './harness'
import { TorrentNetworkSection, CategoryTorrentRules } from '../windows/TorrentOptions'
import { TorrentsPanel } from '../windows/OptionsPanels'
import { DEFAULT_SEED_POLICY } from '../tauri/power'
import { EMPTY_VIEW } from '../tauri/store'

const settings = (extra: Partial<typeof EMPTY_VIEW.settings>) => ({ ...EMPTY_VIEW.settings, ...extra })

describe('torrent connection limits (GUI-058)', () => {
  it('a value below the minimum is said at the field and not saved', async () => {
    ipc.handlers.set('set_torrent_connection_limits', () => null)
    await renderWith(<TorrentNetworkSection />, { view: view([]) })
    const conns = screen.getByLabelText('Peer connections at most') as HTMLInputElement
    fireEvent.change(conns, { target: { value: '1' } })
    fireEvent.blur(conns)
    const alert = await screen.findByRole('alert')
    expect(alert.textContent).toContain('from 2 to 65535')
    expect(conns.getAttribute('aria-invalid')).toBe('true')
    expect(ipc.called('set_torrent_connection_limits')).toEqual([])
    // A good value clears it and is saved.
    fireEvent.change(conns, { target: { value: '300' } })
    fireEvent.blur(conns)
    await waitFor(() => expect(ipc.called('set_torrent_connection_limits')).toEqual([{ connections: 300, uploadSlots: null }]))
    expect(screen.queryByRole('alert')).toBeNull()
  })

  it('upload slots below the minimum are said and not saved; empty is the default', async () => {
    ipc.handlers.set('set_torrent_connection_limits', () => null)
    await renderWith(<TorrentNetworkSection />, { view: view([]) })
    const slots = screen.getByLabelText('Peers uploaded to at once') as HTMLInputElement
    fireEvent.change(slots, { target: { value: '0' } })
    fireEvent.blur(slots)
    expect((await screen.findByRole('alert')).textContent).toContain('from 1 to 65535')
    expect(slots.getAttribute('aria-invalid')).toBe('true')
    expect(ipc.called('set_torrent_connection_limits')).toEqual([])
    fireEvent.change(slots, { target: { value: '4' } })
    fireEvent.blur(slots)
    await waitFor(() => expect(ipc.called('set_torrent_connection_limits')).toEqual([{ connections: null, uploadSlots: 4 }]))
  })
})

describe('the global seeding rule (GUI-058)', () => {
  const seeding = (mode: 'ratio' | 'time') => view([], { settings: settings({ seeding: { ...DEFAULT_SEED_POLICY, mode, ratio: 2, minutes: 120 } } as never) })

  for (const bad of ['', '0', '10081', '1.5']) {
    it(`seeding minutes "${bad}" are said at the field and never sent`, async () => {
      ipc.handlers.set('set_seeding_policy', () => null)
      await renderWith(<TorrentsPanel />, { view: seeding('time') })
      const minutes = screen.getByLabelText('Minutes') as HTMLInputElement
      fireEvent.change(minutes, { target: { value: bad } })
      fireEvent.blur(minutes)
      expect((await screen.findByRole('alert')).textContent).toBe('Enter 1 to 10080 minutes (one week).')
      expect(minutes.getAttribute('aria-invalid')).toBe('true')
      expect(ipc.called('set_seeding_policy')).toEqual([])
    })
  }

  it('an empty share ratio is said at the field and never sent; a good one is saved', async () => {
    ipc.handlers.set('set_seeding_policy', () => null)
    await renderWith(<TorrentsPanel />, { view: seeding('ratio') })
    const ratio = screen.getByLabelText('Share ratio') as HTMLInputElement
    fireEvent.change(ratio, { target: { value: '' } })
    fireEvent.blur(ratio)
    expect((await screen.findByRole('alert')).textContent).toBe('Enter a ratio from 0.1 to 100.')
    expect(ipc.called('set_seeding_policy')).toEqual([])
    fireEvent.change(ratio, { target: { value: '1.5' } })
    fireEvent.blur(ratio)
    await waitFor(() => expect(ipc.called('set_seeding_policy')).toHaveLength(1))
    expect(ipc.called('set_seeding_policy')[0]).toMatchObject({ policy: { mode: 'ratio', ratio: 1.5 } })
  })
})

describe("a category's torrent rules (GUI-058)", () => {
  it('an empty share ratio is not saved as 0: Save waits and the field says why', async () => {
    ipc.handlers.set('set_category_torrent_policy', () => null)
    await renderWith(<CategoryTorrentRules />, { view: view([]) })
    fireEvent.change(screen.getByLabelText('When one of its torrents finishes'), { target: { value: 'ratio' } })
    const ratio = screen.getByLabelText('Share ratio') as HTMLInputElement
    fireEvent.change(ratio, { target: { value: '' } })
    expect((await screen.findByRole('alert')).textContent).toBe('Enter a ratio from 0.1 to 100.')
    const save = screen.getByRole('button', { name: 'Save' }) as HTMLButtonElement
    expect(save.disabled).toBe(true)
    fireEvent.change(ratio, { target: { value: '1.5' } })
    expect(save.disabled).toBe(false)
    fireEvent.click(save)
    await waitFor(() => expect(ipc.called('set_category_torrent_policy')).toHaveLength(1))
    expect(ipc.called('set_category_torrent_policy')[0]).toMatchObject({ policy: { seed_mode: 'ratio', seed_ratio_x100: 150 } })
  })

  it('empty or out-of-range minutes are not saved: Save waits and the field says why', async () => {
    ipc.handlers.set('set_category_torrent_policy', () => null)
    await renderWith(<CategoryTorrentRules />, { view: view([]) })
    fireEvent.change(screen.getByLabelText('When one of its torrents finishes'), { target: { value: 'time' } })
    const minutes = screen.getByLabelText('Minutes') as HTMLInputElement
    const save = screen.getByRole('button', { name: 'Save' }) as HTMLButtonElement
    for (const bad of ['', '0', '10081']) {
      fireEvent.change(minutes, { target: { value: bad } })
      expect((await screen.findByRole('alert')).textContent).toBe('Enter 1 to 10080 minutes (one week).')
      expect(minutes.getAttribute('aria-invalid')).toBe('true')
      expect(save.disabled).toBe(true)
    }
    fireEvent.click(save)
    expect(ipc.called('set_category_torrent_policy')).toEqual([])
    fireEvent.change(minutes, { target: { value: '90' } })
    expect(save.disabled).toBe(false)
    fireEvent.click(save)
    await waitFor(() => expect(ipc.called('set_category_torrent_policy')).toHaveLength(1))
    expect(ipc.called('set_category_torrent_policy')[0]).toMatchObject({ policy: { seed_mode: 'time', seed_minutes: 90 } })
  })
})
