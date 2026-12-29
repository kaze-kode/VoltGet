// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The malware scan, as the windows show it: the row, VoltGet's own Open and
 * what it asks, the completion window, Properties, notifications, Options.
 *
 * The scanning itself — when, what, one at a time, restart — is the Core's
 * and is tested there (`voltget-app-api/tests/scan.rs`); that Open is gated
 * is the shell's (`src-tauri/tests/scan_gate.rs`). Here the shell's answers
 * are played back to see that every window says the same true thing, and
 * never "safe".
 */

import { afterEach, describe, expect, it } from 'vitest'
import { act, fireEvent, screen, waitFor } from '@testing-library/react'
import { ipc, windowApi } from './setup'
import { item, renderWith, view } from './harness'
import { statusOf } from '../model/status'
import { scanView } from '../model/scanView'
import { ProgressWindow } from '../windows/ProgressWindow'
import { PropertiesWindow } from '../windows/PropertiesWindow'
// Scanning is on Options › Privacy & Security (audit §19.3).
import { PrivacyPanel as DownloadsPanel } from '../windows/OptionsPanels'
import { MainWindow } from '../main/MainWindow'
import { EMPTY_VIEW, type DownloadItem } from '../tauri/store'
import type { CoreScanSummary, ScanState } from '../tauri/contract'
import { useOpenDownload } from '../app/useOpenDownload'

afterEach(() => {
  delete window.__VOLTGET_WINDOW__
})

const done = (scan: CoreScanSummary | null, extra: Partial<DownloadItem> = {}): DownloadItem =>
  item({ id: 1, name: 'setup (1).exe', state: 'completed', total: 4096, done: 4096, scan, ...extra })

const withScan = (state: ScanState, extra: Partial<CoreScanSummary> = {}): CoreScanSummary => ({ state, ...extra })

describe('what a row says', () => {
  it('each scan state reads as what it is, on a finished download only', () => {
    expect(statusOf(done(withScan('queued')))).toBe('scanning')
    expect(statusOf(done(withScan('scanning')))).toBe('scanning')
    expect(statusOf(done(withScan('clean')))).toBe('completed')
    expect(statusOf(done(withScan('threat')))).toBe('threat')
    expect(statusOf(done(withScan('clean', { extracted: 'threat' })))).toBe('threat')
    expect(statusOf(done(withScan('clean', { extracted: 'scanning' })))).toBe('scanning')
    for (const s of ['failed', 'interrupted', 'changed'] as const) expect(statusOf(done(withScan(s)))).toBe('scanUnverified')
    for (const s of ['unavailable', 'cancelled'] as const) expect(statusOf(done(withScan(s)))).toBe('completed')
    expect(statusOf(done(null))).toBe('completed')
  })

  it('never says safe, and never offers Open for a threat or while scanning', () => {
    expect(scanView(withScan('clean'))?.label).toBe('scan.clean')
    expect(scanView(withScan('scanning'))?.canOpen).toBe(false)
    expect(scanView(withScan('threat'))?.canOpen).toBe(false)
    expect(scanView(withScan('failed', { fault: 'timeout' }))).toMatchObject({ tone: 'warn', reason: 'scan.fault.timeout', canOpen: true })
    expect(scanView(withScan('threat', { removed: true }))?.reason).toBe('scan.threatRemoved')
    expect(scanView(null)).toBeNull()
  })
})

/** A button that opens download 1 through the shared Open. */
function Opener(): JSX.Element {
  const open = useOpenDownload()
  return <button onClick={() => void open(1, 'setup (1).exe')}>go</button>
}

const refuse = (kind: string) => (a: Record<string, unknown>) => {
  if (a.confirmed) return null
  throw { kind, message: kind }
}

describe('VoltGet’s Open', () => {
  it('while the scan runs, says so and opens nothing', async () => {
    ipc.handlers.set('open_download', refuse('scan_pending'))
    await renderWith(<Opener />)
    fireEvent.click(screen.getByRole('button', { name: 'go' }))
    expect(await screen.findByText(/Still scanning this file for threats/)).toBeTruthy()
    expect(ipc.called('open_download')).toEqual([{ id: 1, confirmed: false }])
  })

  it('for a threat, says VoltGet will not open it and offers Windows Security — no open anyway', async () => {
    ipc.handlers.set('open_download', refuse('threat_detected'))
    ipc.handlers.set('open_windows_security', () => true)
    await renderWith(<Opener />)
    fireEvent.click(screen.getByRole('button', { name: 'go' }))
    expect(await screen.findByText(/reported a threat in this file/)).toBeTruthy()
    expect(screen.queryByRole('button', { name: 'Open anyway' })).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: 'Open Windows Security' }))
    await waitFor(() => expect(ipc.called('open_windows_security')).toHaveLength(1))
    expect(ipc.called('open_download')).toHaveLength(1)
  })

  it('without a verdict, the user decides: Cancel, Scan again, or Open anyway', async () => {
    ipc.handlers.set('open_download', refuse('scan_decision'))
    await renderWith(<Opener />)
    const go = screen.getByRole('button', { name: 'go' })

    fireEvent.click(go)
    fireEvent.click(await screen.findByRole('button', { name: 'Cancel' }))
    await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull())

    fireEvent.click(go)
    fireEvent.click(await screen.findByRole('button', { name: 'Scan again' }))
    await waitFor(() => expect(ipc.called('rescan_download')).toEqual([{ id: 1 }]))

    fireEvent.click(go)
    expect(await screen.findByText('Open without a scan result?')).toBeTruthy()
    expect(screen.getByText('setup (1).exe')).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Open anyway' }))
    await waitFor(() => expect(ipc.called('open_download').at(-1)).toEqual({ id: 1, confirmed: true }))
  })
})

describe('the completion window', () => {
  const asCompletion = (): void => {
    window.__VOLTGET_WINDOW__ = { kind: 'progress', download: 1, args: null }
    ipc.handlers.set('get_download', () => ({ transfer_millis: 5000 }))
  }

  it('while scanning: says so, and Open File waits; then No threats detected and Open File', async () => {
    asCompletion()
    const { store } = await renderWith(<ProgressWindow />, { view: view([done(withScan('scanning'))]) })
    expect(await screen.findByText('Scanning for threats…')).toBeTruthy()
    expect((screen.getByRole('button', { name: 'Open File' }) as HTMLButtonElement).disabled).toBe(true)
    fireEvent.keyDown(document, { key: 'Enter' })
    await new Promise((r) => setTimeout(r, 30))
    expect(ipc.called('open_download')).toEqual([])

    act(() => store.set(view([done(withScan('clean', { scanner: 'Microsoft Defender' }))])))
    expect(await screen.findByText('No threats detected')).toBeTruthy()
    expect(screen.queryByText(/safe/i)).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: 'Open File' }))
    await waitFor(() => expect(ipc.called('open_download')).toEqual([{ id: 1, confirmed: false }]))
  })

  it('a threat: no Open File at all, Windows Security instead, and it does not close by itself', async () => {
    asCompletion()
    ipc.handlers.set('open_windows_security', () => true)
    await renderWith(<ProgressWindow />, {
      view: view([done(withScan('threat', { threat: 'Virus:DOS/EICAR_Test_File', removed: true }))]),
      prefs: { completionClose: 'auto', completionCloseSeconds: 1 }
    })
    expect(await screen.findByText('Threat detected')).toBeTruthy()
    const name = screen.getByText('Virus:DOS/EICAR_Test_File')
    expect(name.tagName.toLowerCase()).toBe('bdi')
    expect(name.getAttribute('dir')).toBe('ltr')
    expect(screen.getByText('Windows Security has removed or quarantined it.')).toBeTruthy()
    expect(screen.queryByRole('button', { name: /^Open( File)?$/ })).toBeNull()
    expect(screen.queryByRole('button', { name: 'Open Folder' })).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: 'Open Windows Security' }))
    await waitFor(() => expect(ipc.called('open_windows_security')).toHaveLength(1))
    await new Promise((r) => setTimeout(r, 1300))
    expect(windowApi.close).not.toHaveBeenCalled()
  })

  it('in Arabic, the scan line is Arabic and right to left with the rest', async () => {
    asCompletion()
    await renderWith(<ProgressWindow />, { view: view([done(withScan('clean'))]), locale: 'ar' })
    expect(await screen.findByText('لم يتم اكتشاف تهديدات')).toBeTruthy()
  })
})

describe('Properties', () => {
  it('shows the result and can scan again', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 1, args: null }
    await renderWith(<PropertiesWindow />, { view: view([done(withScan('failed', { fault: 'access_denied' }))]) })
    expect(await screen.findByText('Couldn’t scan this file'.replace('’', "'"))).toBeTruthy()
    expect(screen.getByText('The scanner wasn\'t allowed to read the file.')).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Scan again' }))
    await waitFor(() => expect(ipc.called('rescan_download')).toEqual([{ id: 1 }]))
  })

  it('for a threat, Open is not offered', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 1, args: null }
    await renderWith(<PropertiesWindow />, { view: view([done(withScan('threat'))]) })
    await screen.findByText('Threat detected', { selector: '.scan-line-main span' })
    const open = screen.getAllByRole('button', { name: 'Open' })[0] as HTMLButtonElement
    expect(open.disabled).toBe(true)
    expect(screen.getByRole('button', { name: 'Open Windows Security' })).toBeTruthy()
  })
})

describe('notifications', () => {
  const SIGNED = 'https://dl.example-debrid.com/d/ABCDEF123/setup.exe?token=s3cr3t'
  const notices = (): Array<Record<string, unknown>> => ipc.called('notice_show').map((a) => a.notice as Record<string, unknown>)

  async function main(d: DownloadItem): Promise<ReturnType<typeof renderWith> extends Promise<infer R> ? R : never> {
    ipc.handlers.set('notice_show', () => true)
    const r = await renderWith(<MainWindow />, { view: view([d]), prefs: { showCompletionWindow: false } })
    await waitFor(() => expect(ipc.called('set_tray_menu').length).toBeGreaterThan(0))
    return r
  }

  it('a threat while hidden: a desktop notice with the file name only; a clean result: none', async () => {
    const d = done(withScan('scanning'), { url: SIGNED })
    const { store } = await main(d)
    windowApi.isVisible.mockResolvedValue(false)
    act(() => store.set(view([{ ...d, scan: withScan('threat', { threat: 'Trojan:Win32/Test' }) }])))
    await waitFor(() => expect(notices()).toHaveLength(1))
    const n = notices()[0]
    expect(n.title).toBe('Threat detected in a download')
    expect(n.body).toBe('setup (1).exe')
    expect(JSON.stringify(n)).not.toMatch(/https?:|token|s3cr3t|ABCDEF/)
    expect((n.actions as Array<{ label: string }>).map((a) => a.label)).toEqual(['Open Windows Security', 'Show'])
    // It never brings VoltGet forward by itself.
    expect(ipc.called('show_main_window')).toEqual([])

    const e = done(withScan('scanning'), { id: 2, name: 'clean.zip' })
    act(() => store.set(view([{ ...d, scan: withScan('threat') }, e])))
    act(() => store.set(view([{ ...d, scan: withScan('threat') }, { ...e, scan: withScan('clean') }])))
    await new Promise((r) => setTimeout(r, 50))
    expect(notices()).toHaveLength(1)
  })

  it('a threat while the window is visible: a line in the window', async () => {
    const d = done(withScan('scanning'))
    const { store } = await main(d)
    act(() => store.set(view([{ ...d, scan: withScan('threat') }])))
    await waitFor(() => expect(document.body.textContent).toContain('Threat detected in'))
    expect(notices()).toEqual([])
  })

  it('a scan that could not be done is said once', async () => {
    const d = done(withScan('scanning'))
    const { store } = await main(d)
    windowApi.isVisible.mockResolvedValue(false)
    act(() => store.set(view([{ ...d, scan: withScan('failed', { fault: 'timeout' }) }])))
    await waitFor(() => expect(notices()).toHaveLength(1))
    expect(notices()[0].title).toBe('A download couldn\'t be scanned')
  })
})

describe('Options › Security', () => {
  const settings = (scan: Record<string, unknown>) => view([], { settings: { ...EMPTY_VIEW.settings, scan: { enabled: true, scan_extracted: true, ...scan } } as never })

  it('when on, names the scanner, and a change is stored', async () => {
    await renderWith(<DownloadsPanel />, { view: settings({ scanner_name: 'Microsoft Defender', scanner_available: true }) })
    const on = screen.getByRole('checkbox', { name: /Scan downloaded files with Microsoft Defender/ }) as HTMLInputElement
    expect(on.checked).toBe(true)
    expect(screen.getByText('Scanner: Microsoft Defender')).toBeTruthy()
    fireEvent.click(on)
    await waitFor(() => expect(ipc.called('set_scan_settings')).toEqual([{ settings: { enabled: false, scan_extracted: true } }]))
  })

  it('with no scanner it says so, rather than looking like protection', async () => {
    await renderWith(<DownloadsPanel />, { view: settings({ scanner_name: 'Microsoft Defender', scanner_available: false }) })
    expect(screen.getByText('No supported scanner is available on this PC.')).toBeTruthy()
    expect(screen.queryByText(/Scanner: /)).toBeNull()
  })
})
