// SPDX-License-Identifier: AGPL-3.0-only
/**
 * V1.0 final polish (owner directive): Settings' Experience level, the
 * More Details wording, Add Download's spacing and window controls,
 * Properties' Saved to and type-specific rows, and Help › Legal with the
 * third-party notices generated from what ships.
 */

import { readdirSync, readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { useI18n } from '../i18n'
import { GeneralPanel } from '../windows/OptionsPanels'
import { connectionLevel, DetailsPanel } from '../windows/ProgressTelemetry'
import { AddWindow } from '../windows/AddWindow'
import { NO_MAXIMIZE } from '../windows/Frame'
import { PropertiesWindow, splitPath } from '../windows/PropertiesWindow'
import { HelpWindow } from '../windows/HelpWindow'
import { NOTICES_URL, type Notices } from '../help/ThirdPartyNotices'
import type { DownloadItem } from '../tauri/store'

const read = (p: string): string => readFileSync(resolve(__dirname, p), 'utf8').replace(/\r\n/g, '\n')
const MIB = 1024 * 1024

afterEach(() => {
  delete window.__VOLTGET_WINDOW__
  vi.unstubAllGlobals()
})

describe('Settings › General: Experience level', () => {
  it('is named once — the section — and each level is its name and what it adds', async () => {
    const { container } = await renderWith(<GeneralPanel />)
    expect(screen.getByRole('heading', { name: 'Experience level' })).toBeTruthy()
    expect(container.textContent).not.toContain('How much VoltGet shows')
    // The group keeps its name for a screen reader, hidden from sight (sr-only exists; the old class did not).
    const legend = container.querySelector('fieldset.radio-group legend')!
    expect(legend.className).toBe('sr-only')
    expect(read('../styles/desktop.css')).toMatch(/\n\.sr-only \{/)
    const radios = screen.getAllByRole('radio').filter((r) => (r as HTMLInputElement).name === 'detail')
    expect(radios.map((r) => r.closest('label')!.textContent)).toEqual([
      'Simple — Essential download controls.',
      'Advanced — Adds queues, scheduling, quotas and rules.',
      'Expert — Adds diagnostics and error codes.'
    ])
  })

  it('choosing a level still sets the same preference, nothing else', async () => {
    await renderWith(<GeneralPanel />)
    const expert = screen.getByRole('radio', { name: /^Expert/ })
    fireEvent.click(expert)
    await waitFor(() => expect(ipc.called('ui_prefs_set').at(-1)).toEqual({ patch: { detailLevel: 'expert' } }))
  })

  it('in Arabic', async () => {
    await renderWith(<GeneralPanel />, { locale: 'ar' })
    expect(screen.getByRole('heading', { name: 'مستوى الخبرة' })).toBeTruthy()
    expect(screen.getByRole('radio', { name: /^بسيط — / })).toBeTruthy()
  })
})

function Details({ d }: { d: DownloadItem }): JSX.Element {
  const { t, locale } = useI18n()
  return <DetailsPanel d={d} details={null} t={t} locale={locale} />
}

const boosted = (active: number, target: number): DownloadItem =>
  item({
    id: 1,
    state: 'downloading',
    total: 100 * MIB,
    done: 10 * MIB,
    speed: MIB,
    boost: { state: 'active', active_connections: active, target_connections: target, wire_bps: MIB, wire: { useful_bytes: 90, received_bytes: 100, redundant_bytes: 4, abandoned_estimate_bytes: 0, lease_splits: 0, tail_steals: 0 } } as never
  })

describe('More Details: what the figures are', () => {
  it('connections are "in use / target", and connections draining after a lower target are said as closing', () => {
    const t = ((k: string, v?: { count: number }) => (k === 'progress.connectionsClosing' ? `${v!.count} closing` : k)) as never
    expect(connectionLevel(2, 2, t)).toBe('2 / 2')
    expect(connectionLevel(1, 4, t)).toBe('1 / 4')
    expect(connectionLevel(5, 2, t)).toBe('5 / 2 · 3 closing')
    expect(connectionLevel(3, undefined, t)).toBe('3 / 3')
  })

  it('every figure explains itself on hover and to a screen reader; the numbers are the Core’s, as sent', async () => {
    const { container } = await renderWith(<Details d={boosted(5, 2)} />)
    const row = (label: string): HTMLElement => [...container.querySelectorAll('.pw-row')].find((r) => r.querySelector('dt')!.firstChild!.textContent === label) as HTMLElement
    expect(row('Connections (in use / target)').querySelector('dd')!.textContent).toBe('5 / 2 · 3 closing')
    expect(row('Connections (in use / target)').querySelector('dt')!.getAttribute('title')).toMatch(/^In use: connections transferring now\. Target: the number Volt Boost has chosen\./)
    expect(row('Useful speed').querySelector('dt')!.getAttribute('title')).toBe('File data saved in the last 3 seconds.')
    expect(row('Wire speed').querySelector('dt')!.getAttribute('title')).toMatch(/last 3 seconds, kept or not/)
    expect(row('Transfer efficiency').querySelector('dt')!.getAttribute('title')).toMatch(/whole attempt, so it isn’t Useful speed divided by Wire speed/)
    expect(row('Transfer efficiency').querySelector('dd')!.textContent).toBe('90%')
    expect(row('Redundant traffic').querySelector('dt')!.getAttribute('title')).toMatch(/another connection had already saved the same bytes/)
    expect(row('Redundant traffic').querySelector('dd')!.textContent).toBe('4%')
    expect(row('Useful speed').querySelector('dt .sr-only')!.textContent).toBe('. File data saved in the last 3 seconds.')
    expect(container.textContent).not.toContain('allowed')
  })

  it('a steady level reads plainly, in Arabic too', async () => {
    const { container } = await renderWith(<Details d={boosted(4, 4)} />, { locale: 'ar' })
    expect(container.textContent).toContain('الاتصالات (المستخدمة / المستهدفة)')
    expect(container.textContent).toContain('4 / 4')
    expect(container.textContent).not.toContain('قيد الإغلاق')
  })
})

describe('Add Download: spacing and window controls', () => {
  it("with nothing known about the link, the link's line is empty but keeps its height (the window is made at the compact form's size)", async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: null }
    const { container } = await renderWith(<AddWindow />, { view: view([]) })
    const probe = container.querySelector('.probe')!
    expect(probe.childElementCount).toBe(0)
    expect(probe.getAttribute('aria-live')).toBe('polite')
    // W2: a line that appeared only once the link was being checked grew the form and moved Show Details and
    // everything under it (the window opens at the compact form's own height, windows.rs Add: 198 + the title bar).
    expect(read('../styles/desktop.css')).toMatch(/\n\.probe:empty \{\n  min-height: 22px;\n\}/)
  })

  it('with the Inspector shown, the toasts and the browser card are placed above it, never over its buttons (W2, GUI-037)', () => {
    expect(read('../styles/desktop.css')).toMatch(/\nbody:has\(\.inspector\) \.toasts,\nbody:has\(\.inspector\) \.bs-card \{\n  bottom: calc\(var\(--statusbar-h\) \+ var\(--details-h\) \+ var\(--s3\)\);\n\}/)
  })

  it('file facts, a web page and a failed probe still get their room', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { url: 'https://cdn.example.com/a.zip' } }
    ipc.handlers.set('probe_url', () => ({ final_url: 'https://cdn.example.com/a.zip', file_name: 'a.zip', size: 2048, content_type: 'application/zip', range_capable: true, category: 'compressed' }))
    const { container } = await renderWith(<AddWindow />, { view: view([]) })
    // Quick Add's one line (GUI-018); the full facts box under Show Details.
    await waitFor(() => expect(container.querySelector('.add-summary')).toBeTruthy())
    expect(container.querySelector('.probe')!.matches(':empty')).toBe(false)
  })

  it('resizes but has no maximize: its title bar shows Minimize and Close, and the shell agrees', async () => {
    expect(NO_MAXIMIZE.has('add')).toBe(true)
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: null }
    const { container } = await renderWith(<AddWindow />, { view: view([]) })
    const bar = container.querySelector('.titlebar') as HTMLElement
    expect(within(bar).getAllByRole('button').map((b) => b.getAttribute('aria-label'))).toEqual(['Minimize', 'Close'])
    const rs = read('../../../../src-tauri/src/windows.rs')
    // W2: the compact form's own height (198 under the title bar), its link line kept before the probe answers.
    expect(rs).toMatch(/WindowKind::Add => s\("add", 544\.0, 198\.0, 480\.0, 198\.0, true\)/)
    const css = read('../styles/desktop.css')
    expect(css).toMatch(/\.probe \{\n  min-height: 22px;/)
    expect(css).toMatch(/\.probe:empty \{\n  min-height: 22px;\n\}/)
    expect(rs).toMatch(/pub fn maximizable\(kind: WindowKind\) -> bool \{\n    kind != WindowKind::Add && /)
  })
})

describe('Properties: Saved to, and only the rows that apply', () => {
  async function open(d: DownloadItem) {
    ipc.handlers.set('get_download', () => ({}))
    ipc.handlers.set('torrent_health', () => null)
    ipc.handlers.set('torrent_peers', () => [])
    ipc.handlers.set('torrent_trackers', () => [])
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: d.id, args: null }
    const r = await renderWith(<PropertiesWindow />, { view: view([d]) })
    await screen.findByRole('heading', { name: 'Advanced Settings' })
    return r
  }
  const row = (c: HTMLElement, label: string): HTMLElement | undefined => [...c.querySelectorAll('.kv-table tr')].find((r) => r.querySelector('th')!.textContent === label) as HTMLElement | undefined
  const long = 'C:\\Users\\Someone\\Downloads\\Projects\\2026\\Very long folder name for a client\\مستندات\\installer-setup-1.2.3.exe'

  it('splits a path at its last separator, keeping the name whole', () => {
    expect(splitPath('C:\\a\\b\\file.zip')).toEqual(['C:\\a\\b\\', 'file.zip'])
    expect(splitPath('/home/u/file.zip')).toEqual(['/home/u/', 'file.zip'])
    expect(splitPath('file.zip')).toEqual(['', 'file.zip'])
    expect(splitPath('C:\\a\\')).toEqual(['', 'C:\\a\\'])
  })

  it('a long Saved to is one line, cut in the middle, whole on hover and in the text, with Copy path', async () => {
    const { container } = await open(item({ id: 3, name: 'installer-setup-1.2.3.exe', state: 'completed', total: 10, done: 10, destination: long }))
    const saved = row(container, 'Saved to')!
    const mid = saved.querySelector('.path-mid') as HTMLElement
    expect(mid.getAttribute('title')).toBe(long)
    expect(mid.textContent).toBe(long)
    expect(mid.getAttribute('dir')).toBe('ltr')
    expect(saved.querySelector('.path-last')!.textContent).toBe('installer-setup-1.2.3.exe')
    const css = read('../styles/desktop.css')
    expect(css).toMatch(/\n\.path-lead \{[^}]*text-overflow: ellipsis;/)
    expect(css).toMatch(/\n\.path-mid \{[^}]*white-space: nowrap;/)
    fireEvent.click(within(saved).getByRole('button', { name: 'Copy path' }))
    await waitFor(() => expect(navigator.clipboard.writeText).toHaveBeenCalledWith(long))
    expect(await within(saved).findByRole('button', { name: 'Path copied' })).toBeTruthy()
    // Open Folder stays where it was.
    expect(screen.getByRole('button', { name: /Open Folder/ })).toBeTruthy()
  })

  it('an HTTP download shows its server and whether it can resume', async () => {
    const { container } = await open(item({ id: 4, state: 'completed', total: 10, done: 10 }))
    expect(row(container, 'Server')!.textContent).toContain('example.com')
    expect(row(container, 'Resume support')).toBeTruthy()
  })

  it('a torrent from a magnet link has no Server row and no HTTP resume row', async () => {
    const t = item({ id: 5, name: 'Ubuntu', protocol: 'bittorrent' as never, url: 'magnet:?xt=urn:btih:' + 'ab'.repeat(20), state: 'downloading', total: 100 * MIB, done: 40 * MIB, torrent: { phase: 'downloading', info_hash: 'ab'.repeat(20), uploaded_bytes: 0, upload_bps: 0, peers_connected: 1, peers_known: 1, seeded_secs: 0 } as never })
    const { container } = await open(t)
    expect(row(container, 'Server')).toBeUndefined()
    expect(row(container, 'Resume support')).toBeUndefined()
    expect(row(container, 'Saved to')).toBeTruthy()
  })

  it('the section list has room for the longest English names, and every name whole on hover', async () => {
    await open(item({ id: 6, state: 'completed', total: 10, done: 10 }))
    for (const tab of screen.getAllByRole('tab')) expect(tab.querySelector('span')!.getAttribute('title')).toBe(tab.textContent)
    expect(read('../styles/desktop.css')).toMatch(/grid-template-columns: 186px minmax\(0, 1fr\);/)
  })
})

describe('Help › Legal › Third-party notices', () => {
  const fixture: Notices = {
    format: 1,
    components: [
      { name: 'libtorrent (Rasterbar)', version: '2.1.2', license: 'BSD-3-Clause', origin: 'native', url: 'https://libtorrent.org', authors: [], texts: [0] },
      { name: 'webview2-com', version: '0.38.2', license: 'MIT', origin: 'rust', url: 'https://github.com/wravery/webview2-rs', authors: ['Bill Avery'], texts: [] }
    ],
    texts: ['Copyright (c) 2003-2020, Arvid Norberg\nAll rights reserved.']
  }

  it('is reached from About, lists each component, and shows its license text on opening', async () => {
    const fetched: string[] = []
    vi.stubGlobal('fetch', vi.fn(async (u: string) => (fetched.push(u), { ok: true, json: async () => fixture })))
    window.__VOLTGET_WINDOW__ = { kind: 'help', download: null, args: { article: 'legal' } }
    const { container } = await renderWith(<HelpWindow />, { view: view([]) })
    expect(screen.getByRole('heading', { level: 1, name: 'Third-party notices' })).toBeTruthy()
    expect(container.textContent).toContain('© 2026 KazeKode.')
    expect(await screen.findByRole('heading', { name: '2 open-source components' })).toBeTruthy()
    expect(fetched).toEqual([NOTICES_URL])
    const lt = screen.getByText('libtorrent (Rasterbar)').closest('details')!
    expect(lt.querySelector('pre')).toBeNull()
    lt.open = true
    fireEvent(lt, new Event('toggle'))
    await waitFor(() => expect(lt.querySelector('pre')!.textContent).toContain('Arvid Norberg'))
    const wv = screen.getByText('webview2-com').closest('details')!
    wv.open = true
    fireEvent(wv, new Event('toggle'))
    await waitFor(() => expect(wv.textContent).toContain('This component was published without a license file.'))
    expect(screen.getByRole('group', { name: 'Legal notices' })).toBeTruthy()
  })

  it('says so if the notices cannot be read', async () => {
    vi.stubGlobal('fetch', vi.fn(async () => ({ ok: false, status: 404 })))
    window.__VOLTGET_WINDOW__ = { kind: 'help', download: null, args: { article: 'legal' } }
    await renderWith(<HelpWindow />, { view: view([]) })
    expect(await screen.findByText('The notices couldn’t be loaded.')).toBeTruthy()
  })
})

describe('the notices that ship', () => {
  const notices = JSON.parse(read('../../public/legal/third-party-notices.json')) as Notices
  const names = new Set(notices.components.map((c) => c.name))

  it('cover the native libraries, the renderer’s run-time packages and the Rust graph, each with a text or saying it has none', () => {
    for (const n of ['libtorrent (Rasterbar)', 'OpenSSL', 'Boost C++ Libraries', 'react', 'react-dom', 'lucide-react', '@tauri-apps/api', '@fontsource-variable/inter', 'tauri', 'tokio', 'webview2-com']) expect(names.has(n), n).toBe(true)
    for (const c of notices.components) {
      for (const i of c.texts) expect(notices.texts[i], c.name).toBeTruthy()
      expect(c.license, c.name).toBeTruthy()
    }
    // Most ship their text; the few that were published without one are listed, not given one.
    expect(notices.components.filter((c) => !c.texts.length).length).toBeLessThan(15)
    expect(read('../../../../../../THIRD-PARTY-NOTICES.txt')).toMatch(/^VoltGet — third-party notices\n/)
  })

  it('are current with the lockfiles: every Rust component at the version the build locks', () => {
    const locks = read('../../../../src-tauri/Cargo.lock') + read('../../../../../../Cargo.lock')
    for (const c of notices.components.filter((x) => x.origin === 'rust')) {
      expect(locks.includes(`name = "${c.name}"\nversion = "${c.version}"`), `${c.name} ${c.version}`).toBe(true)
    }
  })

  it('include every package the renderer imports at run time', () => {
    const script = read('../../../../../../scripts/third-party-notices.mjs')
    const roots = /RENDERER_ROOTS = \[([^\]]*)\]/.exec(script)![1].match(/'[^']+'/g)!.map((s) => s.slice(1, -1))
    // Every bare import in the renderer's own code (tests aside) is a package it ships.
    const src = resolve(__dirname, '..')
    const files = (readdirSync(src, { recursive: true }) as string[]).filter((f) => /\.tsx?$/.test(f) && !/^test[\\/]/.test(f))
    const imported = new Set<string>()
    for (const f of files) {
      for (const m of readFileSync(resolve(src, f), 'utf8').matchAll(/(?:from|import) '([^.'][^']*)'/g)) {
        const spec = m[1]
        if (spec.startsWith('node:') || spec.startsWith('@brand/')) continue
        imported.add(spec.startsWith('@') ? spec.split('/').slice(0, 2).join('/') : spec.split('/')[0])
      }
    }
    expect([...imported].sort()).toEqual(['@fontsource-variable/inter', '@tauri-apps/api', 'lucide-react', 'react', 'react-dom'])
    for (const p of imported) expect(roots, p).toContain(p)
    for (const r of roots) expect(names.has(r), r).toBe(true)
  })
})
