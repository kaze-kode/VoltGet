// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Phase 4 · Settings maturity (audit §15 S-1…S-8, register GUI-071/073…091
 * and the Phase 3 follow-ups P4-F1/F2). Each test names the register item it
 * holds to.
 */
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import { ipc, windowApi } from './setup'
import { item, renderWith, view } from './harness'
import { OptionsWindow } from '../windows/OptionsWindow'
import { CategoriesPanel, ClipboardSection, ConnectionsPanel, DownloadsPanel, exclusionEntries, NetworksPanel, PrivacyPanel, ProxyPanel, BrowserIntegrationPanel, TorrentsPanel, utf8Length } from '../windows/OptionsPanels'
import { searchSettings } from '../windows/optionsIndex'
import { EMPTY_VIEW, type CoreView } from '../tauri/store'
import type { CoreInterface } from '../tauri/contract'
import { makeI18n, loadMessages } from '../i18n'
import { GeneralPanel } from '../windows/OptionsPanels'
import { DataPanel } from '../windows/PlatformPanels'

afterEach(() => {
  delete window.__VOLTGET_WINDOW__
})

const settings = (extra: Partial<typeof EMPTY_VIEW.settings>) => ({ ...EMPTY_VIEW.settings, ...extra })
const savedProxy = { kind: 'http' as const, host: 'proxy.lan', port: 3128, username: 'me', has_password: false }
const at = (focus: string): void => {
  window.__VOLTGET_WINDOW__ = { kind: 'options', download: null, args: { focus } }
}

describe('S-1 a draft is never lost without asking (GUI-073)', () => {
  it('Escape on a typed proxy asks; Keep Editing keeps it', async () => {
    at('proxy')
    await renderWith(<OptionsWindow />, { view: view([], { settings: settings({ proxy: savedProxy }) }) })
    const host = screen.getByLabelText('Host') as HTMLInputElement
    fireEvent.change(host, { target: { value: 'other.lan' } })
    expect(screen.getByText('Unsaved changes')).toBeTruthy()
    fireEvent.keyDown(host, { key: 'Escape' })
    const dialog = await screen.findByRole('alertdialog', { name: 'Discard what you typed?' })
    fireEvent.click(within(dialog).getByRole('button', { name: 'Keep Editing' }))
    await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull())
    expect(windowApi.close).not.toHaveBeenCalled()
    expect(host.value).toBe('other.lan')
  })

  it('Close with a draft asks too; a clean window closes at once', async () => {
    at('proxy')
    const r = await renderWith(<OptionsWindow />, { view: view([], { settings: settings({ proxy: savedProxy }) }) })
    const footer = (): HTMLElement => document.querySelector('.tool-buttons') as HTMLElement
    fireEvent.click(within(footer()).getByRole('button', { name: 'Close' }))
    await waitFor(() => expect(windowApi.close).toHaveBeenCalledTimes(1))
    r.unmount()
    windowApi.close.mockClear()
    at('proxy')
    await renderWith(<OptionsWindow />, { view: view([], { settings: settings({ proxy: savedProxy }) }) })
    fireEvent.change(screen.getByLabelText('Host'), { target: { value: 'other.lan' } })
    fireEvent.click(within(footer()).getByRole('button', { name: 'Close' }))
    fireEvent.click(within(await screen.findByRole('alertdialog')).getByRole('button', { name: 'Discard' }))
    await waitFor(() => expect(windowApi.close).toHaveBeenCalledTimes(1))
  })

  it('switching page with a draft asks; Discard switches, and nothing was saved', async () => {
    at('proxy')
    await renderWith(<OptionsWindow />, { view: view([], { settings: settings({ proxy: savedProxy }) }) })
    fireEvent.change(screen.getByLabelText('Host'), { target: { value: 'other.lan' } })
    const nav = screen.getByRole('navigation', { name: 'Options' })
    fireEvent.click(within(nav).getByRole('button', { name: 'General' }))
    const dialog = await screen.findByRole('alertdialog', { name: 'Leave this page?' })
    fireEvent.click(within(dialog).getByRole('button', { name: 'Keep Editing' }))
    await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull())
    expect(within(nav).getByRole('button', { name: 'Proxy' }).getAttribute('aria-current')).toBe('page')
    fireEvent.click(within(nav).getByRole('button', { name: 'General' }))
    fireEvent.click(within(await screen.findByRole('alertdialog')).getByRole('button', { name: 'Discard' }))
    await waitFor(() => expect(within(nav).getByRole('button', { name: 'General' }).getAttribute('aria-current')).toBe('page'))
    expect(ipc.called('set_proxy')).toEqual([])
  })

  it('the footer says the rule as it is, not that everything applies at once', async () => {
    await renderWith(<OptionsWindow />, { view: view([]) })
    expect(screen.getByText(/A form with its own Save button keeps your changes until you save/)).toBeTruthy()
    expect(screen.queryByText('Changes are applied immediately.')).toBeNull()
  })
})

describe('S-2 a resync never wipes a draft (GUI-074)', () => {
  it('a typed folder and a typed proxy survive snapshots from running downloads', async () => {
    const r = await renderWith(<DownloadsPanel />, { view: view([], { settings: settings({ download_dir: 'C:\\dl' }) }) })
    const folder = screen.getByLabelText('Download folder') as HTMLInputElement
    fireEvent.change(folder, { target: { value: 'D:\\new' } })
    for (let i = 0; i < 5; i++) act(() => r.store.set({ ...view([], { settings: settings({ download_dir: 'C:\\dl' }) }), structure: i + 10 }))
    expect(folder.value).toBe('D:\\new')
    // A real change of the saved folder elsewhere still reaches an untouched form.
    r.unmount()
    const r2 = await renderWith(<DownloadsPanel />, { view: view([], { settings: settings({ download_dir: 'C:\\dl' }) }) })
    act(() => r2.store.set(view([], { settings: settings({ download_dir: 'E:\\moved' }) })))
    await waitFor(() => expect((screen.getByLabelText('Download folder') as HTMLInputElement).value).toBe('E:\\moved'))
  })

  it('a retention edit survives 30 s of snapshots from downloads completing every 2 s, and Save sends it', async () => {
    ipc.handlers.set('set_journal_retention', () => null)
    const saved = { max_days: 90, max_bytes: 64 * 1024 * 1024 }
    const at = (n: number): CoreView =>
      view(Array.from({ length: n }, (_, i) => item({ id: i + 1, name: `f${i}.zip`, state: 'completed' })), { settings: settings({ journal: saved } as never) })
    const r = await renderWith(<DataPanel />, { view: at(0) })
    const days = (await screen.findByLabelText('Days')) as HTMLInputElement
    const mb = screen.getByLabelText('Size (MB)') as HTMLInputElement
    fireEvent.change(days, { target: { value: '14' } })
    fireEvent.change(mb, { target: { value: '200' } })
    // One download completes every 2 s for 30 s: fifteen snapshots.
    for (let n = 1; n <= 15; n++) {
      act(() => r.store.set({ ...at(n), structure: 100 + n }))
      await new Promise((res) => setTimeout(res, 0))
    }
    expect(days.value).toBe('14')
    expect(mb.value).toBe('200')
    fireEvent.click(within(days.closest('.field-pair') as HTMLElement).getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(ipc.called('set_journal_retention')).toEqual([{ retention: { max_days: 14, max_bytes: 200 * 1024 * 1024 } }]))
  })

  it('the proxy form keeps what is typed across a snapshot of the same proxy', async () => {
    const r = await renderWith(<ProxyPanel />, { view: view([], { settings: settings({ proxy: savedProxy }) }) })
    fireEvent.change(screen.getByLabelText('Host'), { target: { value: 'typed.lan' } })
    act(() => r.store.set(view([], { settings: settings({ proxy: { ...savedProxy } }) })))
    expect((screen.getByLabelText('Host') as HTMLInputElement).value).toBe('typed.lan')
  })
})

describe('S-3 settings that could not be read are never shown as defaults (GUI-075)', () => {
  it('shows the reason and Retry, and no control to edit', async () => {
    const failed: CoreView = { ...EMPTY_VIEW, ready: false, error: 'the Core is busy' }
    await renderWith(<OptionsWindow />, { view: failed })
    expect(screen.getByRole('alert').textContent).toMatch(/could not read its settings/)
    expect(screen.getByText('the Core is busy')).toBeTruthy()
    expect(screen.getByRole('button', { name: 'Retry' })).toBeTruthy()
    expect(document.querySelectorAll('.tool-body input, .tool-body select, .tool-body textarea')).toHaveLength(0)
  })
})

describe('S-4 two quick changes in one record both stay (GUI-076)', () => {
  it('scanning: the second toggle builds on the first, not on the stale snapshot', async () => {
    const scan = { enabled: true, scan_extracted: true, scanner_available: true, scanner_name: 'Microsoft Defender' }
    await renderWith(<PrivacyPanel />, { view: view([], { settings: settings({ scan } as never) }) })
    fireEvent.click(screen.getByRole('checkbox', { name: /Also scan files extracted/ }))
    fireEvent.click(screen.getByRole('checkbox', { name: /Scan downloaded files with Microsoft Defender/ }))
    await waitFor(() => expect(ipc.called('set_scan_settings')).toHaveLength(2))
    expect(ipc.called('set_scan_settings')[0]).toMatchObject({ settings: { enabled: true, scan_extracted: false } })
    expect(ipc.called('set_scan_settings')[1]).toMatchObject({ settings: { enabled: false, scan_extracted: false } })
  })
})

describe('S-5 a refused value is said at its field (GUI-080)', () => {
  it('a refused download folder: inline reason tied to the field, stored folder shown again', async () => {
    ipc.handlers.set('set_download_dir', () => Promise.reject({ kind: 'invalid', message: 'the folder must be a full path' }))
    await renderWith(<DownloadsPanel />, { view: view([], { settings: settings({ download_dir: 'C:\\dl' }) }) })
    const folder = screen.getByLabelText('Download folder') as HTMLInputElement
    fireEvent.change(folder, { target: { value: 'relative\\dir' } })
    fireEvent.blur(folder)
    await waitFor(() => expect(document.getElementById('opt-dir-error')).not.toBeNull())
    const error = document.getElementById('opt-dir-error') as HTMLElement
    expect(error.getAttribute('role')).toBe('alert')
    expect(error.textContent).not.toBe('')
    expect(folder.getAttribute('aria-describedby')).toContain('opt-dir-error')
    expect(folder.getAttribute('aria-invalid')).toBe('true')
    await waitFor(() => expect(folder.value).toBe('C:\\dl'))
  })

  it('a disabled Save says why, tied to the button', async () => {
    await renderWith(<ProxyPanel />, { view: view([]) })
    fireEvent.click(screen.getByLabelText('Use a proxy'))
    fireEvent.change(screen.getByLabelText('Host'), { target: { value: '' } })
    const save = screen.getByRole('button', { name: 'Save' }) as HTMLButtonElement
    expect(save.disabled).toBe(true)
    expect(document.getElementById(save.getAttribute('aria-describedby') ?? '')?.textContent).toBe("Enter the proxy's address to save.")
  })
})

const nic = (id: number, name: string): CoreInterface => ({
  id,
  name,
  description: name,
  kind: 'ethernet',
  is_up: true,
  usable: true,
  eligible_by_default: true,
  multiwan_eligible: true,
  ipv4: [`192.168.${id}.2`],
  ipv6: [],
  unusable_reason: null,
  metered: 'unmetered',
  link_speed_bps: null
})

describe('S-6 consequences are shown, and the last network stays (GUI-081, GUI-084)', () => {
  it('the last adapter in use cannot be unticked, and says why', async () => {
    const excluded = { allowed: [], exclude_metered: false, excluded: [12] }
    await renderWith(<NetworksPanel />, { view: view([], { interfaces: [nic(11, 'Ethernet'), nic(12, 'Wi-Fi')], settings: settings({ default_interfaces: excluded } as never) }) })
    const last = screen.getByRole('checkbox', { name: 'Use Ethernet for downloads' }) as HTMLInputElement
    expect(last.disabled).toBe(true)
    expect(document.getElementById(last.getAttribute('aria-describedby') ?? '')?.textContent).toBe('At least one network must stay in use.')
    expect((screen.getByRole('checkbox', { name: 'Use Wi-Fi for downloads' }) as HTMLInputElement).disabled).toBe(false)
  })

  it('single-connection mode keeps Networks and the ceiling in view, disabled with the reason', async () => {
    await renderWith(<NetworksPanel />, { view: view([], { interfaces: [nic(11, 'Ethernet')], settings: settings({ acceleration: 'single_connection' }) }) })
    expect(screen.getByText(/Not used while acceleration is set to one connection: such a download uses one network/)).toBeTruthy()
    expect((screen.getByLabelText('Metered networks') as HTMLSelectElement).disabled).toBe(true)
    await renderWith(<ConnectionsPanel />, { view: view([], { settings: settings({ acceleration: 'single_connection' }) }) })
    expect((screen.getByLabelText('Maximum connections per download') as HTMLSelectElement).disabled).toBe(true)
  })

  it('HTTP/3 says it is not used while a proxy is set', async () => {
    await renderWith(<ConnectionsPanel />, { view: view([], { settings: settings({ http3: true, proxy: savedProxy } as never) }) })
    expect(screen.getByText('Not used now: a proxy is set.')).toBeTruthy()
  })

  it('proxy and port changes say what they reconnect', async () => {
    await renderWith(<ProxyPanel />, { view: view([], { settings: settings({ proxy: savedProxy }) }) })
    expect(screen.queryByText(/running torrents reconnect/)).toBeNull()
    fireEvent.change(screen.getByLabelText('Port'), { target: { value: '8080' } })
    expect(screen.getByText(/running torrents reconnect/)).toBeTruthy()
  })

  it('turning the local API off asks first', async () => {
    const { LocalApiPanel } = await import('../windows/PlatformPanels')
    ipc.handlers.set('local_api_status', () => ({ enabled: true, listening: true, pipe: '\\\\.\\pipe\\voltget' }))
    await renderWith(<LocalApiPanel />)
    fireEvent.click(await screen.findByRole('checkbox', { name: /Allow the command line and scripts/ }))
    const dialog = await screen.findByRole('alertdialog', { name: 'Turn off the local API?' })
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }))
    await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull())
    expect(ipc.called('set_local_api_enabled')).toEqual([])
  })
})

describe('S-7 search finds a setting by its words and opens it (GUI-082)', () => {
  it('finds by label, help and synonym, in the reader’s language', async () => {
    const t = makeI18n('en', await loadMessages('en')).t
    const pages = (q: string): string[] => searchSettings(q, t).map((h) => h.page)
    expect(pages('speed limit')).toContain('connections')
    expect(pages('bandwidth')).toContain('connections')
    expect(pages('vpn')).toContain('networks')
    expect(pages('ntlm')).toContain('privacy')
    expect(pages('dark mode')).toContain('general')
    expect(pages('quiet')).toContain('notifications')
    expect(pages('zzzz-no-such-setting')).toEqual([])
    const fr = makeI18n('fr', await loadMessages('fr')).t
    expect(searchSettings('proxy', fr).map((h) => h.page)).toContain('proxy')
    // Accents do not matter.
    expect(searchSettings('telechargement', fr).length).toBeGreaterThan(0)
  })

  it('Enter in the search opens the page at the setting', async () => {
    await renderWith(<OptionsWindow />, { view: view([]) })
    const box = screen.getByRole('searchbox', { name: 'Search settings' })
    fireEvent.change(box, { target: { value: 'metered' } })
    const results = screen.getByRole('list', { name: 'Search results' })
    expect(within(results).getAllByRole('button').length).toBeGreaterThan(0)
    fireEvent.keyDown(box, { key: 'Enter' })
    const nav = screen.getByRole('navigation', { name: 'Options' })
    await waitFor(() => expect(within(nav).getByRole('button', { name: 'Networks' }).getAttribute('aria-current')).toBe('page'))
    expect(screen.getByLabelText('Metered networks')).toBeTruthy()
  })

  it('Escape in the search clears it rather than closing the window', async () => {
    await renderWith(<OptionsWindow />, { view: view([]) })
    const box = screen.getByRole('searchbox', { name: 'Search settings' }) as HTMLInputElement
    fireEvent.change(box, { target: { value: 'proxy' } })
    fireEvent.keyDown(box, { key: 'Escape' })
    expect(box.value).toBe('')
    expect(windowApi.close).not.toHaveBeenCalled()
  })

  it('a hit on a page above the level opens it anyway, and unfolds it', async () => {
    await renderWith(<OptionsWindow />, { view: view([]), prefs: { detailLevel: 'simple' } })
    const box = screen.getByRole('searchbox', { name: 'Search settings' })
    fireEvent.change(box, { target: { value: 'attempts' } })
    fireEvent.keyDown(box, { key: 'Enter' })
    await waitFor(() => expect(screen.getByLabelText('Attempts')).toBeTruthy())
    expect((screen.getByLabelText('Attempts').closest('details') as HTMLDetailsElement).open).toBe(true)
  })
})

describe('S-8 Simple still shows Proxy and the speed limit (GUI-086)', () => {
  it('both pages are in the list at Simple, and the list says more pages are above', async () => {
    await renderWith(<OptionsWindow />, { view: view([]), prefs: { detailLevel: 'simple' } })
    const nav = screen.getByRole('navigation', { name: 'Options' })
    expect(within(nav).getByRole('button', { name: 'Proxy' })).toBeTruthy()
    expect(within(nav).getByRole('button', { name: 'Speed & Connections' })).toBeTruthy()
    expect(within(nav).queryByRole('button', { name: 'Rules' })).toBeNull()
    expect(within(nav).getByText(/More pages at a higher level/)).toBeTruthy()
  })

  it('at Simple, Speed & Connections shows the speed limit, labelled and usable (GUI-086)', async () => {
    await renderWith(<OptionsWindow />, { view: view([]), prefs: { detailLevel: 'simple' } })
    const nav = screen.getByRole('navigation', { name: 'Options' })
    fireEvent.click(within(nav).getByRole('button', { name: 'Speed & Connections' }))
    const limit = (await screen.findByLabelText('Download speed limit')) as HTMLInputElement
    expect(limit.disabled).toBe(false)
    expect(limit.closest('[hidden]')).toBeNull()
  })

  it('the detail level help says what Simple folds away', async () => {
    await renderWith(<GeneralPanel />)
    expect(screen.getByText(/Simple folds finer settings away/)).toBeTruthy()
  })
})

describe('consequences said at the control (GUI-081)', () => {
  const described = (el: HTMLElement): string =>
    (el.getAttribute('aria-describedby') ?? '')
      .split(/\s+/)
      .filter(Boolean)
      .map((id) => document.getElementById(id)?.textContent ?? '')
      .join(' ')

  it('a new download folder applies from now on; saved files stay', async () => {
    await renderWith(<DownloadsPanel />, { view: view([]) })
    expect(described(screen.getByLabelText('Download folder'))).toContain('A new folder applies to downloads added from now on; saved files stay where they are.')
  })

  it('the torrent port and encryption say they reconnect running torrents', async () => {
    await renderWith(<TorrentsPanel />, { view: view([]) })
    expect(described(screen.getByLabelText('Listening port'))).toContain('Changing it reconnects running torrents.')
    expect(described(screen.getByLabelText('Encryption'))).toContain('Changing it reconnects running torrents.')
  })
})

describe('which limit applies, said with the live values (GUI-083)', () => {
  const at = (max: number | null, main: number): CoreView =>
    view([], { settings: settings({ max_active_downloads: max } as never), queues: [{ id: 1, name: 'Main', max_active: main, limit_bps: null, running: true, order: [] }] } as never)

  it('the overall maximum and the Main queue, as they are now, and as they change', async () => {
    const r = await renderWith(<ConnectionsPanel />, { view: at(4, 6) })
    expect(await screen.findByText('Now: up to 4 downloads at once in all, 4 of them from the Main queue.', { exact: false })).toBeTruthy()
    act(() => r.store.set({ ...at(10, 6), structure: 51 }))
    expect(await screen.findByText('Now: up to 10 downloads at once in all, 6 of them from the Main queue.', { exact: false })).toBeTruthy()
    act(() => r.store.set({ ...at(null, 3), structure: 52 }))
    expect(await screen.findByText('Now: no overall maximum; the Main queue runs up to 3 at once.', { exact: false })).toBeTruthy()
  })
})

describe('preferences and clipboard exclusions (GUI-077)', () => {
  it('a preference the shell refused is said, and the stored value shown again', async () => {
    ipc.handlers.set('ui_prefs_set', () => Promise.reject(new Error('disk full')))
    ipc.handlers.set('ui_prefs_get', () => ({ clipboardMonitor: true }))
    await renderWith(<ClipboardSection />)
    const box = screen.getByRole('checkbox', { name: /Monitor clipboard/ }) as HTMLInputElement
    fireEvent.click(box)
    expect(await screen.findByText(/That change could not be saved/)).toBeTruthy()
    await waitFor(() => expect(box.checked).toBe(true))
  })

  it('entries are limited by bytes, as the shell keeps them, and what is dropped is said', async () => {
    const cyrillic = 'з'.repeat(70)
    expect(utf8Length(cyrillic)).toBe(140)
    expect(exclusionEntries(`${cyrillic}\nok.example`)).toEqual({ kept: ['ok.example'], tooLong: [cyrillic], tooMany: 0 })
    await renderWith(<ClipboardSection />)
    const hosts = screen.getByLabelText('Domains and hosts')
    fireEvent.change(hosts, { target: { value: `${cyrillic}\nok.example` } })
    fireEvent.blur(hosts)
    await waitFor(() => expect(ipc.called('ui_prefs_set')).toContainEqual({ patch: { clipboardExcludeHosts: ['ok.example'] } }))
    expect(screen.getByText('Not kept, longer than 128 bytes: 1.')).toBeTruthy()
  })
})

describe('All in subfolders names what it changes and applies wholly (GUI-079)', () => {
  const cats = [
    { id: 'video', name: 'Video', extensions: ['mkv'], mime_prefixes: [], folder: 'My Films', builtin: true, default_folder: 'Video' },
    { id: 'documents', name: 'Documents', extensions: ['pdf'], mime_prefixes: [], folder: null, builtin: true, default_folder: 'Documents' },
    { id: 'archives', name: 'Archives', extensions: ['zip'], mime_prefixes: [], folder: 'Archives', builtin: true, default_folder: 'Archives' }
  ]

  it('lists the categories and their custom folders before anything changes; Cancel changes nothing', async () => {
    await renderWith(<CategoriesPanel />, { view: view([], { categories: cats }) })
    fireEvent.click(screen.getByRole('button', { name: 'Use a Subfolder for Each Category' }))
    const dialog = await screen.findByRole('alertdialog', { name: 'Put every category in its own subfolder?' })
    expect(dialog.textContent).toMatch(/Video, Documents/)
    expect(dialog.textContent).toMatch(/My Films/)
    expect(dialog.textContent).not.toMatch(/Archives:/)
    fireEvent.click(within(dialog).getByRole('button', { name: 'Cancel' }))
    await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull())
    expect(ipc.called('update_category')).toEqual([])
    expect(ipc.called('put_categories_in_subfolders')).toEqual([])
  })

  it('applies as one Core change: one command, and a refusal leaves everything as it was', async () => {
    ipc.handlers.set('put_categories_in_subfolders', () => Promise.reject({ kind: 'store', message: 'could not save' }))
    await renderWith(<CategoriesPanel />, { view: view([], { categories: cats }) })
    fireEvent.click(screen.getByRole('button', { name: 'Use a Subfolder for Each Category' }))
    fireEvent.click(within(await screen.findByRole('alertdialog')).getByRole('button', { name: 'Use a Subfolder for Each Category' }))
    await waitFor(() => expect(ipc.called('put_categories_in_subfolders')).toHaveLength(1))
    // Nothing applied a category at a time, and nothing to put back.
    expect(ipc.called('update_category')).toEqual([])
    expect(ipc.called('set_category_folders')).toEqual([])
    // The refusal is said.
    expect((await screen.findAllByText(/could not save/)).length).toBeGreaterThan(0)
  })
})

describe('Restore defaults (GUI-088)', () => {
  it('Speed & Connections lists what differs and puts each back', async () => {
    const changed = settings({ acceleration: 'automatic', max_connections_per_download: 8, http3: true, metered_networks: 'always', default_interfaces: { allowed: [], exclude_metered: false, excluded: [12] } } as never)
    await renderWith(<ConnectionsPanel />, { view: view([], { settings: changed }) })
    fireEvent.click(screen.getByRole('button', { name: 'Restore Defaults' }))
    const dialog = await screen.findByRole('alertdialog', { name: 'Restore the defaults?' })
    expect(dialog.textContent).toMatch(/Maximum connections per download/)
    expect(dialog.textContent).toMatch(/HTTP\/3/)
    fireEvent.click(within(dialog).getByRole('button', { name: 'Restore Defaults' }))
    await waitFor(() => expect(ipc.called('set_metered_networks')).toEqual([{ policy: 'ask' }]))
    expect(ipc.called('set_connection_ceiling')).toEqual([{ ceiling: null }])
    expect(ipc.called('set_http3')).toEqual([{ on: false }])
    expect(ipc.called('set_interface_policy')[0]).toMatchObject({ policy: { excluded: [], pinned: null } })
  })

  it('from Single connection, puts Volt Boost back to Automatic (GUI-088, protected GUI-085)', async () => {
    const single = settings({ acceleration: 'single_connection' } as never)
    await renderWith(<ConnectionsPanel />, { view: view([], { settings: single }) })
    fireEvent.click(screen.getByRole('button', { name: 'Restore Defaults' }))
    const dialog = await screen.findByRole('alertdialog', { name: 'Restore the defaults?' })
    fireEvent.click(within(dialog).getByRole('button', { name: 'Restore Defaults' }))
    await waitFor(() => expect(ipc.called('set_acceleration')).toEqual([{ mode: 'automatic' }]))
  })

  it('is disabled when everything is already at its default', async () => {
    await renderWith(<ConnectionsPanel />, { view: view([]) })
    expect((screen.getByRole('button', { name: 'Restore Defaults' }) as HTMLButtonElement).disabled).toBe(true)
  })
})

describe('Proxy: HTTPS proxies, Windows sign-in and plain HTTP (P4-F1, P4-F2), testing what the form holds (GUI-091)', () => {
  it('offers HTTPS, and sends the two choices for an HTTP or HTTPS proxy only', async () => {
    await renderWith(<ProxyPanel />, { view: view([], { settings: settings({ proxy: savedProxy }) }) })
    fireEvent.change(screen.getByLabelText('Type'), { target: { value: 'https' } })
    fireEvent.click(screen.getByRole('checkbox', { name: /Sign in to this proxy with my Windows account/ }))
    fireEvent.click(screen.getByRole('checkbox', { name: /Send plain-HTTP requests/ }))
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    await waitFor(() => expect(ipc.called('set_proxy')).toHaveLength(1))
    expect(ipc.called('set_proxy')[0]).toEqual({ proxy: { kind: 'https', host: 'proxy.lan', port: 3128, username: 'me', password: null, windows_sign_in: true, plain_http_via_get: true } })
    fireEvent.change(screen.getByLabelText('Type'), { target: { value: 'socks5' } })
    expect(screen.queryByRole('checkbox', { name: /Windows account/ })).toBeNull()
  })

  it('a saved choice shows as saved', async () => {
    await renderWith(<ProxyPanel />, { view: view([], { settings: settings({ proxy: { ...savedProxy, windows_sign_in: true } }) }) })
    expect((screen.getByRole('checkbox', { name: /Windows account/ }) as HTMLInputElement).checked).toBe(true)
  })

  it('Test Connection tests what the form holds, unsaved, and saves nothing (GUI-091)', async () => {
    ipc.handlers.set('test_proxy_draft', () => ({ ok: false, via: 'other.lan:8080', millis: 7, message: 'the proxy refused the sign-in' }))
    await renderWith(<ProxyPanel />, { view: view([], { settings: settings({ proxy: savedProxy }) }) })
    fireEvent.change(screen.getByLabelText('Host'), { target: { value: ' other.lan ' } })
    fireEvent.change(screen.getByLabelText('Port'), { target: { value: '8080' } })
    fireEvent.change(screen.getByLabelText('Password'), { target: { value: 'typed-secret' } })
    fireEvent.change(screen.getByLabelText('Connect directly to'), { target: { value: 'intranet.example\n*.corp.example' } })
    fireEvent.click(screen.getByRole('button', { name: 'Test Connection' }))
    expect(await screen.findByText('Could not connect: the proxy refused the sign-in')).toBeTruthy()
    expect(ipc.called('test_proxy_draft')).toEqual([
      {
        draft: { kind: 'http', host: 'other.lan', port: 8080, username: 'me', password: 'typed-secret', windows_sign_in: false, plain_http_via_get: false },
        bypass: ['intranet.example', '*.corp.example'],
        target: null
      }
    ])
    // Nothing is saved, and the form keeps what was typed: it is still a draft.
    expect(ipc.called('set_proxy')).toEqual([])
    expect(ipc.called('set_proxy_bypass')).toEqual([])
    expect(ipc.called('test_proxy')).toEqual([])
    expect((screen.getByLabelText('Port') as HTMLInputElement).value).toBe('8080')
    expect((screen.getByLabelText('Password') as HTMLInputElement).value).toBe('typed-secret')
    // The password is never shown back.
    expect(document.body.textContent ?? '').not.toContain('typed-secret')

    // No proxy in the form: a direct test, nothing else sent.
    fireEvent.click(screen.getByLabelText(/^No proxy/))
    fireEvent.click(screen.getByRole('button', { name: 'Test Connection' }))
    await waitFor(() => expect(ipc.called('test_proxy_draft')).toHaveLength(2))
    expect(ipc.called('test_proxy_draft')[1]).toEqual({ draft: null, bypass: null, target: null })
    expect(ipc.called('set_proxy')).toEqual([])
  })

  it('Test Connection waits for a host and a port, as Save does (GUI-091)', async () => {
    await renderWith(<ProxyPanel />, { view: view([], { settings: settings({ proxy: savedProxy }) }) })
    fireEvent.change(screen.getByLabelText('Host'), { target: { value: '' } })
    const test = screen.getByRole('button', { name: 'Test Connection' }) as HTMLButtonElement
    expect(test.disabled).toBe(true)
    fireEvent.click(test)
    expect(ipc.called('test_proxy_draft')).toEqual([])
  })
})

describe('Options › Browser reads no registration status (GUI-071)', () => {
  it('the policy page asks only for the policy, never the browsers’ status', async () => {
    ipc.handlers.set('browser_policy', () => ({ allow_private: false, refused_browsers: [], insecure_http: 'ask' }))
    ipc.handlers.set('browser_trusted_http_sites', () => [])
    await renderWith(<BrowserIntegrationPanel part="policy" />)
    await waitFor(() => expect(ipc.calls.length).toBeGreaterThan(0))
    fireEvent.focus(window)
    await new Promise((r) => setTimeout(r, 30))
    expect(ipc.called('browser_integration_status')).toEqual([])
  })
})
