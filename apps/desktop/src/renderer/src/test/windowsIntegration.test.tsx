// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Magnet links and `.torrent` files from Windows: the Options rows, and the
 * Torrent window taking what Windows handed over.
 *
 * The registry work, the command quoting and the launch rules are the
 * shell's and are tested there (`protocol.rs`, `launch.rs`,
 * `tests/launch_intents.rs`). What the page owns is honesty — registered is
 * not the same as default, and nothing here pretends to set a default — and
 * what the Torrent window owns is order: one torrent at a time, none
 * replacing the one on screen, and Cancel adding nothing.
 */

import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'
import { ipc, windowApi } from './setup'
import { renderWith, view } from './harness'
// Windows associations are on Options › Browser & Clipboard (audit §19.3).
import { WindowsIntegrationSection as GeneralPanel } from '../windows/OptionsPanels'
import { TorrentWindow } from '../windows/TorrentWindow'
import { SUPPORTED_LOCALES } from '../i18n'
import type { AssociationState, WindowsIntegrationStatus } from '../tauri/windowsIntegration'
import type { LaunchIntent } from '../tauri/launch'

const shell = (rel: string): string => readFileSync(join(__dirname, '..', '..', '..', '..', rel), 'utf8')
const locale = (code: string): Record<string, string> => JSON.parse(readFileSync(join(__dirname, '..', 'i18n', 'locales', `${code}.json`), 'utf8'))

const LRI = String.fromCharCode(0x2066)
const PDI = String.fromCharCode(0x2069)
const HASH = '4d479660992273955aa9d4dd047eb04f80164d9a'

const status = (magnet: AssociationState, torrent: AssociationState, extra: Partial<WindowsIntegrationStatus> = {}): WindowsIntegrationStatus => ({
  available: true,
  refusal: null,
  magnet: { association: 'magnet', state: magnet, default: false },
  torrent: { association: 'torrent', state: torrent, default: false },
  ...extra
})

/** A shell whose registry answers like Windows would. */
function windows(initial: WindowsIntegrationStatus): { state: WindowsIntegrationStatus } {
  const reg = { state: initial }
  ipc.handlers.set('windows_integration_get', () => reg.state)
  ipc.handlers.set('windows_integration_set', (a) => {
    const which = a.association as 'magnet' | 'torrent'
    reg.state = { ...reg.state, [which]: { ...reg.state[which], state: a.enabled ? 'registered' : 'not_registered', default: false } }
    return reg.state
  })
  ipc.handlers.set('windows_integration_repair', (a) => {
    const which = a.association as 'magnet' | 'torrent'
    reg.state = { ...reg.state, [which]: { ...reg.state[which], state: 'registered' } }
    return reg.state
  })
  ipc.handlers.set('windows_integration_open_defaults', () => true)
  return reg
}

const row = (a: 'magnet' | 'torrent'): HTMLElement => document.querySelector(`[data-association="${a}"]`) as HTMLElement

async function open(): Promise<void> {
  await renderWith(<GeneralPanel />)
  await waitFor(() => expect(ipc.called('windows_integration_get')).toHaveLength(1))
  await waitFor(() => expect(within(row('magnet')).queryAllByRole('button').length).toBeGreaterThan(0))
}

describe('Options → Windows integration', () => {
  it('starts unregistered, and opening Options registers nothing', async () => {
    windows(status('not_registered', 'not_registered'))
    await open()
    for (const a of ['magnet', 'torrent'] as const) {
      expect(within(row(a)).getByText('Not registered')).toBeTruthy()
      expect(within(row(a)).getByRole('button', { name: 'Register' })).toBeTruthy()
    }
    // Nothing to choose in Windows yet.
    expect((screen.getByRole('button', { name: 'Open Windows default apps' }) as HTMLButtonElement).disabled).toBe(true)
    expect(ipc.called('windows_integration_set')).toHaveLength(0)
    // No switch pretends to make VoltGet the default.
    expect(screen.queryByRole('checkbox', { name: /magnet/i })).toBeNull()
  })

  it('Register, then Unregister, go to the shell; registered is not called the default', async () => {
    const reg = windows(status('not_registered', 'not_registered'))
    await open()
    fireEvent.click(within(row('magnet')).getByRole('button', { name: 'Register' }))
    await within(row('magnet')).findByRole('button', { name: 'Unregister' })
    expect(ipc.called('windows_integration_set')).toEqual([{ association: 'magnet', enabled: true }])
    expect(within(row('magnet')).getByText(/Windows still opens these with another app/)).toBeTruthy()
    // The other row is untouched.
    expect(within(row('torrent')).getByText('Not registered')).toBeTruthy()
    expect((screen.getByRole('button', { name: 'Open Windows default apps' }) as HTMLButtonElement).disabled).toBe(false)

    fireEvent.click(within(row('magnet')).getByRole('button', { name: 'Unregister' }))
    // It changes what every copy of VoltGet is offered for: asked first (GUI-072).
    fireEvent.click(within(await screen.findByRole('alertdialog')).getByRole('button', { name: 'Unregister' }))
    await within(row('magnet')).findByRole('button', { name: 'Register' })
    expect(reg.state.magnet.state).toBe('not_registered')
  })

  it('says VoltGet opens them only when Windows says so', async () => {
    const s = status('registered', 'registered')
    s.torrent.default = true
    windows(s)
    await open()
    expect(within(row('torrent')).getByText('VoltGet opens these')).toBeTruthy()
    expect(within(row('magnet')).getByText(/Windows still opens these/)).toBeTruthy()
  })

  it('a registration for another copy offers Repair', async () => {
    windows(status('not_registered', 'stale'))
    await open()
    expect(within(row('torrent')).getByText('Registered for another copy of VoltGet')).toBeTruthy()
    fireEvent.click(within(row('torrent')).getByRole('button', { name: 'Repair' }))
    await waitFor(() => expect(ipc.called('windows_integration_repair')).toEqual([{ association: 'torrent' }]))
    await within(row('torrent')).findByText(/Windows still opens these/)
  })

  it('a copy that may not register says so, and cannot remove what the installed copy registered (GUI-072)', async () => {
    windows(status('not_registered', 'stale', { available: false, refusal: 'development_build' }))
    await open()
    expect(screen.getAllByText('Available in the installed copy of VoltGet.').length).toBeGreaterThan(0)
    expect((within(row('magnet')).getByRole('button', { name: 'Register' }) as HTMLButtonElement).disabled).toBe(true)
    expect((within(row('torrent')).getByRole('button', { name: 'Repair' }) as HTMLButtonElement).disabled).toBe(true)
    const unregister = within(row('torrent')).getByRole('button', { name: 'Unregister' }) as HTMLButtonElement
    expect(unregister.disabled).toBe(true)
    expect(document.getElementById(unregister.getAttribute('aria-describedby')!)?.textContent).toBe('Available in the installed copy of VoltGet.')
  })

  it('opens Windows default apps through the shell', async () => {
    windows(status('registered', 'not_registered'))
    await open()
    fireEvent.click(screen.getByRole('button', { name: 'Open Windows default apps' }))
    await waitFor(() => expect(ipc.called('windows_integration_open_defaults')).toHaveLength(1))
  })

  it('in Arabic, .torrent stays a left-to-right run inside the right-to-left text', async () => {
    windows(status('not_registered', 'not_registered'))
    await renderWith(<GeneralPanel />, { locale: 'ar' })
    await waitFor(() => expect(within(row('torrent')).queryAllByRole('button').length).toBeGreaterThan(0))
    const labels = [...document.querySelectorAll('.field-label')].map((l) => l.textContent ?? '')
    expect(labels).toContain(`ملفات ${LRI}.torrent${PDI}`)
    expect(document.body.textContent).toContain(`وملفات ${LRI}.torrent${PDI} من`)
  })
})

describe('every language', () => {
  it('has the strings, and puts .torrent in through the isolated placeholder', () => {
    for (const code of SUPPORTED_LOCALES) {
      const m = locale(code)
      for (const k of ['title', 'magnet', 'notRegistered', 'isDefault', 'notDefault', 'stale', 'register', 'unregister', 'repair', 'openDefaults']) {
        expect(m[`options.windows.${k}`], `${code} options.windows.${k}`).toBeTruthy()
      }
      for (const k of ['options.windows.torrent', 'options.windows.help']) {
        expect(m[k], `${code} ${k}`).toContain('{ext}')
        expect(m[k], `${code} ${k}`).not.toContain('.torrent')
      }
      expect(m['torrent.waiting'], code).toContain('{count}')
    }
  })
})

describe('the shell side is wired', () => {
  it('registers the commands and removes what it writes on uninstall', () => {
    const bridge = shell('src-tauri/src/bridge.rs')
    for (const c of ['windows_integration_get', 'windows_integration_set', 'windows_integration_repair', 'windows_integration_open_defaults', 'launch_next_intent', 'launch_waiting']) {
      expect(bridge).toContain(c)
    }
    const hooks = shell('src-tauri/installer/hooks.nsh')
    expect(hooks).toContain('DeleteRegKey HKCU "Software\\Classes\\VoltGet.Magnet"')
    expect(hooks).toContain('DeleteRegKey HKCU "Software\\Classes\\VoltGet.Torrent"')
    // Never the keys other apps own.
    expect(hooks).not.toMatch(/DeleteRegKey HKCU "Software\\Classes\\(magnet|\.torrent)"/)
  })

  it('the setup queues torrents before routing the first launch, and says when it is ready', () => {
    const lib = shell('src-tauri/src/lib.rs')
    expect(lib.indexOf('.manage(launch::Intents::default())')).toBeGreaterThan(-1)
    expect(lib.indexOf('launch::route(app.handle(), &argv)')).toBeLessThan(lib.indexOf('launch::ready(app.handle())'))
  })
})

// ── the Torrent window and the queue ──────────────────────────────────────

/** A shell with these torrents waiting, handed out in order. */
function waiting(...items: Array<{ magnet?: string; path?: string }>): { left: () => number } {
  const queue = [...items]
  ipc.handlers.set('launch_next_intent', (): LaunchIntent | null => {
    const next = queue.shift()
    return next ? { magnet: next.magnet ?? null, path: next.path ?? null, waiting: queue.length } : null
  })
  ipc.handlers.set('launch_waiting', () => queue.length)
  return { left: () => queue.length }
}

const FILE = (path: string, name: string) => ({
  path,
  magnet: `magnet:?xt=urn:btih:${HASH}`,
  info_hash: HASH,
  name,
  total_bytes: 1000,
  files: [{ index: 0, path: `${name}.bin`, length: 1000 }]
})

function openedEmpty(): void {
  window.__VOLTGET_WINDOW__ = { kind: 'torrent', download: null, args: null }
}

describe('the Torrent window takes what Windows handed over', () => {
  it('one at a time, in order; Cancel adds nothing and moves on; the last one closes the window', async () => {
    const magnet = `magnet:?xt=urn:btih:${HASH}&dn=First`
    const q = waiting({ magnet }, { path: 'C:\\t\\ملف (1).torrent' })
    ipc.handlers.set('read_torrent_file', (a) => FILE(a.path as string, 'Second'))
    ipc.handlers.set('create_torrent_download', () => 5)
    openedEmpty()
    await renderWith(<TorrentWindow />, { view: view([]) })

    // The magnet link first, left to right, and one more waiting.
    await waitFor(() => expect(screen.getByLabelText('Magnet link')).toHaveProperty('value', magnet))
    expect((screen.getByLabelText('Magnet link') as HTMLInputElement).dir).toBe('ltr')
    expect(screen.getByText('Waiting after this one: 1')).toBeTruthy()

    // Cancel: nothing is created, and the next one is shown.
    fireEvent.click(screen.getByRole('button', { name: 'Cancel' }))
    expect(await screen.findByText('Second')).toBeTruthy()
    expect(ipc.called('read_torrent_file')).toEqual([{ path: 'C:\\t\\ملف (1).torrent' }])
    expect(ipc.called('create_torrent_download')).toEqual([])
    expect(screen.queryByText(/Waiting after this one/)).toBeNull()
    expect(windowApi.close).not.toHaveBeenCalled()

    // Added: created once, from the file; nothing left, so the window closes.
    fireEvent.click(screen.getByRole('button', { name: 'Download Later' }))
    await waitFor(() => expect(windowApi.close).toHaveBeenCalled())
    expect(ipc.called('create_torrent_download')).toHaveLength(1)
    expect(ipc.called('create_torrent_download')[0]).toMatchObject({ create: { source: { path: 'C:\\t\\ملف (1).torrent' }, start: false } })
    expect(q.left()).toBe(0)
  })

  it('one arriving while another is on screen waits, and does not replace it', async () => {
    const first = `magnet:?xt=urn:btih:${HASH}&dn=First`
    const q = waiting({ magnet: first })
    openedEmpty()
    await renderWith(<TorrentWindow />, { view: view([]) })
    await waitFor(() => expect(screen.getByLabelText('Magnet link')).toHaveProperty('value', first))

    // Windows hands over another.
    ipc.handlers.set('launch_waiting', () => 1)
    ipc.emit('voltget://launch-intent', null)
    await screen.findByText('Waiting after this one: 1')
    expect(screen.getByLabelText('Magnet link')).toHaveProperty('value', first)
    expect(q.left()).toBe(0)
  })

  // Found live: the window that was closing took a torrent that had just
  // arrived, and it was lost with the window.
  it('once it has decided to close, a torrent arriving is left for the next window', async () => {
    const first = `magnet:?xt=urn:btih:${HASH}&dn=First`
    waiting({ magnet: first })
    openedEmpty()
    await renderWith(<TorrentWindow />, { view: view([]) })
    await waitFor(() => expect(screen.getByLabelText('Magnet link')).toHaveProperty('value', first))
    fireEvent.click(screen.getByRole('button', { name: 'Cancel' }))
    await waitFor(() => expect(windowApi.close).toHaveBeenCalled())
    const asked = ipc.called('launch_next_intent').length

    // Another arrives while the window goes.
    waiting({ magnet: `magnet:?xt=urn:btih:${HASH}&dn=Late` })
    ipc.emit('voltget://launch-intent', null)
    await new Promise((r) => setTimeout(r, 20))
    expect(ipc.called('launch_next_intent')).toHaveLength(asked)
  })

  // Found live: four opened at once from Explorer, and the first was replaced
  // by the second before the window had drawn it.
  it('launches arriving while it is still asking for the first do not replace it', async () => {
    const queue = ['C:\\t\\first.torrent', 'C:\\t\\second.torrent', 'C:\\t\\third.torrent']
    ipc.handlers.set('launch_next_intent', async () => {
      await new Promise((r) => setTimeout(r, 10))
      const path = queue.shift()
      return path ? { magnet: null, path, waiting: queue.length } : null
    })
    ipc.handlers.set('launch_waiting', () => queue.length)
    ipc.handlers.set('read_torrent_file', (a) => FILE(a.path as string, (a.path as string).includes('first') ? 'First' : 'Other'))
    openedEmpty()
    await renderWith(<TorrentWindow />, { view: view([]) })
    // Two more arrive at once, before the first answer is back.
    ipc.emit('voltget://launch-intent', null)
    ipc.emit('voltget://launch-intent', null)
    expect(await screen.findByText('First')).toBeTruthy()
    await new Promise((r) => setTimeout(r, 50))
    expect(screen.getByText('First')).toBeTruthy()
    expect(queue).toEqual(['C:\\t\\second.torrent', 'C:\\t\\third.torrent'])
    expect(ipc.called('read_torrent_file')).toEqual([{ path: 'C:\\t\\first.torrent' }])
    await screen.findByText('Waiting after this one: 2')
  })

  it('opened empty with nothing waiting, it is the ordinary picker', async () => {
    waiting()
    openedEmpty()
    await renderWith(<TorrentWindow />, { view: view([]) })
    await waitFor(() => expect(ipc.called('launch_next_intent')).toHaveLength(1))
    expect(screen.getByRole('button', { name: /Choose/ })).toBeTruthy()
  })
})
