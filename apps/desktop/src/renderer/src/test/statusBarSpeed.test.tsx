// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The status bar and every speed-limit menu: whole, human presets that read
 * back exactly as chosen ("10 MB/s", never "9.54 MB/s"); a Custom… dialog
 * that validates what is typed in the user's own number format; the version
 * beside Ready; and one browser summary built from every browser on this PC.
 */
import { describe, expect, it } from 'vitest'
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import { browserLabel, browserTip, summarizeBrowsers } from '../main/StatusBar'
import { limitSpeed } from '../i18n/format'
import { KB, MB, SPEED_PRESETS } from '../model/downloads'
import { parseAmount, parseLimit, splitLimit } from '../model/speedLimit'
import en from '../i18n/locales/en.json'
import type { ConnectedBrowser, IntegrationStatus } from '../tauri/browser'
import { createT } from '../i18n'

const PRESET_LABELS = ['512 KB/s', '1 MB/s', '2 MB/s', '5 MB/s', '10 MB/s', '20 MB/s', '50 MB/s']

describe('speed limit values', () => {
  it('every preset reads back as a whole number in its unit', () => {
    expect(SPEED_PRESETS.map((b) => limitSpeed(b, 'en'))).toEqual(PRESET_LABELS)
    expect(SPEED_PRESETS[0]).toBe(512 * 1024)
    expect(SPEED_PRESETS[4]).toBe(10 * 1024 * 1024)
  })

  it('a limit shows no trailing zeros, in the locale’s own number format', () => {
    expect(limitSpeed(7.5 * MB, 'en')).toBe('7.5 MB/s')
    expect(limitSpeed(7.5 * MB, 'de')).toBe('7,5 MB/s')
    expect(limitSpeed(1.25 * MB, 'en')).toBe('1.25 MB/s')
    expect(limitSpeed(700 * KB, 'en')).toBe('700 KB/s')
    expect(limitSpeed(null, 'en')).toBe('')
  })

  it('reads a typed number with the locale’s decimal separator and digits', () => {
    expect(parseAmount('7.5', 'en')).toBe(7.5)
    expect(parseAmount('7,5', 'de')).toBe(7.5)
    expect(parseAmount('7,5', 'fr')).toBe(7.5)
    expect(parseAmount(' 12 ', 'en')).toBe(12)
    expect(parseAmount('٧٫٥', 'ar')).toBe(7.5)
    expect(parseAmount('۱۲', 'fa')).toBe(12)
    for (const bad of ['abc', '1.2.3', '-4', '1e3', '5 MB', '']) expect(parseAmount(bad, 'en')).toBeNaN()
  })

  it('validates the range and the unit', () => {
    expect(parseLimit('7.5', 'MB', 'en')).toEqual({ ok: true, bps: 7.5 * MB })
    expect(parseLimit('512', 'KB', 'en')).toEqual({ ok: true, bps: 512 * KB })
    expect(parseLimit('', 'MB', 'en')).toEqual({ ok: false, reason: 'empty' })
    expect(parseLimit('0', 'MB', 'en')).toEqual({ ok: false, reason: 'number' })
    expect(parseLimit('x', 'MB', 'en')).toEqual({ ok: false, reason: 'number' })
    expect(parseLimit('0.5', 'KB', 'en')).toEqual({ ok: false, reason: 'range' })
    expect(parseLimit('20000', 'MB', 'en')).toEqual({ ok: false, reason: 'range' })
  })

  it('starts the dialog from the stored limit in the unit that reads cleanly', () => {
    expect(splitLimit(7.5 * MB, 'en')).toEqual({ text: '7.5', unit: 'MB' })
    expect(splitLimit(512 * KB, 'en')).toEqual({ text: '512', unit: 'KB' })
    expect(splitLimit(null, 'en')).toEqual({ text: '', unit: 'MB' })
  })
})

const library = [item({ id: 1, name: 'fast.iso', state: 'downloading' }), item({ id: 2, name: 'slow.iso', state: 'paused', done: 10 })]
const speedButton = (): HTMLElement => screen.getByTitle('Download speed limit')

async function main(limit: number | null = null): Promise<Awaited<ReturnType<typeof renderWith>>> {
  const r = await renderWith(<MainWindow />, { view: view(library, { settings: { ...view([]).settings, global_limit_bps: limit } }) })
  await screen.findByText('fast.iso')
  return r
}

describe('the status bar speed control', () => {
  it('offers Unlimited, the seven presets and Custom…, with the current one checked', async () => {
    await main(10 * MB)
    expect(speedButton().textContent).toBe('Limit: 10 MB/s')
    fireEvent.click(speedButton())
    const menu = await screen.findByRole('menu')
    const labels = within(menu)
      .getAllByRole('menuitemcheckbox')
      .map((m) => m.textContent)
    expect(labels).toEqual(['Unlimited', ...PRESET_LABELS, 'Custom…'])
    expect(labels.join(' ')).not.toMatch(/\d\.\d\d? MB/)
    expect(within(menu).getByRole('menuitemcheckbox', { name: '10 MB/s' }).getAttribute('aria-checked')).toBe('true')
    fireEvent.click(within(menu).getByRole('menuitemcheckbox', { name: '512 KB/s' }))
    await waitFor(() => expect(ipc.called('set_global_limit')).toEqual([{ bytesPerSec: 512 * 1024 }]))
  })

  it('Custom… sets the value typed, and the bar and menu then show it as itself', async () => {
    const { store } = await main()
    fireEvent.click(speedButton())
    fireEvent.click(await screen.findByRole('menuitemcheckbox', { name: 'Custom…' }))
    const dialog = await screen.findByRole('dialog', { name: 'Custom speed limit' })
    const input = within(dialog).getByRole('textbox', { name: 'Limit' })
    expect(document.activeElement).toBe(input)
    fireEvent.change(input, { target: { value: '7.5' } })
    fireEvent.click(within(dialog).getByRole('button', { name: 'Apply' }))
    await waitFor(() => expect(ipc.called('set_global_limit')).toEqual([{ bytesPerSec: 7.5 * MB }]))
    expect(screen.queryByRole('dialog')).toBeNull()
    act(() => store.set(view(library, { settings: { ...view([]).settings, global_limit_bps: 7.5 * MB } })))
    expect(speedButton().textContent).toBe('Limit: 7.5 MB/s')
    fireEvent.click(speedButton())
    expect((await screen.findByRole('menuitemcheckbox', { name: 'Custom: 7.5 MB/s' })).getAttribute('aria-checked')).toBe('true')
  })

  it('Custom… refuses what is not a speed, says why, and Escape changes nothing', async () => {
    await main()
    fireEvent.click(speedButton())
    fireEvent.click(await screen.findByRole('menuitemcheckbox', { name: 'Custom…' }))
    const dialog = await screen.findByRole('dialog')
    const input = within(dialog).getByRole('textbox', { name: 'Limit' })
    const apply = within(dialog).getByRole('button', { name: 'Apply' }) as HTMLButtonElement
    expect(apply.disabled).toBe(true)
    fireEvent.change(input, { target: { value: 'fast' } })
    expect(within(dialog).getByRole('alert').textContent).toBe('Enter a number.')
    expect(input.getAttribute('aria-invalid')).toBe('true')
    fireEvent.change(input, { target: { value: '0.5' } })
    fireEvent.change(within(dialog).getByRole('combobox', { name: 'Unit' }), { target: { value: 'KB' } })
    expect(within(dialog).getByRole('alert').textContent).toBe('Between 1 KB/s and 10 GB/s.')
    expect(apply.disabled).toBe(true)
    fireEvent.keyDown(input, { key: 'Escape' })
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
    expect(ipc.called('set_global_limit')).toEqual([])
  })

  it('a download’s own menu has the same presets and Custom… for the selection', async () => {
    await main()
    const row = within(screen.getByRole('grid')).getByText('fast.iso').closest('[role="row"]') as HTMLElement
    fireEvent.mouseDown(row, { button: 0 })
    fireEvent.contextMenu(row)
    fireEvent.mouseEnter(await screen.findByRole('menuitem', { name: 'Speed Limit' }))
    await screen.findByRole('menuitemcheckbox', { name: '512 KB/s' })
    fireEvent.click(screen.getByRole('menuitemcheckbox', { name: 'Custom…' }))
    const dialog = await screen.findByRole('dialog', { name: 'Custom speed limit for the selected downloads' })
    fireEvent.change(within(dialog).getByRole('textbox', { name: 'Limit' }), { target: { value: '300' } })
    fireEvent.change(within(dialog).getByRole('combobox', { name: 'Unit' }), { target: { value: 'KB' } })
    fireEvent.submit(within(dialog).getByRole('textbox', { name: 'Limit' }).closest('form') as HTMLFormElement)
    await waitFor(() => expect(ipc.called('set_download_limit')).toEqual([{ id: 1, bytesPerSec: 300 * KB }]))
    expect(ipc.called('set_global_limit')).toEqual([])
  })
})

describe('the footer', () => {
  it('shows the version beside Ready, and it opens About', async () => {
    await renderWith(<MainWindow />, { view: view([item({ id: 2, name: 'slow.iso', state: 'paused', done: 10 })]) })
    const version = await screen.findByRole('button', { name: 'Version 1.0' })
    expect(version.textContent).toBe('V1.0')
    expect(screen.getByText('Ready')).toBeTruthy()
    fireEvent.click(version)
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'about' } }))
  })
})

const t = createT(en, 'en')
const status = (browser: IntegrationStatus['browser'], o: Partial<IntegrationStatus> = {}): IntegrationStatus => ({ browser, registered: true, host_installed: true, browser_installed: true, health: 'ready', ...o })
const client = (kind: ConnectedBrowser['kind']): ConnectedBrowser => ({ install_id: kind, kind, browser: kind, browser_version: '1', extension_version: '1', extension_id: 'x', paired_at_unix: 1, last_seen_unix: 1 })
const NOT_HERE: IntegrationStatus[] = (['brave', 'opera', 'vivaldi'] as const).map((b) => status(b, { registered: false, browser_installed: false, health: 'absent' }))

describe('the browser summary', () => {
  it('counts only the browsers on this PC: 2/3 connected, each named in the tooltip', () => {
    const s = summarizeBrowsers([status('chrome'), status('edge'), status('firefox', { registered: false, health: 'absent' }), ...NOT_HERE], [client('chrome'), client('edge')], 0)
    expect([s.state, s.connected, s.total]).toEqual(['partial', 2, 3])
    expect(browserLabel(s, t)).toBe('Browsers: 2/3 connected')
    expect(browserTip(s, t).split('\n')).toEqual(['Google Chrome — Connected', 'Microsoft Edge — Connected', 'Firefox — Not set up', 'Browser Integration'])
  })

  it('one browser is named; all connected is not a warning', () => {
    expect(browserLabel(summarizeBrowsers([status('chrome'), ...NOT_HERE], [client('chrome')], 0), t)).toBe('Google Chrome connected')
    expect(browserLabel(summarizeBrowsers([status('chrome', { registered: false, health: 'absent' }), ...NOT_HERE], [], 0), t)).toBe('Google Chrome: setup needed')
    const all = summarizeBrowsers([status('chrome'), status('firefox')], [client('chrome'), client('firefox')], 0)
    expect([all.state, browserLabel(all, t)]).toEqual(['connected', 'Browsers: 2/2 connected'])
  })

  it('a setup that no longer fits outranks everything; a pairing in progress says connecting', () => {
    const broken = summarizeBrowsers([status('chrome'), status('edge', { health: 'host_missing' })], [client('chrome')], 1)
    expect([broken.state, browserLabel(broken, t)]).toEqual(['attention', 'Browsers: attention needed'])
    expect(browserTip(broken, t)).toContain('Microsoft Edge — Needs repair')
    expect(browserLabel(summarizeBrowsers([status('chrome')], [], 1), t)).toBe('Browser: connecting…')
    expect(browserLabel(summarizeBrowsers([status('chrome'), status('edge')], [], 0), t)).toBe('Browsers: setup needed')
  })

  it('the status bar shows it, marks what needs the user, and opens Browser Integration', async () => {
    ipc.handlers.set('browser_integration_status', () => [status('chrome'), status('edge'), status('firefox', { registered: false, health: 'absent' }), ...NOT_HERE])
    ipc.handlers.set('browser_clients', () => [client('chrome'), client('edge')])
    ipc.handlers.set('browser_pending_pairings', () => [])
    await main()
    const button = await screen.findByRole('button', { name: 'Browsers: 2/3 connected' })
    expect(button.title).toContain('Firefox — Not set up')
    expect(button.className).not.toContain('attention')
    fireEvent.click(button)
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'browser' } }))
  })
})
