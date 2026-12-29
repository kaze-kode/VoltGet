// SPDX-License-Identifier: AGPL-3.0-only
/**
 * A download's own speed limit (Functional Parity Audit): the Core had it
 * (`set_download_limit`, `policy.limit_bps`) but no surface reached it. Every
 * surface now sends the one Core command, shows the Core's value, and never
 * offers it where it means nothing — exactly as Priority does.
 */
import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view, showAddDetails } from './harness'
import { MainWindow } from '../main/MainWindow'
import { AddWindow } from '../windows/AddWindow'
import { PropertiesWindow } from '../windows/PropertiesWindow'
import { CoreStore } from '../tauri/store'
import { EXPECTED_CONTRACT_VERSION, type CoreSnapshot } from '../tauri/contract'
import { limitSpeed } from '../i18n/format'
import { hasLimit, MB } from '../model/downloads'
import { enabled } from '../model/commands'

const library = [
  item({ id: 1, name: 'fast.iso', state: 'downloading', limitBps: 2 * MB }),
  item({ id: 2, name: 'slow.iso', state: 'paused', done: 10 }),
  item({ id: 3, name: 'done.pdf', state: 'completed', done: 1000 })
]

const row = (name: string): HTMLElement => within(screen.getByRole('grid')).getByText(name).closest('[role="row"]') as HTMLElement
const label = (bps: number): string => limitSpeed(bps, 'en')

async function openLimit(name: string): Promise<void> {
  fireEvent.mouseDown(row(name), { button: 0 })
  fireEvent.contextMenu(row(name))
  fireEvent.mouseEnter(await screen.findByRole('menuitem', { name: 'Speed Limit' }))
}

describe('Per-download speed limit', () => {
  it('the store reads the Core’s limit, and unlimited when the Core sends none', async () => {
    const summary = (id: number, limit?: number) => ({ id, url: `https://a/${id}`, file_name: `${id}.bin`, destination: `C:\\d\\${id}.bin`, state: 'paused' as const, total_bytes: 10, downloaded_bytes: 1, speed_bps: 0, eta_seconds: null, created_at_unix: 1, error: null, queue_id: 1, waiting: null, category: 'other', ...(limit ? { limit_bps: limit } : {}) })
    const snap = { contract_version: EXPECTED_CONTRACT_VERSION, downloads: [summary(1, 3 * MB), summary(2)], interfaces: [], settings: { global_limit_bps: null, acceleration: 'automatic', metered_networks: 'ask', download_dir: null, category_folders: false, max_connections_per_download: null, proxy: null }, aggregate_speed_bps: 0, queues: [], schedule: [], categories: [], default_download_dir: 'C:\\d' } as unknown as CoreSnapshot
    ipc.handlers.set('contract_version', () => EXPECTED_CONTRACT_VERSION)
    ipc.handlers.set('get_snapshot', () => snap)
    const store = new CoreStore()
    await store.start({ progress: false })
    expect(store.getSnapshot().byId.get(1)!.limitBps).toBe(3 * MB)
    expect(store.getSnapshot().byId.get(2)!.limitBps).toBeNull()
    store.dispose()
  })

  it('the context menu shows the Core’s limit and sets it with the Core command', async () => {
    await renderWith(<MainWindow />, { view: view(library) })
    await screen.findByText('fast.iso')
    await openLimit('fast.iso')
    expect((await screen.findByRole('menuitemcheckbox', { name: label(2 * MB) })).getAttribute('aria-checked')).toBe('true')
    expect(screen.getByRole('menuitemcheckbox', { name: 'Unlimited' }).getAttribute('aria-checked')).toBe('false')
    fireEvent.click(screen.getByRole('menuitemcheckbox', { name: label(5 * MB) }))
    await waitFor(() => expect(ipc.called('set_download_limit')).toEqual([{ id: 1, bytesPerSec: 5 * MB }]))
    // A per-download cap is never the global one.
    expect(ipc.called('set_global_limit')).toEqual([])
  })

  it('Unlimited clears it, for every eligible download in the selection', async () => {
    await renderWith(<MainWindow />, { view: view(library) })
    await screen.findByText('fast.iso')
    fireEvent.keyDown(screen.getByRole('grid'), { key: 'a', ctrlKey: true })
    fireEvent.contextMenu(row('fast.iso'))
    fireEvent.mouseEnter(await screen.findByRole('menuitem', { name: 'Speed Limit' }))
    fireEvent.click(await screen.findByRole('menuitemcheckbox', { name: 'Unlimited' }))
    await waitFor(() => expect(ipc.called('set_download_limit')).toHaveLength(2))
    expect(ipc.called('set_download_limit').map((c) => [c.id, c.bytesPerSec]).sort()).toEqual([[1, null], [2, null]])
  })

  it('is not offered for a finished download', async () => {
    expect(hasLimit(library[2])).toBe(false)
    expect(enabled('setSpeedLimit', [library[2]], library)).toBe(false)
    await renderWith(<MainWindow />, { view: view(library) })
    await screen.findByText('done.pdf')
    fireEvent.mouseDown(row('done.pdf'), { button: 0 })
    fireEvent.contextMenu(row('done.pdf'))
    expect((await screen.findByRole('menuitem', { name: 'Speed Limit' })).getAttribute('aria-disabled')).toBe('true')
  })

  it('the Downloads menu has the same submenu', async () => {
    await renderWith(<MainWindow />, { view: view(library) })
    await screen.findByText('fast.iso')
    fireEvent.mouseDown(row('slow.iso'), { button: 0 })
    fireEvent.mouseDown(screen.getByRole('menuitem', { name: 'Downloads' }))
    fireEvent.mouseEnter(screen.getByRole('menuitem', { name: 'Speed Limit' }))
    fireEvent.click(await screen.findByRole('menuitemcheckbox', { name: label(1 * MB) }))
    await waitFor(() => expect(ipc.called('set_download_limit')).toEqual([{ id: 2, bytesPerSec: 1 * MB }]))
  })

  it('Properties shows it and changes it in place; a finished download shows it read-only', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 1, args: null }
    ipc.handlers.set('get_download', () => null)
    const r = await renderWith(<PropertiesWindow />, { view: view(library) })
    const select = (await screen.findByRole('combobox', { name: 'Speed limit' })) as HTMLSelectElement
    expect(Number(select.value)).toBe(2 * MB)
    fireEvent.change(select, { target: { value: String(10 * MB) } })
    await waitFor(() => expect(ipc.called('set_download_limit')).toEqual([{ id: 1, bytesPerSec: 10 * MB }]))
    fireEvent.change(select, { target: { value: '0' } })
    await waitFor(() => expect(ipc.called('set_download_limit')[1]).toEqual({ id: 1, bytesPerSec: null }))
    r.unmount()

    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 3, args: null }
    await renderWith(<PropertiesWindow />, { view: view(library) })
    await screen.findByText('Unlimited')
    expect(screen.queryByRole('combobox', { name: 'Speed limit' })).toBeNull()
    delete window.__VOLTGET_WINDOW__
  })

  it('a limit that is not a preset still shows as itself', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 9, args: null }
    ipc.handlers.set('get_download', () => null)
    await renderWith(<PropertiesWindow />, { view: view([item({ id: 9, name: 'odd.iso', state: 'paused', limitBps: 3_500_000 })]) })
    const select = (await screen.findByRole('combobox', { name: 'Speed limit' })) as HTMLSelectElement
    expect(Number(select.value)).toBe(3_500_000)
    expect(select.selectedOptions[0].textContent).toBe(label(3_500_000))
    delete window.__VOLTGET_WINDOW__
  })

  it('Add Download is unlimited unless a limit is chosen under Advanced', async () => {
    const probe = { final_url: 'https://example.com/a.zip', file_name: 'a.zip', size: 2048, content_type: 'application/zip', range_capable: true, category: 'archives' }
    ipc.handlers.set('probe_url', () => probe)
    ipc.handlers.set('create_download', () => 7)
    const add = async (): Promise<void> => {
      fireEvent.change(screen.getByLabelText('URL'), { target: { value: 'https://example.com/a.zip' } })
      await screen.findByText('2.00 KB', {}, { timeout: 3000 })
    }
    const policy = (i: number): { limit_bps: number | null } => (ipc.called('create_download')[i].request as { policy: { limit_bps: number | null } }).policy
    const r = await renderWith(<AddWindow />, { view: view([]) })
    await add()
    fireEvent.click(screen.getByRole('button', { name: 'Download Later' }))
    await waitFor(() => expect(ipc.called('create_download')).toHaveLength(1))
    expect(policy(0).limit_bps).toBeNull()
    r.unmount()

    await renderWith(<AddWindow />, { view: view([]) })
    await add()
    showAddDetails()
    fireEvent.click(screen.getByRole('button', { name: 'Advanced options' }))
    fireEvent.change(screen.getByLabelText('Speed limit'), { target: { value: String(2 * MB) } })
    fireEvent.click(screen.getByRole('button', { name: 'Download Later' }))
    await waitFor(() => expect(ipc.called('create_download')).toHaveLength(2))
    expect(policy(1).limit_bps).toBe(2 * MB)
  })

  it('reads in Egyptian Arabic', async () => {
    await renderWith(<MainWindow />, { view: view(library), locale: 'ar-EG' })
    await screen.findByText('fast.iso')
    fireEvent.mouseDown(row('fast.iso'), { button: 0 })
    fireEvent.contextMenu(row('fast.iso'))
    expect(await screen.findByRole('menuitem', { name: 'حد السرعة' })).toBeTruthy()
  })
})

/**
 * Audit close-out: the overall speed presets in the status bar and in the
 * tray used to drop whatever the Core said; both now run through the one
 * executor, so a refusal is reported where every other refusal is.
 */
describe('Overall speed presets', () => {
  const openSpeedMenu = async (): Promise<void> => {
    await renderWith(<MainWindow />, { view: view(library) })
    await screen.findByText('fast.iso')
    fireEvent.click(screen.getByTitle('Download speed limit'))
  }

  it('a preset sets the overall limit, and Unlimited clears it', async () => {
    await openSpeedMenu()
    fireEvent.click(await screen.findByRole('menuitemcheckbox', { name: label(5 * MB) }))
    await waitFor(() => expect(ipc.called('set_global_limit')).toEqual([{ bytesPerSec: 5 * MB }]))
    fireEvent.click(screen.getByTitle('Download speed limit'))
    fireEvent.click(await screen.findByRole('menuitemcheckbox', { name: 'Unlimited' }))
    await waitFor(() => expect(ipc.called('set_global_limit')[1]).toEqual({ bytesPerSec: null }))
  })

  it('a refusal from the Core is shown', async () => {
    ipc.handlers.set('set_global_limit', () => {
      throw new Error('the Core refused')
    })
    await openSpeedMenu()
    fireEvent.click(await screen.findByRole('menuitemcheckbox', { name: label(2 * MB) }))
    // The one presented error, with the Core's own words kept as the detail.
    const toast = await screen.findByText('Something went wrong.')
    expect(toast.closest('.toast')?.getAttribute('title')).toContain('the Core refused')
  })
})
