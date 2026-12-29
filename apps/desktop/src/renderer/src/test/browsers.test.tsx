// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Browser Integration: every browser row is that browser's own state.
 * Chrome, Edge and Brave are all Chromium, but connecting or removing one
 * never changes another's row. The shell here keeps real per-browser state,
 * the way the registrar does, so a row can only show what the shell reports
 * after the action.
 *
 * Connect registers the host, opens the install route (the folder, while
 * the extension is not in the stores), and turns the row Connected by
 * itself when the extension pairs: no "click Done". The first-launch card
 * hands Connect to this window.
 */
import { describe, expect, it } from 'vitest'
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { BrowserIntegrationPanel } from '../windows/OptionsPanels'
import { absentBrowsers, browserRows } from '../windows/BrowserSetup'
import { BrowserSetupCard, cardWanted, SNOOZE_SECONDS } from '../main/BrowserSetupCard'
import { summarizeBrowsers } from '../main/StatusBar'
import { MainWindow } from '../main/MainWindow'
import type { ConnectedBrowser, IntegrationStatus, PendingPairing, TargetBrowser } from '../tauri/browser'

const ALL: TargetBrowser[] = ['chrome', 'edge', 'brave', 'firefox', 'opera', 'vivaldi']
const NAME: Record<TargetBrowser, string> = { chrome: 'Google Chrome', edge: 'Microsoft Edge', brave: 'Brave', firefox: 'Firefox', opera: 'Opera', vivaldi: 'Vivaldi' }

const client = (kind: TargetBrowser): ConnectedBrowser => ({ install_id: `i-${kind}`, kind, browser: NAME[kind], browser_version: '1.0', extension_version: '1', extension_id: 'x', paired_at_unix: 1, last_seen_unix: 1 })

interface Shell {
  on: Set<TargetBrowser>
  clients: ConnectedBrowser[]
  pending: PendingPairing[]
}

function shell(initial: TargetBrowser[] = [], clients: ConnectedBrowser[] = [], installed: TargetBrowser[] = ALL): Shell {
  const s: Shell = { on: new Set(initial), clients: [...clients], pending: [] }
  ipc.handlers.set('browser_integration_status', () =>
    ALL.map((browser) => ({ browser, registered: s.on.has(browser), host_installed: true, browser_installed: installed.includes(browser), health: s.on.has(browser) ? 'ready' : 'absent', verified: browser !== 'opera' && browser !== 'vivaldi' }))
  )
  ipc.handlers.set('browser_clients', () => s.clients)
  ipc.handlers.set('browser_pending_pairings', () => s.pending)
  ipc.handlers.set('browser_policy', () => ({ allow_private: false }))
  ipc.handlers.set('browser_trusted_http_sites', () => [])
  ipc.handlers.set('browser_register', ({ browsers }) => void (browsers as TargetBrowser[]).forEach((b) => s.on.add(b)))
  ipc.handlers.set('browser_unregister', ({ browsers }) => void (browsers as TargetBrowser[]).forEach((b) => s.on.delete(b)))
  ipc.handlers.set('browser_install_extension', () => 'folder')
  return s
}

const table = (): HTMLElement => screen.getByRole('table', { name: 'Browsers' })
const row = (b: TargetBrowser): HTMLElement => table().querySelector(`[data-browser="${b}"]`) as HTMLElement
const cell = (b: TargetBrowser, i: number): string => within(row(b)).getAllByRole('cell')[i].textContent ?? ''
/** Extension · Native host · Status, per browser shown. */
async function states(shown: TargetBrowser[] = ALL): Promise<Record<string, string>> {
  await waitFor(() => expect(row('chrome')).toBeTruthy())
  return Object.fromEntries(shown.map((b) => [b, `${cell(b, 1)} · ${cell(b, 2)} · ${cell(b, 3)}`]))
}

const NOT = 'Not added · Not set up · Not set up'
const WAITING = 'Waiting for the extension · Configured · Extension missing'
const SET_UP = 'Not added · Configured · Extension missing'
const CONNECTED = 'Connected · Configured · Connected ✓'

const connect = (b: TargetBrowser): void => void fireEvent.click(within(row(b)).getByRole('button', { name: `Connect ${NAME[b]}` }))
const remove = (b: TargetBrowser): void => void fireEvent.click(within(row(b)).getByRole('button', { name: `Remove ${NAME[b]}` }))

describe('Browser Integration rows are per browser', () => {
  it('connecting Chrome leaves Brave alone, and each connects on its own', async () => {
    shell()
    await renderWith(<BrowserIntegrationPanel />)
    expect(await states(['chrome', 'edge', 'brave', 'firefox'])).toEqual({ chrome: NOT, edge: NOT, brave: NOT, firefox: NOT })
    connect('chrome')
    await waitFor(() => expect(cell('chrome', 3)).toBe('Extension missing'))
    expect(await states(['chrome', 'brave'])).toEqual({ chrome: WAITING, brave: NOT })
    expect(ipc.called('browser_register')).toEqual([{ browsers: ['chrome'] }])
    expect(ipc.called('browser_install_extension')).toEqual([{ browser: 'chrome' }])
    connect('brave')
    await waitFor(() => expect(cell('brave', 1)).toBe('Waiting for the extension'))
    expect(ipc.called('browser_register')[1]).toEqual({ browsers: ['brave'] })
  })

  it('removing one Chromium browser leaves the other set up', async () => {
    shell(['chrome', 'brave'])
    await renderWith(<BrowserIntegrationPanel />)
    expect(await states(['chrome', 'brave'])).toEqual({ chrome: SET_UP, brave: SET_UP })
    remove('brave')
    // Asked first (GUI-081).
    fireEvent.click(within(await screen.findByRole('alertdialog')).getByRole('button', { name: 'Remove' }))
    await waitFor(() => expect(cell('brave', 2)).toBe('Not set up'))
    expect(await states(['chrome', 'brave'])).toEqual({ chrome: SET_UP, brave: NOT })
    expect(ipc.called('browser_unregister')).toEqual([{ browsers: ['brave'] }])
  })

  it('reopening reads each browser from the shell again, and so does coming back to the window', async () => {
    const s = shell(['brave', 'edge'])
    const first = await renderWith(<BrowserIntegrationPanel />)
    expect(await states(['chrome', 'edge', 'brave'])).toEqual({ chrome: NOT, edge: SET_UP, brave: SET_UP })
    first.unmount()
    await renderWith(<BrowserIntegrationPanel />)
    expect(await states(['chrome', 'edge', 'brave'])).toEqual({ chrome: NOT, edge: SET_UP, brave: SET_UP })
    s.on.delete('edge')
    fireEvent.focus(window)
    await waitFor(() => expect(cell('edge', 2)).toBe('Not set up'))
  })

  it('a paired extension counts for its own browser only, by id', async () => {
    shell(['chrome', 'brave'], [client('brave')])
    await renderWith(<BrowserIntegrationPanel />)
    expect(await states(['chrome', 'brave'])).toEqual({ chrome: SET_UP, brave: CONNECTED })
    expect(within(row('brave')).queryByRole('button', { name: /^Connect/ })).toBeNull()
  })

  it('an action disables only its own row, and a failure changes nothing it did not do', async () => {
    shell()
    let finish: () => void = () => undefined
    ipc.handlers.set('browser_register', () => new Promise<void>((r) => (finish = r)))
    await renderWith(<BrowserIntegrationPanel />)
    await states()
    connect('chrome')
    await waitFor(() => expect((within(row('chrome')).getByRole('button', { name: 'Connect Google Chrome' }) as HTMLButtonElement).disabled).toBe(true))
    expect((within(row('brave')).getByRole('button', { name: 'Connect Brave' }) as HTMLButtonElement).disabled).toBe(false)
    // The shell never registered anything, so no row may claim it did.
    finish()
    await waitFor(() => expect((within(row('chrome')).getByRole('button', { name: 'Connect Google Chrome' }) as HTMLButtonElement).disabled).toBe(false))
    expect(cell('chrome', 2)).toBe('Not set up')

    ipc.handlers.set('browser_register', () => Promise.reject({ kind: 'registration', message: 'denied' }))
    connect('brave')
    await screen.findByRole('alert')
    expect((await states(['brave'])).brave).toBe(NOT)
    expect(ipc.called('browser_install_extension')).toEqual([{ browser: 'chrome' }])
  })
})

describe('Connect finishes by itself', () => {
  it('shows the one manual step, then turns Connected when the extension pairs', async () => {
    const s = shell()
    await renderWith(<BrowserIntegrationPanel />)
    await states()
    connect('edge')
    const guide = await screen.findByRole('note', { name: 'Add the VoltGet extension to Microsoft Edge' })
    expect(within(guide).getByText('edge://extensions')).toBeTruthy()
    expect(guide.textContent).toContain('Developer mode')
    // The extension starts and asks to pair: the row says so and where.
    s.pending = [{ pairing_id: 'p1', code: '1234', browser: 'edge', browser_version: '140', extension_id: 'x', expires_in_secs: 60 }]
    act(() => ipc.emit('voltget://browser_pairing_requested', { event: 'x', data: s.pending[0] }))
    await waitFor(() => expect(cell('edge', 1)).toBe('Connecting…'))
    expect(screen.getByText(/approve it in the VoltGet window/)).toBeTruthy()
    // Approved in the main window: Connected, and the steps are gone.
    s.pending = []
    s.clients = [client('edge')]
    act(() => ipc.emit('voltget://browser_clients_changed', null))
    await waitFor(() => expect(cell('edge', 3)).toBe('Connected ✓'))
    expect((await states(['edge'])).edge).toBe(CONNECTED)
    expect(screen.queryByRole('note', { name: /Microsoft Edge/ })).toBeNull()
  })

  it('Firefox gets its own steps', async () => {
    shell()
    await renderWith(<BrowserIntegrationPanel />)
    await states()
    connect('firefox')
    const guide = await screen.findByRole('note', { name: 'Add the VoltGet extension to Firefox' })
    expect(within(guide).getByText('about:debugging#/runtime/this-firefox')).toBeTruthy()
    expect(guide.textContent).toContain('Load Temporary Add-on')
  })

  it('a Connect asked for by the first-launch card starts once the rows are known', async () => {
    shell()
    await renderWith(<BrowserIntegrationPanel autoConnect="brave" />)
    await waitFor(() => expect(ipc.called('browser_install_extension')).toEqual([{ browser: 'brave' }]))
    expect(ipc.called('browser_register')).toEqual([{ browsers: ['brave'] }])
  })
})

describe('Browser Integration › repair and which browsers', () => {
  it('a registration that no longer fits says so, and Repair sets it up again', async () => {
    shell(['chrome', 'edge'])
    ipc.handlers.set('browser_integration_status', () =>
      ALL.map((browser) => ({
        browser,
        registered: browser === 'chrome' || browser === 'edge',
        host_installed: true,
        browser_installed: browser !== 'firefox',
        health: browser === 'edge' ? 'host_missing' : browser === 'chrome' ? 'ready' : 'absent',
        verified: browser !== 'opera' && browser !== 'vivaldi'
      }))
    )
    await renderWith(<BrowserIntegrationPanel />)
    await waitFor(() => expect(cell('edge', 3)).toBe('Needs repair'))
    expect(cell('edge', 2)).toBe('Repair required')
    expect(cell('chrome', 3)).toBe('Extension missing')
    fireEvent.click(within(row('edge')).getByRole('button', { name: 'Repair' }))
    await waitFor(() => expect(ipc.called('browser_register')).toEqual([{ browsers: ['edge'] }]))
  })

  it('only browsers on this PC get rows; the others are named once', async () => {
    shell([], [], ['chrome', 'edge'])
    await renderWith(<BrowserIntegrationPanel />)
    await states(['chrome', 'edge'])
    expect(row('firefox')).toBeNull()
    expect(screen.getByText('Not found on this PC: Brave, Firefox, Opera, Vivaldi')).toBeTruthy()
  })

  it('untested browsers are offered, and say so', async () => {
    shell()
    await renderWith(<BrowserIntegrationPanel />)
    await states()
    expect(within(row('opera')).getByText('Untested')).toBeTruthy()
    expect(within(row('chrome')).queryByText('Untested')).toBeNull()
  })

  it('Repair All asks the shell and says what it set up', async () => {
    shell(['chrome'])
    ipc.handlers.set('browser_repair_all', () => ['chrome', 'edge', 'firefox'])
    await renderWith(<BrowserIntegrationPanel />)
    await states()
    fireEvent.click(screen.getByRole('button', { name: 'Repair All' }))
    expect(await screen.findByText('Set up again for Google Chrome, Microsoft Edge, Firefox.')).toBeTruthy()
    expect(ipc.called('browser_repair_all')).toHaveLength(1)
  })

  it('turning a browser off keeps the rest of the policy', async () => {
    shell()
    ipc.handlers.set('browser_policy', () => ({ allow_private: true, refused_browsers: ['firefox'] }))
    await renderWith(<BrowserIntegrationPanel part="policy" />)
    const group = await screen.findByRole('group', { name: 'Take downloads from these browsers' })
    await waitFor(() => expect((within(group).getByLabelText('Firefox') as HTMLInputElement).checked).toBe(false))
    fireEvent.click(within(group).getByLabelText('Brave'))
    await waitFor(() => expect(ipc.called('browser_set_policy')).toHaveLength(1))
    expect(ipc.called('browser_set_policy')[0]).toEqual({ policy: { allow_private: true, refused_browsers: ['firefox', 'brave'] } })
  })

  it('a connected browser shows what its extension may not do', async () => {
    const c: ConnectedBrowser = { ...client('chrome'), browser_version: '153.0', state: { incognito_allowed: false, host_access: false, file_urls_allowed: null } }
    shell(['chrome'], [c])
    await renderWith(<BrowserIntegrationPanel />)
    expect(await screen.findByText('Not allowed in private windows')).toBeTruthy()
    expect(screen.getByText(/No access to websites/)).toBeTruthy()
  })

  it('Open extension folder asks the shell', async () => {
    shell()
    await renderWith(<BrowserIntegrationPanel />)
    fireEvent.click(await screen.findByRole('button', { name: 'Open extension folder' }))
    await waitFor(() => expect(ipc.called('browser_open_extension_folder')).toHaveLength(1))
  })
})

describe('the row model', () => {
  const st = (browser: TargetBrowser, o: Partial<IntegrationStatus> = {}): IntegrationStatus => ({ browser, registered: false, host_installed: true, browser_installed: true, health: 'absent', verified: true, ...o })
  it('reads each browser from its own facts', () => {
    const rows = browserRows(
      [st('chrome', { registered: true, health: 'ready' }), st('edge', { registered: true, health: 'other_host' }), st('brave', { removed: true }), st('firefox', { browser_installed: false }), st('opera', { verified: false })],
      [client('chrome')],
      [],
      new Set(['opera'])
    )
    expect(rows.map((r) => [r.browser, r.extension, r.host, r.status])).toEqual([
      ['chrome', 'connected', 'configured', 'connected'],
      ['edge', 'missing', 'repair', 'repair'],
      ['brave', 'missing', 'removed', 'removed'],
      ['opera', 'waiting', 'missing', 'notSetUp']
    ])
    expect(absentBrowsers([st('firefox', { browser_installed: false }), st('chrome')])).toEqual(['firefox'])
  })
})

describe('the first-launch card', () => {
  const status = (browser: TargetBrowser, registered: boolean): IntegrationStatus => ({ browser, registered, host_installed: true, browser_installed: true, health: registered ? 'ready' : 'absent', verified: true })
  const partial = summarizeBrowsers([status('chrome', true), status('edge', false)], [client('chrome')], 0)

  it('asks while a browser is not connected, and not while snoozed or when all are', () => {
    expect(cardWanted(partial, 0, 1000)).toBe(true)
    expect(cardWanted(partial, 2000, 1000)).toBe(false)
    expect(cardWanted(summarizeBrowsers([status('chrome', true)], [client('chrome')], 0), 0, 1000)).toBe(false)
    // A browser the user removed is not asked about.
    expect(cardWanted(summarizeBrowsers([status('chrome', true), { ...status('edge', false), removed: true }], [client('chrome')], 0), 0, 1000)).toBe(false)
  })

  it('lists each browser, and Connect or Remind me later answer', async () => {
    const asked: TargetBrowser[] = []
    let later = 0
    await renderWith(<BrowserSetupCard summary={partial} onConnect={(b) => asked.push(b)} onLater={() => later++} />)
    const card = screen.getByRole('region', { name: 'Complete browser integration' })
    expect(within(card).getByText('Google Chrome').parentElement?.textContent).toContain('Connected')
    fireEvent.click(within(card).getByRole('button', { name: 'Connect Microsoft Edge' }))
    expect(asked).toEqual(['edge'])
    fireEvent.click(within(card).getAllByRole('button', { name: 'Remind me later' })[1])
    expect(later).toBe(1)
  })

  it('in the main window, Connect opens Browser Integration for that browser and Later snoozes it', async () => {
    shell(['chrome'], [client('chrome')], ['chrome', 'edge'])
    await renderWith(<MainWindow />, { view: view([item({ id: 1, name: 'a.bin', state: 'paused' })]) })
    const card = await screen.findByRole('region', { name: 'Complete browser integration' })
    fireEvent.click(within(card).getByRole('button', { name: 'Connect Microsoft Edge' }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'browser', args: { connect: 'edge' } } }))
    const before = Math.floor(Date.now() / 1000)
    fireEvent.click(within(card).getAllByRole('button', { name: 'Remind me later' })[1])
    await waitFor(() => expect(screen.queryByRole('region', { name: 'Complete browser integration' })).toBeNull())
    const saved = ipc.called('ui_prefs_set').map((c) => (c.patch as { browserCardSnoozedUntil?: number }).browserCardSnoozedUntil).filter(Boolean)
    expect(saved.at(-1)).toBeGreaterThanOrEqual(before + SNOOZE_SECONDS)
  })
})
