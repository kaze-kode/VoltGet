// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The completion window: what a Progress window becomes once the Core says
 * its download is complete (the approved "Download complete" design).
 *
 * Everything it shows is the Core's — the published name and path, the
 * source it named and verified, its timing, its scan — and its four actions
 * are the Core's commands or a dismissal. What is checked here is that it
 * shows only what the Core said, in the shared icon language, and that each
 * action does exactly its one thing.
 */
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { afterEach, beforeEach, describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc, windowApi } from './setup'
import { item, renderWith, view } from './harness'
import { ProgressWindow } from '../windows/ProgressWindow'
import { EMPTY_VIEW } from '../tauri/store'
import type { CoreScanSummary, CoreSourcePresentation } from '../tauri/contract'

const GIB = 1024 ** 3

function complete(p: { scan?: CoreScanSummary | null; source?: CoreSourcePresentation; name?: string; destination?: string } = {}) {
  const name = p.name ?? 'Topaz DeNoise AI 3.7.2 (x64).zip'
  return item({
    id: 1,
    name,
    destination: p.destination ?? `${String.raw`C:\Users\someone\Downloads`}\\${name}`,
    state: 'completed',
    total: 4 * GIB,
    done: 4 * GIB,
    categoryId: 'archives',
    scan: p.scan === undefined ? { state: 'clean' } : p.scan,
    sourceView: p.source ?? { label: 'MediaFire', origin: 'site', health: 'verified' }
  })
}

const scanning = (enabled: boolean) => ({ settings: { ...EMPTY_VIEW.settings, scan: { enabled, scan_extracted: true } } })

beforeEach(() => {
  window.__VOLTGET_WINDOW__ = { kind: 'progress', download: 1, args: null }
  ipc.handlers.set('get_download', () => ({ transfer_millis: 1000, content_type: 'application/zip', sha256: 'ab'.repeat(32) }))
})
afterEach(() => {
  delete window.__VOLTGET_WINDOW__
})

const buttons = (): HTMLElement => document.querySelector('.tool-buttons') as HTMLElement

describe('what the completion window shows', () => {
  it('the brand, what happened, the file, its source, its size and time, the scan and the saved path', async () => {
    await renderWith(<ProgressWindow />, { view: view([complete()]) })
    expect(await screen.findByText('Download complete')).toBeTruthy()
    const header = document.querySelector('.pw-chrome') as HTMLElement
    expect(within(header).getByText('VoltGet')).toBeTruthy()
    // Minimize and close; this window is not maximized.
    expect(within(header).getByRole('button', { name: 'Minimize' })).toBeTruthy()
    expect(within(header).queryByRole('button', { name: 'Maximize' })).toBeNull()
    expect(screen.getByTitle('Topaz DeNoise AI 3.7.2 (x64).zip')).toBeTruthy()
    // The source's health, said as the source's: never as if the file's contents were checked.
    expect(document.querySelector('.cw-source')!.textContent).toBe('MediaFire·Source answered')
    await waitFor(() => expect(document.querySelector('.cw-facts')!.textContent).toBe('4.00 GB·Completed in 0:01'))
    expect(screen.getByText('No threats detected')).toBeTruthy()
    expect(screen.getByText('Saved to')).toBeTruthy()
    expect(document.querySelector('.cw-path')!.getAttribute('title')).toBe(String.raw`C:\Users\someone\Downloads\Topaz DeNoise AI 3.7.2 (x64).zip`)
    // Green is only the meaning: the icons carry it, the words do not.
    expect(document.querySelector('.cw-done-icon')).toBeTruthy()
    expect(document.querySelector('.cw-scan.ok .scan-line-icon')).toBeTruthy()
  })

  it('names the source the Core named, and says Source answered only when the Core says it did', async () => {
    const { store } = await renderWith(<ProgressWindow />, { view: view([complete({ source: { label: 'github.com', origin: 'site', health: 'pending' } })]) })
    await screen.findByText('Download complete')
    expect(document.querySelector('.cw-source')!.textContent).toBe('github.com')
    expect(screen.queryByText('Answered')).toBeNull()
    expect(screen.queryByText('Source answered')).toBeNull()
    // No label: the origin says what it is; never a URL.
    store.set(view([complete({ source: { label: null, origin: 'address', health: 'pending' } })]))
    await waitFor(() => expect(document.querySelector('.cw-source')!.textContent).toBe('Direct HTTP'))
    expect(document.body.textContent).not.toMatch(/https?:/)
    store.set(view([complete({ source: { label: 'Dropbox', origin: 'site', health: 'verified' } })]))
    await waitFor(() => expect(document.querySelector('.cw-source')!.textContent).toBe('Dropbox·Source answered'))
  })

  it('says No threats detected only for a clean scan', async () => {
    const { store } = await renderWith(<ProgressWindow />, { view: view([complete({ scan: { state: 'failed', fault: 'timeout' } })]) })
    await screen.findByText('Download complete')
    expect(screen.getByText("Couldn't scan this file")).toBeTruthy()
    expect(screen.getByText('The scan took too long and was stopped.')).toBeTruthy()
    expect(screen.queryByText('No threats detected')).toBeNull()
    // A scan the user stopped: no verdict.
    store.set(view([complete({ scan: { state: 'cancelled' } })]))
    await waitFor(() => expect(screen.getByText('Not scanned')).toBeTruthy())
    expect(screen.queryByText('No threats detected')).toBeNull()
    // While it runs: says so, and Open File waits.
    store.set(view([complete({ scan: { state: 'scanning' } })]))
    await waitFor(() => expect(screen.getByText('Scanning for threats…')).toBeTruthy())
    expect((screen.getByRole('button', { name: 'Open File' }) as HTMLButtonElement).disabled).toBe(true)
    store.set(view([complete({ scan: { state: 'clean' } })]))
    await waitFor(() => expect(screen.getByText('No threats detected')).toBeTruthy())
  })

  it('with scanning off and no scan, says Not scanned; with scanning on and none yet, claims nothing', async () => {
    const { store } = await renderWith(<ProgressWindow />, { view: view([complete({ scan: null })], scanning(false)) })
    await screen.findByText('Download complete')
    expect(screen.getByText('Not scanned')).toBeTruthy()
    expect(screen.queryByText('No threats detected')).toBeNull()
    // Scanning on: the Core queues the scan as the download completes; until
    // its record arrives, the window says nothing about threats either way.
    store.set(view([complete({ scan: null })], scanning(true)))
    await waitFor(() => expect(screen.queryByText('Not scanned')).toBeNull())
    expect(screen.queryByText('No threats detected')).toBeNull()
    expect(document.querySelector('.cw-scan')).toBeNull()
  })

  it('shows the name and path the Core published, a renamed copy included', async () => {
    const renamed = String.raw`C:\Users\someone\Downloads\report (1).pdf`
    await renderWith(<ProgressWindow />, { view: view([complete({ name: 'report (1).pdf', destination: renamed })]) })
    await screen.findByText('Download complete')
    expect(screen.getByTitle('report (1).pdf').textContent).toBe('report (1).pdf')
    const path = document.querySelector('.cw-path') as HTMLElement
    expect(path.textContent).toBe(renamed)
    expect(path.querySelector('.pw-path-tail')!.textContent).toBe(String.raw`\report (1).pdf`)
  })
})

describe('the completion window’s actions', () => {
  it('the folder at the end of the path opens the file’s folder through the Core, and nothing else', async () => {
    await renderWith(<ProgressWindow />, { view: view([complete()]) })
    await screen.findByText('Download complete')
    const action = screen.getByRole('button', { name: 'Open containing folder' })
    expect(action.getAttribute('title')).toBe('Open containing folder')
    fireEvent.click(action)
    await waitFor(() => expect(ipc.called('reveal_download')).toEqual([{ id: 1 }]))
    expect(windowApi.close).not.toHaveBeenCalled()
  })

  it('Close and the title bar’s × only dismiss: nothing sent to the Core', async () => {
    await renderWith(<ProgressWindow />, { view: view([complete()]) })
    await screen.findByText('Download complete')
    const before = ipc.called('get_download').length
    fireEvent.click(within(buttons()).getByRole('button', { name: 'Close' }))
    await waitFor(() => expect(windowApi.close).toHaveBeenCalledTimes(1))
    fireEvent.click(within(document.querySelector('.pw-chrome') as HTMLElement).getByRole('button', { name: 'Close' }))
    await waitFor(() => expect(windowApi.close).toHaveBeenCalledTimes(2))
    for (const cmd of ['remove_download', 'remove_download_undoable', 'cancel_download', 'pause_download', 'open_download', 'reveal_download', 'rescan_download', 'export_download', 'delete_file']) {
      expect(ipc.called(cmd)).toEqual([])
    }
    expect(ipc.called('get_download').length).toBe(before)
  })

  it('Details opens in place with what the Core said, and Properties… for the rest', async () => {
    await renderWith(<ProgressWindow />, { view: view([complete()]) })
    await screen.findByText('Download complete')
    const toggle = within(buttons()).getByRole('button', { name: 'Details' })
    expect(toggle.getAttribute('aria-expanded')).toBe('false')
    fireEvent.click(toggle)
    expect(toggle.getAttribute('aria-expanded')).toBe('true')
    const box = document.getElementById(toggle.getAttribute('aria-controls')!) as HTMLElement
    expect(within(box).getByText('application/zip')).toBeTruthy()
    expect(within(box).getByText('ab'.repeat(32))).toBeTruthy()
    // 4 GB in the Core's one second.
    expect(within(box).getByText('Average speed')).toBeTruthy()
    fireEvent.click(within(box).getByRole('button', { name: 'Properties…' }))
    await waitFor(() => expect(ipc.called('open_window').map((a) => (a.request as { kind: string; download: number }))).toEqual([expect.objectContaining({ kind: 'properties', download: 1 })]))
    fireEvent.click(toggle)
    expect(document.getElementById('cw-details')).toBeNull()
  })

  it('Details shows a row only for what the Core gave', async () => {
    ipc.handlers.set('get_download', () => ({}))
    await renderWith(<ProgressWindow />, { view: view([complete()]) })
    await screen.findByText('Download complete')
    fireEvent.click(within(buttons()).getByRole('button', { name: 'Details' }))
    const box = document.getElementById('cw-details') as HTMLElement
    expect(within(box).queryByText('SHA-256')).toBeNull()
    expect(within(box).queryByText('Content type')).toBeNull()
    expect(within(box).queryByText('Average speed')).toBeNull()
    expect(within(box).getByRole('button', { name: 'Properties…' })).toBeTruthy()
  })
})

describe('one icon language', () => {
  const classOf = (el: Element | null): string => (el?.querySelector('svg') ?? el)?.getAttribute('class') ?? ''
  const glyph = (cls: string): string => cls.split(/\s+/).find((c) => c.startsWith('lucide-')) ?? ''

  it('Open Folder is the same glyph in the Progress window and the completion window, and the path’s folder action is too', async () => {
    const running = { ...complete(), state: 'downloading' as const, done: GIB, scan: null }
    const { store } = await renderWith(<ProgressWindow />, { view: view([running]) })
    const progressFolder = glyph(classOf(await screen.findByRole('button', { name: 'Open Folder' })))
    expect(progressFolder).toBe('lucide-folder-open')
    store.set(view([complete()]))
    await screen.findByText('Download complete')
    expect(glyph(classOf(within(buttons()).getByRole('button', { name: 'Open Folder' })))).toBe(progressFolder)
    expect(glyph(classOf(screen.getByRole('button', { name: 'Open containing folder' })))).toBe(progressFolder)
  })

  it('Verified and a clean scan share the shield; every glyph is drawn at the one stroke', async () => {
    await renderWith(<ProgressWindow />, { view: view([complete()]) })
    await screen.findByText('Download complete')
    const verified = glyph(classOf(document.querySelector('.cw-source .src-health')))
    const clean = glyph(classOf(document.querySelector('.cw-scan .scan-line-main')))
    expect(verified).toBe('lucide-shield-check')
    expect(clean).toBe(verified)
    const strokes = new Set(Array.from(document.querySelectorAll('svg.lucide')).map((s) => s.getAttribute('stroke-width')))
    expect(strokes).toEqual(new Set(['1.75']))
  })

  it('a wired and a wireless network are two of one set in the Progress window', async () => {
    const both = {
      ...complete(),
      state: 'downloading' as const,
      done: GIB,
      speed: 3_000_000,
      scan: null,
      boost: {
        mode: 'automatic' as const,
        state: 'active' as const,
        active_connections: 4,
        active_segments: 4,
        active_interfaces: 2,
        useful_bps: 3_000_000,
        interfaces: [],
        reason: null
      },
      sources: [
        { interfaceId: 1, name: 'Ethernet', kind: 'ethernet', localIp: null, speed: 2_000_000, bytes: 1, connections: 2 },
        { interfaceId: 2, name: 'Wi-Fi', kind: 'wifi', localIp: null, speed: 1_000_000, bytes: 1, connections: 2 }
      ]
    }
    await renderWith(<ProgressWindow />, { view: view([both]) })
    await screen.findAllByText('Ethernet')
    const icons = Array.from(document.querySelectorAll('.pw-rail-icon svg'))
    expect(icons.map((s) => glyph(s.getAttribute('class') ?? ''))).toEqual(['lucide-ethernet-port', 'lucide-wifi'])
    expect(new Set(icons.map((s) => s.getAttribute('stroke-width')))).toEqual(new Set(['1.75']))
  })
})

describe('in other languages', () => {
  it('German: the same window, its own words, nothing cut', async () => {
    await renderWith(<ProgressWindow />, { view: view([complete()]), locale: 'de' })
    expect(await screen.findByText('Download abgeschlossen')).toBeTruthy()
    expect(within(buttons()).getByRole('button', { name: 'Ordner öffnen' })).toBeTruthy()
    expect(within(buttons()).getByRole('button', { name: 'Datei öffnen' })).toBeTruthy()
    expect(screen.getByRole('button', { name: 'Enthaltenden Ordner öffnen' })).toBeTruthy()
    expect(screen.getByText('Keine Bedrohungen erkannt')).toBeTruthy()
  })

  it('Arabic: the window is right to left, the name and path keep their own direction', async () => {
    await renderWith(<ProgressWindow />, { view: view([complete()]), locale: 'ar' })
    expect(await screen.findByText('اكتمل التنزيل')).toBeTruthy()
    const path = document.querySelector('.cw-path') as HTMLElement
    expect(path.tagName.toLowerCase()).toBe('bdi')
    expect(path.getAttribute('dir')).toBe('ltr')
    expect(screen.getByTitle('Topaz DeNoise AI 3.7.2 (x64).zip').tagName.toLowerCase()).toBe('bdi')
    // The size and time keep their digits left to right inside the sentence.
    await waitFor(() => expect(document.querySelectorAll('.cw-facts bdi[dir="ltr"]').length).toBeGreaterThanOrEqual(2))
    // Logical order: Details first, Open last; the page's direction mirrors it.
    const order = Array.from(buttons().querySelectorAll('.btn')).map((b) => b.classList.contains('cw-details-toggle') ? 'details' : b.classList.contains('cw-open') ? 'open' : b.classList.contains('cw-close') ? 'close' : 'folder')
    expect(order).toEqual(['details', 'close', 'folder', 'open'])
  })
})

describe('the ultra-compact completion window (owner addendum)', () => {
  const read = (p: string): string => readFileSync(resolve(__dirname, p), 'utf8').replace(/\r\n/g, '\n')
  const css = read('../styles/desktop.css')
  const rule = (sel: string): string => {
    const i = css.indexOf(`\n${sel} {`)
    expect(i, sel).toBeGreaterThan(-1)
    return css.slice(i, css.indexOf('\n}', i))
  }

  it('the shell opens it at about 500 × 285: the width it narrows to, the height it grows from', () => {
    const rs = read('../../../../src-tauri/src/windows.rs')
    expect(rs).toMatch(/pub const COMPLETION: \(f64, f64\) = \(508\.0, 285\.0\);/)
  })

  it('the same sections in less space: spacing first, then type, never below a comfortable size', () => {
    expect(rule('.pw-chrome.is-compact')).toMatch(/height: 36px;/)
    expect(rule('.cw-file')).toMatch(/padding: 10px 16px 9px;/)
    expect(rule('.cw-tile')).toMatch(/width: 48px;\n  height: 48px;/)
    // The name's own rule (its two-line clamp): 17 px, still the loudest text in the window.
    expect(css).toMatch(/\.progress-window\.completed \.pw-name \{[^}]*font-size: 17px;[^}]*-webkit-line-clamp: 2;/)
    expect(rule('.progress-window.completed .cw-scan')).toMatch(/margin: 9px 16px 0;\n  padding: 6px 12px;/)
    expect(rule('.cw-field')).toMatch(/height: 32px;/)
    const btn = rule('.progress-window.completed .tool-buttons .btn')
    expect(btn).toMatch(/height: 30px;/)
    expect(btn).toMatch(/font-size: 13\.5px;/)
    // Never squeezed below its caption; the row overflows instead, and is measured.
    expect(btn).toMatch(/flex: none;/)
    expect(rule('.progress-window.completed .tool-buttons')).toMatch(/min-width: 0;/)
    // The snug step gives up spacing only.
    const snug = rule('.progress-window.completed .tool-buttons.is-snug .btn')
    expect(snug).toMatch(/padding: 0 8px;/)
    expect(snug).not.toMatch(/font|display: none/)
  })

  it('keeps the four buttons in one row: a caption row too long for the window closes up, every caption whole', async () => {
    const proto = HTMLElement.prototype
    const sw = Object.getOwnPropertyDescriptor(Element.prototype, 'scrollWidth')!
    const cw = Object.getOwnPropertyDescriptor(proto, 'clientWidth')!
    const foot = (e: HTMLElement) => e.classList.contains('tool-buttons')
    // Wider than the window until the buttons close up.
    Object.defineProperty(proto, 'scrollWidth', { configurable: true, get(this: HTMLElement) { return foot(this) ? (this.classList.contains('is-snug') ? 500 : 558) : sw.get!.call(this) } })
    Object.defineProperty(proto, 'clientWidth', { configurable: true, get(this: HTMLElement) { return foot(this) ? 508 : cw.get!.call(this) } })
    try {
      await renderWith(<ProgressWindow />, { view: view([complete()]) })
      await waitFor(() => expect(buttons().classList.contains('is-snug')).toBe(true))
      expect(within(buttons()).getAllByRole('button').map((b) => b.textContent)).toEqual(['Details', 'Close', 'Open Folder', 'Open File'])
    } finally {
      delete (proto as { scrollWidth?: number }).scrollWidth
      Object.defineProperty(proto, 'clientWidth', cw)
    }
    // A window with room: no closing up.
    await renderWith(<ProgressWindow />, { view: view([complete()]) })
    expect(document.querySelectorAll('.tool-buttons.is-snug')).toHaveLength(0)
  })

  it('a long name keeps its whole text in a tooltip, and the path its whole path', async () => {
    const long = 'An extremely long file name that keeps going to test the two-line clamp and its tooltip - final release build x64.bin'
    await renderWith(<ProgressWindow />, { view: view([complete({ name: long })]) })
    expect(document.querySelector('.cw-name bdi')!.getAttribute('title')).toBe(long)
    expect(document.querySelector('.cw-path')!.getAttribute('title')).toContain(long)
  })
})

describe('Open File (owner wording, W2)', () => {
  it('the file button says Open File, in each language its own words; a torrent of several files is a folder and says Open', async () => {
    const first = await renderWith(<ProgressWindow />, { view: view([complete()]) })
    await screen.findByText('Download complete')
    expect(within(buttons()).getByRole('button', { name: 'Open File' }).className).toContain('cw-open')
    expect(within(buttons()).queryByRole('button', { name: 'Open' })).toBeNull()
    first.unmount()

    const french = await renderWith(<ProgressWindow />, { view: view([complete()]), locale: 'fr' })
    await waitFor(() => expect(within(buttons()).getByRole('button', { name: 'Ouvrir le fichier' })).toBeTruthy())
    french.unmount()

    const file = (index: number, path: string) => ({ index, path, length: GIB, selected: true, downloaded_bytes: GIB })
    ipc.handlers.set('get_download', () => ({ transfer_millis: 1000, torrent: { info_hash: 'ab'.repeat(20), files: [file(0, 'set/a.iso'), file(1, 'set/b.iso')] } }))
    await renderWith(<ProgressWindow />, { view: view([complete({ name: 'set' })]) })
    await waitFor(() => expect(within(buttons()).getByRole('button', { name: 'Open' }).className).toContain('cw-open'))
    expect(within(buttons()).queryByRole('button', { name: 'Open File' })).toBeNull()
  })
})
