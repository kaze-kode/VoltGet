// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The desktop productization pass: one home for each thing and one name for
 * each action — the Downloads menu's order, transfer status apart from the
 * scan's answer, Properties' tabs, Browser Integration's two owners, Options
 * grouped, Scheduler and Queue Manager, Insights' dashboard, and the Guide.
 */
import { beforeAll, describe, expect, it, vi } from 'vitest'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { loadMessages, makeI18n, type T } from '../i18n'
import { MainWindow } from '../main/MainWindow'
import { COLUMNS } from '../model/columns'
import { securityOf, transferStatusOf } from '../model/status'
import { tabsFor, PropertiesWindow } from '../windows/PropertiesWindow'
import { BrowserIntegrationPanel } from '../windows/OptionsPanels'
import { OptionsWindow } from '../windows/OptionsWindow'
import { QueuesWindow } from '../windows/QueuesWindow'
import { SchedulerWindow } from '../windows/SchedulerWindow'
import { InsightsWindow } from '../windows/InsightsWindow'
import { HelpWindow } from '../windows/HelpWindow'
import { ALL_ARTICLES, blocks, bodyKey, searchArticles, titleKey } from '../help/articles'
import { supportText, systemFacts } from '../help/support'
import { TOOLBAR_KEY, TOOLBAR_KEY_V1, TOOLBAR_KEY_V2, TOOLBAR_KEY_V3, TOOLBAR_KEY_V4, TOOLBAR_KEYS } from '../main/Toolbar'
import type { DownloadItem } from '../tauri/store'

const unverified = (id: number, name: string): DownloadItem =>
  item({ id, name, state: 'completed', done: 1000, scan: { state: 'failed', extracted: null } as DownloadItem['scan'] })

let enT: T
beforeAll(async () => {
  enT = makeI18n('en', await loadMessages('en')).t
})

/** Menu entries of any kind (item, checkbox, submenu), in order. */
const entries = (root: ParentNode = document): HTMLElement[] => Array.from(root.querySelectorAll<HTMLElement>('[role^="menuitem"]'))
const entry = (root: ParentNode, name: RegExp): HTMLElement => entries(root).find((m) => name.test(m.textContent?.replace(/\s+/g, ' ').trim() ?? ''))!
const menuLabels = (): string[] => entries().map((m) => m.textContent?.trim() ?? '')

describe('the Downloads menu', () => {
  it('goes by intent, and the three that discard something come last, marked as such', async () => {
    await renderWith(<MainWindow />, { view: view([item({ id: 1, name: 'a.iso', state: 'paused', done: 10 })]) })
    await screen.findByText('a.iso')
    fireEvent.mouseDown(screen.getByRole('menuitem', { name: 'Downloads' }))
    const menu = await screen.findByRole('menu')
    const labels = entries(menu).map((m) => m.textContent?.replace(/\s+/g, ' ').trim() ?? '')
    expect(labels.slice(0, 3)).toEqual(['Resume', 'Pause', 'Retry Now'])
    expect(labels.slice(-3).map((l) => l.replace(/(Shift\+)?Delete$/, '').trim())).toEqual(['Cancel Download', 'Cancel All…', 'Remove and Delete File…'])
    // List management just above them: Remove, then the whole list's cleanup.
    const remove = labels.findIndex((l) => l.startsWith('Remove') && !l.includes('Delete File') && !l.includes('Completed'))
    expect(labels[remove + 1]).toBe('Remove Completed from List')
    for (const name of [/^Cancel Download/, /^Cancel All/, /^Remove and Delete File/]) expect(entry(menu, name).className).toContain('danger')
    expect(entry(menu, /^Remove(Delete)?$/).className).not.toContain('danger')
  })

  it('the context menu ends the same way', async () => {
    await renderWith(<MainWindow />, { view: view([item({ id: 1, name: 'a.iso', state: 'paused', done: 10 })]) })
    const row = (await screen.findByText('a.iso')).closest('[role="row"]') as HTMLElement
    fireEvent.contextMenu(row)
    await screen.findByRole('menuitem', { name: /^Properties/ })
    const labels = menuLabels().filter((l) => !['File', 'Edit', 'Downloads', 'View', 'Tools', 'Help'].includes(l))
    expect(labels.slice(-2).map((l) => l.replace(/(Shift\+)?Delete$/, '').trim())).toEqual(['Cancel Download', 'Remove and Delete File…'])
  })
})

describe('transfer status and the scan are two questions', () => {
  it('a finished download the scan could not vouch for is Completed, with Not verified beside it', async () => {
    const d = unverified(1, 'done.zip')
    expect(transferStatusOf(d)).toBe('completed')
    expect(securityOf(d)).toBe('scanUnverified')
    const status = COLUMNS.find((c) => c.id === 'status')!
    expect(status.text!(d, { t: enT } as never)).toBe('Completed · Not verified')
    await renderWith(<MainWindow />, { view: view([d]) })
    const cell = (await screen.findByText('done.zip')).closest('[role="row"]')!.querySelector('.cell.status') as HTMLElement
    expect(cell.querySelector('.truncate')?.textContent).toBe('Completed')
    expect(cell.querySelector('.sec-badge')?.textContent).toBe('Not verified')
  })

  it('a clean or unscanned download shows no second answer', () => {
    expect(securityOf(item({ id: 1, state: 'completed', done: 1000 }))).toBeNull()
    expect(securityOf(item({ id: 2, state: 'completed', done: 1000, scan: { state: 'clean', extracted: null } as DownloadItem['scan'] }))).toBeNull()
  })

  it('Properties heads with Completed and holds the scan in Security & Content', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 1, args: null }
    ipc.handlers.set('get_download', () => ({ summary: {}, per_interface: [], checksum: null }))
    await renderWith(<PropertiesWindow />, { view: view([unverified(1, 'done.zip')]) })
    expect((await screen.findByText('done.zip', { selector: '.props-name' })).closest('.props-head')?.textContent).toContain('Completed')
    fireEvent.click(screen.getByRole('tab', { name: 'Security & Content' }))
    expect(await screen.findByText('No checksum was given for this download.')).toBeTruthy()
    delete window.__VOLTGET_WINDOW__
  })
})

describe('Properties tabs', () => {
  it('a plain file has Sources & Mirrors and no separate Origin; a stream has Origin', () => {
    const file = tabsFor(item({ id: 1, protocol: 'https' })).map((x) => enT(x.label))
    expect(file).toContain('Sources & Mirrors')
    expect(file).not.toContain('Origin')
    expect(file).not.toContain('Log')
    const stream = tabsFor(item({ id: 2, protocol: 'media' })).map((x) => enT(x.label))
    expect(stream).toContain('Origin')
    expect(stream).not.toContain('Sources & Mirrors')
  })
})

describe('Browser Integration has two owners', () => {
  const shell = (): void => {
    ipc.handlers.set('browser_integration_status', () => [])
    ipc.handlers.set('browser_clients', () => [])
    ipc.handlers.set('browser_pending_pairings', () => [])
    ipc.handlers.set('browser_policy', () => ({ allow_private: false, refused_browsers: [] }))
    ipc.handlers.set('browser_trusted_http_sites', () => [])
  }

  it('the window is setup and health: browsers and connections, no policy', async () => {
    shell()
    await renderWith(<BrowserIntegrationPanel />)
    expect(await screen.findByRole('table', { name: 'Browsers' })).toBeTruthy()
    expect(screen.queryByRole('group', { name: 'Take downloads from these browsers' })).toBeNull()
  })

  it('Options is policy: what VoltGet accepts, and a way to the window, no setup table', async () => {
    shell()
    await renderWith(<BrowserIntegrationPanel part="policy" />)
    expect(await screen.findByRole('group', { name: 'Take downloads from these browsers' })).toBeTruthy()
    expect(screen.queryByRole('table', { name: 'Browsers' })).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: 'Open Browser Integration' }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'browser' } }))
  })
})

describe('Options', () => {
  it('groups its pages by task, and the layout resets are part of General', async () => {
    await renderWith(<OptionsWindow />, { view: view([]) })
    const nav = await screen.findByRole('navigation', { name: 'Options' })
    const groups = within(nav).getAllByRole('group').map((g) => g.getAttribute('aria-labelledby') && document.getElementById(g.getAttribute('aria-labelledby')!)?.textContent)
    expect(groups).toEqual(['General', 'Downloads & files', 'Network', 'Sources', 'Cloud & services', 'Automation', 'Privacy & data'])
    expect(within(nav).queryByRole('button', { name: 'Interface' })).toBeNull()
    expect(screen.getByRole('button', { name: 'Reset Toolbar' })).toBeTruthy()
    expect(within(nav).queryByRole('button', { name: 'Advanced' })).toBeNull()
    expect(within(nav).getByRole('button', { name: 'General' }).getAttribute('aria-current')).toBe('page')
  })

  it('Reset Toolbar forgets every saved version of it, so the default comes back', async () => {
    expect(TOOLBAR_KEYS).toEqual([TOOLBAR_KEY, TOOLBAR_KEY_V4, TOOLBAR_KEY_V3, TOOLBAR_KEY_V2, TOOLBAR_KEY_V1])
    expect(TOOLBAR_KEY).toBe('voltget.toolbar.v5')
    for (const k of TOOLBAR_KEYS) localStorage.setItem(k, '["add"]')
    window.__VOLTGET_WINDOW__ = { kind: 'options', download: null, args: { focus: 'advanced' } }
    await renderWith(<OptionsWindow />, { view: view([]) })
    // An old name for the page still finds it.
    fireEvent.click(await screen.findByRole('button', { name: 'Reset Toolbar' }))
    for (const k of TOOLBAR_KEYS) expect(localStorage.getItem(k)).toBeNull()
    delete window.__VOLTGET_WINDOW__
  })
})

describe('Queue Manager', () => {
  it('counts what each queue holds, as the sidebar does, and sums the selected one', async () => {
    const lib = [item({ id: 1, state: 'downloading' }), item({ id: 2, state: 'queued' }), item({ id: 3, state: 'completed', done: 1000 })]
    // Only one of them is waiting to start.
    const main = { id: 1, name: 'Main', max_active: 4, limit_bps: null, running: true, order: [2] }
    await renderWith(<QueuesWindow />, { view: view(lib, { queues: [main] }) })
    expect(await screen.findByText(/Running · 3 downloads/)).toBeTruthy()
    const summary = document.querySelector('.queue-summary') as HTMLElement
    expect(summary.textContent).toContain('1 active')
    expect(summary.textContent).toContain('1 waiting to start')
    expect(summary.textContent).toContain('Downloads at once: 4')
    expect(summary.textContent).toContain('Not scheduled')
  })
})

describe('Scheduler', () => {
  it('says there is nothing scheduled yet, with one Add Schedule, before the completion action', async () => {
    await renderWith(<SchedulerWindow />, { view: view([]) })
    expect(await screen.findByText('No scheduled actions yet.')).toBeTruthy()
    expect(screen.getAllByRole('button', { name: /Add Schedule/ })).toHaveLength(1)
    const titles = Array.from(document.querySelectorAll('.opt-title, .section-title')).map((h) => h.textContent)
    expect(titles.indexOf('Schedule')).toBeLessThan(titles.indexOf('When all downloads finish'))
  })
})

describe('Insights dashboard', () => {
  it('offers to set a quota rather than showing an empty card, and a failure can be retried', async () => {
    ipc.handlers.set('quotas', () => [])
    ipc.handlers.set('journal', (a) => ((a.query as { kinds?: string[] }).kinds?.[0] === 'failed' ? [{ seq: 1, at_ms: Date.now(), kind: 'failed', download: 7, code: 'http_404', detail: null }] : []))
    ipc.handlers.set('analytics', () => null)
    ipc.handlers.set('security_overview', () => null)
    await renderWith(<InsightsWindow />, { view: view([item({ id: 7, name: 'gone.iso', state: 'failed' })]) })
    fireEvent.click(await screen.findByRole('button', { name: 'Set a data quota' }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'options', args: { focus: 'quotas' } } }))
    fireEvent.click(await screen.findByRole('button', { name: 'Retry' }))
    await waitFor(() => expect(ipc.called('resume_download')).toEqual([{ id: 7 }]))
  })

  it('Waiting counts every download in line to start, as the sidebar does', async () => {
    ipc.handlers.set('quotas', () => [])
    ipc.handlers.set('journal', () => [])
    ipc.handlers.set('analytics', () => null)
    ipc.handlers.set('security_overview', () => null)
    const queued = [1, 2, 3].map((id) => item({ id, name: `q${id}.zip`, state: 'queued' }))
    await renderWith(<InsightsWindow />, { view: view(queued) })
    const card = await screen.findByRole('group', { name: 'Waiting' })
    expect(card.textContent).toContain('3')
  })
})

describe('the VoltGet Guide', () => {
  it('every article has a title and a body in English, and bodies parse into blocks', () => {
    for (const id of ALL_ARTICLES) {
      expect(enT(titleKey(id))).not.toBe(titleKey(id))
      expect(blocks(enT(bodyKey(id))).length).toBeGreaterThan(0)
    }
    expect(blocks('Intro\n\n§ Head\n1. one\n2. two\n\n- a\n- b')).toEqual([
      { kind: 'p', text: 'Intro' },
      { kind: 'h', text: 'Head' },
      { kind: 'ol', items: ['one', 'two'] },
      { kind: 'ul', items: ['a', 'b'] }
    ])
  })

  it('the Help Center lists Cloud Export under Features, found by search, with the way to the Cloud page (GUI-110)', async () => {
    expect(searchArticles('cloud', enT)[0]).toBe('cloud')
    window.__VOLTGET_WINDOW__ = { kind: 'help', download: null, args: { article: 'cloud' } }
    await renderWith(<HelpWindow />, { view: view([]) })
    expect(await screen.findByRole('heading', { level: 1, name: 'Cloud Export' })).toBeTruthy()
    // It says what removing a service does, and where the rest is said.
    expect(document.body.textContent).toContain('the removal dialog says if anything is left to do there')
    fireEvent.click(screen.getByRole('button', { name: 'Open Cloud' }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'options', args: { focus: 'cloud' } } }))
    delete window.__VOLTGET_WINDOW__
  })

  it('search finds by title first, then by what an article says', () => {
    const r = searchArticles('proxy', enT)
    expect(r.slice(0, 2).sort()).toEqual(['proxy', 'tProxy'])
    expect(searchArticles('hibernate', enT)).toContain('queues')
    expect(searchArticles('zzzz', enT)).toEqual([])
  })

  it('opens the article it was asked for, searches, and offers the way to the window it is about', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'help', download: null, args: { article: 'tBrowser' } }
    await renderWith(<HelpWindow />, { view: view([]) })
    expect(await screen.findByRole('heading', { level: 1, name: 'The browser extension is not connected' })).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Open Browser Integration' }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'browser' } }))
    fireEvent.change(screen.getByRole('searchbox', { name: 'Search help' }), { target: { value: 'seeding' } })
    fireEvent.click(await screen.findByRole('button', { name: 'Torrents & media' }))
    expect(await screen.findByRole('heading', { level: 1, name: 'Torrents & media' })).toBeTruthy()
    delete window.__VOLTGET_WINDOW__
  })

  it('survives a scrollTo that returns a promise, as Chromium’s now does', async () => {
    const was = Element.prototype.scrollTo
    Element.prototype.scrollTo = function () {
      return Promise.resolve()
    } as unknown as typeof Element.prototype.scrollTo
    try {
      window.__VOLTGET_WINDOW__ = { kind: 'help', download: null, args: { article: 'boost' } }
      await renderWith(<HelpWindow />, { view: view([]) })
      fireEvent.click(await screen.findByRole('button', { name: 'Queues & Scheduler' }))
      expect(await screen.findByRole('heading', { level: 1, name: 'Queues & Scheduler' })).toBeTruthy()
    } finally {
      Element.prototype.scrollTo = was
      delete window.__VOLTGET_WINDOW__
    }
  })

  it('the Help menu opens the Guide at the article chosen', async () => {
    await renderWith(<MainWindow />, { view: view([]) })
    fireEvent.mouseDown(screen.getByRole('menuitem', { name: 'Help' }))
    for (const name of ['VoltGet Guide', 'Getting Started', 'How VoltGet Works', 'Keyboard Shortcuts', 'Troubleshooting', 'Copy Support Information', 'About VoltGet']) {
      expect(entry(document, new RegExp('^' + name))).toBeTruthy()
    }
    fireEvent.click(screen.getByRole('menuitem', { name: 'How VoltGet Works' }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'help', args: { article: 'howItWorks' } } }))
  })
})

describe('support information', () => {
  it('says what support needs and nothing private', () => {
    const secret = item({ id: 1, name: 'payroll-2026.xlsx', url: 'https://user:pw@intranet.example/payroll?token=abc', destination: 'C:\\Users\\me\\payroll.xlsx', state: 'failed' })
    const text = supportText({
      version: '0.1.0',
      channel: 'release',
      system: { os: 'Windows 11', arch: 'x64' },
      language: 'en',
      detailLevel: 'advanced',
      contract: 3,
      downloads: [secret, item({ id: 2, state: 'completed', done: 1000 })],
      browsers: '1/2 connected (chrome connected, edge ready)',
      proxy: true,
      quotas: 0,
      recentErrors: ['http_404', 'server said: https://intranet.example/payroll failed']
    })
    expect(text).toContain('Version: 0.1.0 (release)')
    expect(text).toContain('Windows: Windows 11 x64')
    expect(text).toContain('Downloads: 2 (completed 1, failed 1)')
    expect(text).toContain('Proxy: set')
    expect(text).toContain('Recent error codes: http_404')
    for (const leak of ['payroll', 'intranet', 'token', 'pw@', 'C:\\Users']) expect(text).not.toContain(leak)
  })

  it('reads Windows 11 and the architecture from client hints, and does not guess without them', async () => {
    const hints = { userAgentData: { getHighEntropyValues: vi.fn(async () => ({ platformVersion: '15.0.0', architecture: 'x86', bitness: '64' })) } } as unknown as Navigator
    expect(await systemFacts(hints)).toEqual({ os: 'Windows 11', arch: 'x64' })
    expect(await systemFacts({} as Navigator)).toEqual({ os: 'Windows', arch: '' })
  })
})

describe('search', () => {
  it('the field says what it searches, briefly', async () => {
    await renderWith(<MainWindow />, { view: view([]) })
    expect((screen.getByRole('searchbox') as HTMLInputElement).placeholder).toBe('Search downloads')
  })
})
