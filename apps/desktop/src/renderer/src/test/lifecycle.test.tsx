// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Download lifecycle windows and Cancel All, in the renderer.
 *
 * Which window exists for which download is the shell's (`lifecycle.rs`,
 * tested there). What is tested here is what a window shows and sends, and
 * that the main window and a Progress window stay in step because both read
 * the Core — not because one tells the other.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc, windowApi } from './setup'
import { item, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import { AddWindow } from '../windows/AddWindow'
import { CANCELLED_CLOSE_MS, facetsFor, ProgressWindow, RANGE_SEGMENTS, TRANSFER_FACETS } from '../windows/ProgressWindow'
import { DownloadsPanel } from '../windows/OptionsPanels'
import { CoreStore } from '../tauri/store'
import { bytes, speed } from '../i18n/format'
import type { CoreVoltBoost } from '../tauri/contract'

const boost = (interfaces: [string, number][]): CoreVoltBoost => ({
  mode: 'automatic',
  state: 'active',
  active_connections: 6,
  active_segments: 6,
  active_interfaces: interfaces.length,
  useful_bps: interfaces.reduce((a, [, b]) => a + b, 0),
  interfaces: interfaces.map(([name, bps], i) => ({ interface_id: i + 1, name, kind: 'ethernet', local_ip: null, connections: 3, useful_bps: bps })),
  reason: null
})

function asProgressWindow(id: number): void {
  window.__VOLTGET_WINDOW__ = { kind: 'progress', download: id, args: null }
}

beforeEach(() => asProgressWindow(1))
afterEach(() => {
  delete window.__VOLTGET_WINDOW__
  vi.useRealTimers()
})

const MIB = 1024 * 1024
const GIB = 1024 * MIB

const active = item({
  id: 1,
  name: 'ubuntu-24.04-desktop-amd64.iso',
  destination: String.raw`C:\Downloads\ubuntu-24.04-desktop-amd64.iso`,
  state: 'downloading',
  total: 4 * GIB,
  done: GIB,
  speed: 84 * MIB,
  eta: 36,
  boost: boost([['Ethernet', 55 * MIB], ['Wi-Fi', 29 * MIB], ['Mobile', 0]]),
  sources: [
    { interfaceId: 1, name: 'Ethernet', localIp: null, speed: 55 * MIB, bytes: 1, connections: 3 },
    { interfaceId: 2, name: 'Wi-Fi', localIp: null, speed: 29 * MIB, bytes: 1, connections: 3 },
    // Present but taking no part: never shown as a contributor.
    { interfaceId: 3, name: 'Mobile', localIp: null, speed: 0, bytes: 0, connections: 0 },
    // Connected but between samples at 0 B/s: still part of the transfer.
    { interfaceId: 4, name: 'USB tether', localIp: null, speed: 0, bytes: 5, connections: 1 }
  ]
})

describe('Progress window', () => {
  it('shows the Core’s live numbers: name, progress, transferred, speed, time left, connections, contributing networks', async () => {
    await renderWith(<ProgressWindow />, { view: view([active]) })
    expect(await screen.findByText('ubuntu-24.04-desktop-amd64.iso')).toBeTruthy()
    expect(screen.getByRole('status').textContent).toBe('Downloading')
    // The range bar: one progress bar, with the Core's fraction.
    expect(screen.getByRole('progressbar').getAttribute('aria-valuenow')).toBe('25')
    expect(screen.getByText('25%')).toBeTruthy()
    expect(screen.getByText('1.00 GB').parentElement!.textContent).toBe('1.00 GB of 4.00 GB')
    // The approved design's time left, from the Core's ETA.
    // The time left, its numbers isolated left to right.
    expect(document.querySelector('.pw-eta')!.textContent).toBe('36 sec left')
    // The two figures: the download's useful rate and an HTTP download's connections.
    const figure = (label: string): HTMLElement => screen.getByText(label).parentElement!
    expect(within(figure('Download')).getByText('84.0 MB/s')).toBeTruthy()
    expect(within(figure('Connections')).getByText('6')).toBeTruthy()
    // The source, as the Core presents it, under the bar.
    expect(within(document.querySelector('.pw-context') as HTMLElement).getByText('example.com')).toBeTruthy()
    // Each network taking part: carrying ones with their speed, then the
    // rest by what they are doing. One merely present (Mobile) is not listed;
    // one holding a connection at 0 B/s between samples (USB tether) is not
    // active, so it is not counted in "+N" (owner addendum): More Details has it.
    const nets = screen.getByRole('list', { name: 'Networks' })
    expect(within(nets).getAllByRole('listitem').map((n) => n.textContent)).toEqual(['Ethernet55.0 MB/s', 'Wi-Fi29.0 MB/s'])
    // Volt Boost's line, with the networks carrying bytes.
    expect(document.querySelector('.pw-rail-title')!.textContent).toBe('Volt Boost · 2 networks active')
    expect(windowApi.setTitle).toHaveBeenLastCalledWith('25% ubuntu-24.04-desktop-amd64.iso — VoltGet')
  })

  it('says Calculating… rather than invent a time left the Core has not given', async () => {
    await renderWith(<ProgressWindow />, { view: view([{ ...active, eta: null }]) })
    expect(await screen.findByText('Calculating…')).toBeTruthy()
  })

  it('a paused download shows no live figures and no slice being written', async () => {
    const paused = { ...active, state: 'paused' as const, speed: 0, eta: null, boost: null, sources: [], rangeMap: [100, 100, 0x80 | 40, 0] }
    const { container } = await renderWith(<ProgressWindow />, { view: view([paused]) })
    await screen.findByText('ubuntu-24.04-desktop-amd64.iso')
    const figure = (label: string): HTMLElement => screen.getByText(label).parentElement!
    for (const label of ['Download', 'Connections']) expect(within(figure(label)).getByText('—')).toBeTruthy()
    expect(screen.queryByRole('list', { name: 'Networks' })).toBeNull()
    expect(container.querySelector('.seg .s.live')).toBeNull()
  })

  it('the range bar is the Core’s range map: committed, partly committed, and where a connection writes now', async () => {
    // One slice of the map per segment of the window's bar.
    const map = Array.from({ length: RANGE_SEGMENTS }, (_, i) => (i < 40 ? 100 : i === 40 ? 0x80 | 50 : i === 70 ? 100 : 0))
    const { container } = await renderWith(<ProgressWindow />, { view: view([{ ...active, rangeMap: map }]) })
    await screen.findByText('ubuntu-24.04-desktop-amd64.iso')
    const segs = Array.from(container.querySelectorAll('.seg .s'))
    expect(segs).toHaveLength(RANGE_SEGMENTS)
    expect(segs.filter((s) => s.classList.contains('full'))).toHaveLength(41)
    expect(segs[40].classList.contains('live')).toBe(true)
    expect(segs[70].classList.contains('full')).toBe(true)
    expect(segs[69].classList.contains('full')).toBe(false)
  })

  it('keeps a benched network in the list with why, instead of dropping it as if Multi-WAN never used it', async () => {
    // A MediaFire link issued for Ethernet's address: Wi-Fi is redirected to
    // the landing page, benched as refused, and still listed.
    const benched = {
      ...active,
      speed: 7 * MIB,
      sources: [
        { interfaceId: 1, name: 'Ethernet', localIp: null, speed: 7 * MIB, bytes: 1, connections: 32, state: 'healthy' as const },
        { interfaceId: 2, name: 'Wi-Fi', localIp: null, speed: 0, bytes: 0, connections: 0, state: 'offline' as const, failure: 'refused' as const },
        { interfaceId: 3, name: 'Mobile', localIp: null, speed: 0, bytes: 0, connections: 0, state: 'recovering' as const, failure: 'connection_failed' as const },
        { interfaceId: 4, name: 'USB tether', localIp: null, speed: 0, bytes: 0, connections: 0, state: 'offline' as const, failure: 'no_ranges' as const },
        { interfaceId: 5, name: 'Hotspot', localIp: null, speed: 0, bytes: 0, connections: 0, state: 'offline' as const },
        // Given to the download but standing by, not failing: not listed.
        { interfaceId: 6, name: 'Spare', localIp: null, speed: 0, bytes: 0, connections: 0, state: 'healthy' as const }
      ]
    }
    const { store } = await renderWith(<ProgressWindow />, { view: view([benched]) })
    const nets = await screen.findByRole('list', { name: 'Networks' })
    // The one carrying first; a benched one stays named with its state in a
    // word, and why in full for a screen reader and as its tooltip.
    const items = (): HTMLElement[] => within(nets).getAllByRole('listitem')
    expect(items().map((n) => n.textContent)).toEqual(['Ethernet7.00 MB/s', 'Wi-FiUnavailableServer refused requests from this network'])
    expect(items()[1].title).toBe('Wi-Fi · Server refused requests from this network')
    // Only the one carrying is counted as active; "+N" counts networks carrying
    // bytes (owner addendum), so the benched ones past two are not in it.
    expect(document.querySelector('.pw-rail-title')!.textContent).toBe('Volt Boost · 1 network active')
    expect(document.querySelector('.pw-rail-more')).toBeNull()
    // More Details lists every one with why.
    fireEvent.click(screen.getByRole('button', { name: 'More Details' }))
    const table = document.querySelector('.pw-nettable') as HTMLElement
    expect(Array.from(table.querySelectorAll('tr')).map((r) => r.lastElementChild!.textContent)).toEqual(['Active', 'Server refused requests from this network', 'Reconnecting…', "Server doesn't support byte ranges", 'Temporarily unavailable'])
    fireEvent.click(screen.getByRole('button', { name: 'Less Details' }))
    // Back from probation and delivering: its reason goes with it.
    const back = benched.sources.map((s) => (s.interfaceId === 2 ? { ...s, speed: 3 * MIB, connections: 4, state: 'healthy' as const, failure: null } : s))
    act(() => store.set(view([{ ...benched, sources: back }])))
    await waitFor(() => expect(within(screen.getByRole('list', { name: 'Networks' })).getAllByRole('listitem')[1].textContent).toBe('Wi-Fi3.00 MB/s'))
  })

  it('a network getting a link of its own says so, and one that joined with it shows its speed', async () => {
    // A file host that issues links per network (MediaFire): Wi-Fi was turned
    // away with Ethernet's link and is getting its own.
    const d = {
      ...active,
      speed: 7 * MIB,
      sources: [
        { interfaceId: 1, name: 'Ethernet', localIp: null, speed: 7 * MIB, bytes: 1, connections: 16, state: 'healthy' as const },
        { interfaceId: 2, name: 'Wi-Fi', localIp: null, speed: 0, bytes: 0, connections: 0, state: 'warming' as const, source: 'refreshing' as const }
      ]
    }
    const { store } = await renderWith(<ProgressWindow />, { view: view([d]) })
    const nets = await screen.findByRole('list', { name: 'Networks' })
    const rows = (): (string | null)[] => within(nets).getAllByRole('listitem').map((n) => n.textContent)
    expect(rows()).toEqual(['Ethernet7.00 MB/s', 'Wi-FiRefreshingRefreshing download link…'])
    const wifi = (over: object) => view([{ ...d, sources: [d.sources[0], { ...d.sources[1], ...over }] }])
    act(() => store.set(wifi({ source: 'verifying' })))
    await waitFor(() => expect(rows()[1]).toBe('Wi-FiVerifyingVerifying source…'))
    // Proven the same file: it downloads with its own link like any other.
    act(() => store.set(wifi({ source: 'own', state: 'healthy', speed: 3 * MIB, connections: 8 })))
    await waitFor(() => expect(rows()[1]).toBe('Wi-Fi3.00 MB/s'))
    // Its link served another file; or no link could be had.
    act(() => store.set(wifi({ source: 'failed', state: 'offline', speed: 0, connections: 0, failure: 'source_mismatch' })))
    await waitFor(() => expect(rows()[1]).toBe('Wi-FiUnavailableThis network got a different file'))
    act(() => store.set(wifi({ source: 'failed', state: 'offline', speed: 0, connections: 0, failure: 'source_unavailable' })))
    await waitFor(() => expect(rows()[1]).toBe('Wi-FiUnavailableUnable to refresh download link'))
  })

  it('invents nothing: no connections or networks when the Core reports none, no percentage without a size', async () => {
    await renderWith(<ProgressWindow />, { view: view([item({ id: 1, state: 'downloading', total: null, done: 5000, speed: 1000 })]) })
    await screen.findByText('file-1.zip')
    expect(within(screen.getByText('Connections').parentElement!).getByText('—')).toBeTruthy()
    expect(screen.queryByRole('list', { name: 'Networks' })).toBeNull()
    expect(document.querySelector('.pw-pct')!.textContent).toBe('—')
    expect(screen.getByRole('progressbar').getAttribute('aria-valuenow')).toBeNull()
    expect(screen.getByRole('progressbar').className).toContain('indeterminate')
  })

  it('Pause and Resume are the Core’s commands; More Details opens in place, Advanced Settings opens the window', async () => {
    const { store } = await renderWith(<ProgressWindow />, { view: view([active]) })
    fireEvent.click(await screen.findByRole('button', { name: 'Pause' }))
    await waitFor(() => expect(ipc.called('pause_download')).toEqual([{ id: 1 }]))
    act(() => store.set(view([{ ...active, state: 'paused', speed: 0, eta: null }])))
    fireEvent.click(await screen.findByRole('button', { name: 'Resume' }))
    await waitFor(() => expect(ipc.called('resume_download')).toEqual([{ id: 1 }]))
    const details = screen.getByRole('button', { name: 'More Details' })
    expect(details.getAttribute('aria-expanded')).toBe('false')
    fireEvent.click(details)
    expect(details.getAttribute('aria-expanded')).toBe('true')
    expect(screen.getByText('Transfer efficiency')).toBeTruthy()
    expect(screen.getByText('Wire speed')).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Advanced Settings' }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'properties', download: 1 } }))
    fireEvent.click(screen.getByRole('button', { name: /^Open Folder$/ }))
    await waitFor(() => expect(ipc.called('reveal_download')).toEqual([{ id: 1 }]))
  })

  it('Stop keeps the data: it pauses, never cancels, and closes the window', async () => {
    await renderWith(<ProgressWindow />, { view: view([active]) })
    const stop = await screen.findByRole('button', { name: 'Stop' })
    expect(stop.title).toBe('Stop the transfer and keep what has been downloaded')
    expect(stop.className).not.toContain('danger')
    fireEvent.click(stop)
    await waitFor(() => expect(ipc.called('pause_download')).toEqual([{ id: 1 }]))
    expect(ipc.called('cancel_download')).toEqual([])
    await waitFor(() => expect(windowApi.close).toHaveBeenCalled())
  })

  it('stopping a download the server cannot resume asks first, and the safe answer keeps downloading', async () => {
    await renderWith(<ProgressWindow />, { view: view([{ ...active, restartsOnResume: true }]) })
    fireEvent.click(await screen.findByRole('button', { name: 'Stop' }))
    const dialog = await screen.findByRole('alertdialog')
    expect(dialog.textContent).toContain('from the beginning')
    fireEvent.click(within(dialog).getByRole('button', { name: 'Keep Downloading' }))
    await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull())
    expect(ipc.called('pause_download')).toEqual([])
    fireEvent.click(screen.getByRole('button', { name: 'Stop' }))
    fireEvent.click(within(await screen.findByRole('alertdialog')).getByRole('button', { name: 'Stop Download' }))
    await waitFor(() => expect(ipc.called('pause_download')).toEqual([{ id: 1 }]))
    expect(ipc.called('cancel_download')).toEqual([])
  })

  it('draws the speed of the last minute while it transfers, and adds nothing while paused', async () => {
    vi.useFakeTimers()
    const { store } = await renderWith(<ProgressWindow />, { view: view([active]) })
    await act(async () => void vi.advanceTimersByTime(3100))
    const chart = screen.getByRole('img', { name: /^Current 84\.0 MB\/s, peak 84\.0 MB\/s, average 84\.0 MB\/s$/ })
    expect(chart).toBeTruthy()
    expect(screen.getByRole('region', { name: 'Throughput' })).toBeTruthy()
    act(() => store.set(view([{ ...active, state: 'paused', speed: 0, eta: null }])))
    await act(async () => void vi.advanceTimersByTime(5000))
    // History kept, and no zero appended for the pause.
    expect(screen.getByRole('img', { name: /average 84\.0 MB\/s$/ })).toBeTruthy()
    vi.useRealTimers()
  })

  it('names the source as the Core presents it, never its path, query or login', async () => {
    const signed = { ...active, url: 'https://user:pw@cdn.example.com/files/a.iso?token=s3cr3t&sig=abc', sourceView: { label: 'example.com', origin: 'site' as const, health: 'verified' as const } }
    await renderWith(<ProgressWindow />, { view: view([signed]) })
    // The header's canonical source, and the context line: identity and health together.
    expect((await screen.findAllByText('example.com')).length).toBe(2)
    expect(within(document.querySelector('.pw-context') as HTMLElement).getByText('Source answered')).toBeTruthy()
    const text = document.body.textContent ?? ''
    for (const secret of ['s3cr3t', 'token=', 'user:pw', '/files/', 'cdn.example.com']) expect(text).not.toContain(secret)
  })

  it('a network refreshing or verifying its link says so, and so does the source line, while the others carry on', async () => {
    const d = {
      ...active,
      sourceView: { label: 'Lumen Share', origin: 'site' as const, health: 'refreshing' as const },
      sources: [
        { interfaceId: 1, name: 'Ethernet', localIp: null, speed: 7 * MIB, bytes: 1, connections: 16, state: 'healthy' as const },
        { interfaceId: 2, name: 'Wi-Fi', localIp: null, speed: 0, bytes: 0, connections: 0, state: 'warming' as const, source: 'refreshing' as const }
      ]
    }
    const { store } = await renderWith(<ProgressWindow />, { view: view([d]) })
    const source = (): HTMLElement => document.querySelector('.pw-context') as HTMLElement
    expect(await within(source()).findByText('Refreshing source…')).toBeTruthy()
    expect(within(source()).getByText('Lumen Share')).toBeTruthy()
    act(() => store.set(view([{ ...d, sourceView: { ...d.sourceView, health: 'verifying' } }])))
    await waitFor(() => expect(within(source()).getByText('Verifying source…')).toBeTruthy())
    // The network that delivers is unaffected: its speed.
    expect(within(screen.getByRole('list', { name: 'Networks' })).getAllByRole('listitem')[0].textContent).toBe('Ethernet7.00 MB/s')
  })

  it('once the Core says cancelled, it says so and closes by itself', async () => {
    const { store } = await renderWith(<ProgressWindow />, { view: view([active]) })
    await screen.findByText('ubuntu-24.04-desktop-amd64.iso')
    vi.useFakeTimers()
    act(() => store.set(view([{ ...active, state: 'cancelled', speed: 0 }])))
    expect(screen.getByRole('status').textContent).toBe('Cancelled')
    expect(screen.queryByRole('button', { name: 'Pause' })).toBeNull()
    expect(windowApi.close).not.toHaveBeenCalled()
    await act(async () => void (await vi.advanceTimersByTimeAsync(CANCELLED_CLOSE_MS + 50)))
    expect(windowApi.close).toHaveBeenCalledTimes(1)
  })

  it('a removed download closes its window', async () => {
    const { store } = await renderWith(<ProgressWindow />, { view: view([active]) })
    await screen.findByText('ubuntu-24.04-desktop-amd64.iso')
    act(() => store.set(view([])))
    await waitFor(() => expect(windowApi.close).toHaveBeenCalled())
  })

  it('a failure shows the reason and offers Retry', async () => {
    await renderWith(<ProgressWindow />, { view: view([{ ...active, state: 'failed', error: { kind: 'network', message: 'reset', retryable: true } }]) })
    expect(await screen.findByText(/network/i)).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Retry' }))
    await waitFor(() => expect(ipc.called('resume_download')).toEqual([{ id: 1 }]))
  })

  it('facets are per protocol, so a torrent phase adds its own without touching the window', () => {
    expect(TRANSFER_FACETS.map((f) => [f.id, f.needs])).toEqual([['connections', 'connections'], ['networks', 'multiLink']])
    // Chosen by capability: a media transfer has neither.
    expect(facetsFor(item({ id: 9, protocol: 'media' }))).toEqual([])
    expect(facetsFor(item({ id: 9, protocol: 'http' })).map((f) => f.id)).toEqual(['connections', 'networks'])
  })
})

describe('Progress window → completion window', () => {
  const done = { ...active, state: 'completed' as const, done: 4 * GIB, speed: 0, eta: null, boost: null, sources: [] }

  it('the same window turns into Download complete, with the Core’s timing', async () => {
    ipc.handlers.set('get_download', () => ({ transfer_millis: 50_000, completed_at_unix: 1 }))
    const { store } = await renderWith(<ProgressWindow />, { view: view([active]) })
    await screen.findByRole('button', { name: 'Pause' })
    act(() => store.set(view([done])))
    expect(await screen.findByText('Download complete')).toBeTruthy()
    // The size and how long it took, from the Core's 50 s: one quiet line.
    const facts = document.querySelector('.cw-facts') as HTMLElement
    await waitFor(() => expect(facts.textContent).toBe('4.00 GB·Completed in 0:50'))
    // Completion is not another dashboard: no speed, average, time left or
    // percentage in the window until Details is opened.
    expect(screen.queryByText('81.9 MB/s')).toBeNull()
    expect(document.querySelector('.tool-body')!.textContent).not.toMatch(/%|left|MB\/s/)
    // Where the file is: the whole path the Core published, file name and all.
    const path = document.querySelector('.cw-path') as HTMLElement
    expect(path.textContent).toBe(String.raw`C:\Downloads\ubuntu-24.04-desktop-amd64.iso`)
    expect(path.getAttribute('title')).toBe(String.raw`C:\Downloads\ubuntu-24.04-desktop-amd64.iso`)
    // Stays until closed, by default.
    expect(screen.queryByText(/Closes in/)).toBeNull()
    // Details at the start; Close, Open Folder and Open File at the end, the
    // primary one last (Windows order). Logical order, so RTL mirrors it.
    const actions = Array.from(document.querySelectorAll('.tool-buttons .btn')) as HTMLElement[]
    expect(actions.map((b) => b.textContent)).toEqual(['Details', 'Close', 'Open Folder', 'Open File'])
    expect(actions[0].getAttribute('aria-expanded')).toBe('false')
    expect(actions[1].className).not.toMatch(/danger|primary/)
    expect(screen.getByRole('button', { name: 'Open File' }).className).toContain('btn-primary')
    expect(windowApi.close).not.toHaveBeenCalled()
  })

  it('a long path stays on one line: the file name kept, the folders given up first, the whole path in the tooltip', async () => {
    const deep = {
      ...done,
      destination: String.raw`C:\Users\someone\Downloads\a very long folder name\and another one\and one more for luck\file.iso`
    }
    ipc.handlers.set('get_download', () => ({ transfer_millis: 50_000 }))
    await renderWith(<ProgressWindow />, { view: view([deep]) })
    await screen.findByText('Download complete')
    const path = document.querySelector('.cw-path') as HTMLElement
    expect(path.getAttribute('title')).toBe(deep.destination)
    // Two boxes: the folders (which ellipse first) and the file's own name.
    // jsdom loads no stylesheet, so what is checked here is the markup; the
    // rendering is checked in the real window.
    expect(path.querySelector('.pw-path-head')!.textContent).toBe(String.raw`C:\Users\someone\Downloads\a very long folder name\and another one\and one more for luck`)
    expect(path.querySelector('.pw-path-tail')!.textContent).toBe(String.raw`\file.iso`)
    // A Windows path reads left to right even when the window does not.
    expect(path.getAttribute('dir')).toBe('ltr')
    expect(path.tagName.toLowerCase()).toBe('bdi')
  })

  it('a long or non-Latin name is clamped rather than allowed to grow the window', async () => {
    const long = {
      ...done,
      name: 'Annual-Engineering-All-Hands-Recording-2026-Session-Three-Final-Edited-Version-With-Captions.mp4'
    }
    ipc.handlers.set('get_download', () => ({ transfer_millis: 50_000 }))
    await renderWith(<ProgressWindow />, { view: view([long]) })
    await screen.findByText('Download complete')
    const name = screen.getByTitle(long.name)
    expect(name.tagName.toLowerCase()).toBe('bdi')
    // The paragraph carries the window's direction and the clamping; the
    // name's own direction must not move the box it sits in.
    expect(name.parentElement?.className).toContain('pw-name')
    // The whole name is reachable even when the two lines cannot show it.
    expect(name.getAttribute('title')).toBe(long.name)
    expect(name.textContent).toBe(long.name)
  })

  it('Enter opens the file and Escape closes the window', async () => {
    ipc.handlers.set('get_download', () => ({ transfer_millis: 50_000 }))
    await renderWith(<ProgressWindow />, { view: view([done]) })
    await screen.findByText('Download complete')

    fireEvent.keyDown(document, { key: 'Enter' })
    await waitFor(() => expect(ipc.called('open_download').length > 0).toBe(true))

    fireEvent.keyDown(document, { key: 'Escape' })
    await waitFor(() => expect(windowApi.close).toHaveBeenCalled())
  })

  it('without the Core’s timing it shows no time and no average', async () => {
    ipc.handlers.set('get_download', () => ({}))
    await renderWith(<ProgressWindow />, { view: view([done]) })
    await screen.findByText('Download complete')
    await new Promise((r) => setTimeout(r, 50))
    expect(screen.queryByText('Time taken')).toBeNull()
    expect(screen.queryByText('Average speed')).toBeNull()
  })

  it('Open File opens the file and closes; Open Folder reveals it; Close only closes the window', async () => {
    await renderWith(<ProgressWindow />, { view: view([done]) })
    fireEvent.click(await screen.findByRole('button', { name: 'Open Folder' }))
    await waitFor(() => expect(ipc.called('reveal_download')).toEqual([{ id: 1 }]))
    expect(windowApi.close).not.toHaveBeenCalled()
    // The button row's Close (the title bar has the window's own as well).
    fireEvent.click(within(document.querySelector('.tool-buttons') as HTMLElement).getByRole('button', { name: 'Close' }))
    await waitFor(() => expect(windowApi.close).toHaveBeenCalledTimes(1))
    expect(ipc.called('remove_download')).toEqual([])
    expect(ipc.called('remove_download_undoable')).toEqual([])
    fireEvent.click(screen.getByRole('button', { name: 'Open File' }))
    await waitFor(() => expect(ipc.called('open_download')).toEqual([{ id: 1, confirmed: false }]))
    await waitFor(() => expect(windowApi.close).toHaveBeenCalledTimes(2))
  })

  it('closes itself after the chosen seconds when set to, and not before', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true })
    await renderWith(<ProgressWindow />, { view: view([done]), prefs: { completionClose: 'auto', completionCloseSeconds: 5 } })
    expect(await screen.findByText('Closes in 5 seconds')).toBeTruthy()
    await act(async () => void (await vi.advanceTimersByTimeAsync(4000)))
    expect(windowApi.close).not.toHaveBeenCalled()
    expect(screen.getByText(/Closes in 1 second/)).toBeTruthy()
    await act(async () => void (await vi.advanceTimersByTimeAsync(1300)))
    expect(windowApi.close).toHaveBeenCalledTimes(1)
  })

  it('stays open indefinitely in the default mode', async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true })
    await renderWith(<ProgressWindow />, { view: view([done]) })
    await screen.findByText('Download complete')
    await act(async () => void (await vi.advanceTimersByTimeAsync(120_000)))
    expect(windowApi.close).not.toHaveBeenCalled()
  })

  it('with completion windows off, an open Progress window closes when it finishes', async () => {
    const { store } = await renderWith(<ProgressWindow />, { view: view([active]), prefs: { showCompletionWindow: false } })
    await screen.findByRole('button', { name: 'Pause' })
    act(() => store.set(view([done])))
    await waitFor(() => expect(windowApi.close).toHaveBeenCalledTimes(1))
  })

  it('in Egyptian Arabic the window is translated and numbers stay left-to-right', async () => {
    await renderWith(<ProgressWindow />, { view: view([active]), locale: 'ar-EG' })
    expect(await screen.findByText('تنزيل')).toBeTruthy()
    expect(screen.getByRole('button', { name: 'إيقاف مؤقت' })).toBeTruthy()
    for (const n of screen.getAllByText(speed(84 * MIB, 'ar-EG'))) expect(n.closest('[dir="ltr"]')).toBeTruthy()
    // The sentence runs right to left; only the sizes are left to right.
    const size = screen.getByText(bytes(GIB, 'ar-EG'))
    expect(size.getAttribute('dir')).toBe('ltr')
    expect(size.parentElement!.textContent).toBe(`${bytes(GIB, 'ar-EG')} من ${bytes(4 * GIB, 'ar-EG')}`)
    expect(size.parentElement!.closest('[dir="ltr"]')).toBeNull()
    expect(screen.getByRole('list', { name: 'الشبكات' })).toBeTruthy()
  })
})

describe('the main window and a Progress window stay in step through the Core', () => {
  const summary = (state: string, extra: Record<string, unknown> = {}) => ({
    id: 1, url: 'https://example.com/big.iso', file_name: 'big.iso', destination: 'C:\\dl\\big.iso', state,
    total_bytes: 1000, downloaded_bytes: 400, speed_bps: state === 'downloading' ? 100 : 0, eta_seconds: null, created_at_unix: 1,
    error: null, hold: null, retrying: false, queue_id: 1, waiting: null, category: 'other', metered_available: false, ...extra
  })
  const snapshot = (d: unknown) => ({
    contract_version: 3, downloads: [d], interfaces: [], aggregate_speed_bps: 0, schedule: [], categories: [], default_download_dir: '',
    settings: { global_limit_bps: null, acceleration: 'automatic', metered_networks: 'ask', download_dir: null, category_folders: false, max_connections_per_download: null, proxy: null },
    queues: [{ id: 1, name: 'Main', max_active: 3, limit_bps: null, running: true, order: [1] }]
  })

  it('Pause in one, Resume in the other, progress in both: two windows, two stores, one Core', async () => {
    let core = snapshot(summary('downloading'))
    ipc.handlers.set('contract_version', () => 3)
    ipc.handlers.set('get_snapshot', () => core)
    const mainStore = new CoreStore()
    const progressStore = new CoreStore()
    await mainStore.start({ progress: true })
    await progressStore.start({ progress: true })
    await renderWith(<MainWindow />, { store: mainStore })
    const grid = await screen.findByRole('grid')
    const { container } = await renderWith(<ProgressWindow />, { store: progressStore })
    const progress = within(container)
    const mainRow = (): HTMLElement => within(grid).getByText('big.iso').closest('[role="row"]') as HTMLElement

    // Progress → Core → both.
    fireEvent.click(await progress.findByRole('button', { name: 'Pause' }))
    await waitFor(() => expect(ipc.called('pause_download')).toEqual([{ id: 1 }]))
    core = snapshot(summary('paused'))
    act(() => ipc.emit('voltget://download_state_changed', { id: 1, state: 'paused' }))
    await waitFor(() => expect(within(mainRow()).getByText('Paused')).toBeTruthy())
    await progress.findByRole('button', { name: 'Resume' })

    // Main → Core → both.
    fireEvent.mouseDown(mainRow(), { button: 0 })
    fireEvent.click(screen.getByTitle('Resume the selected downloads'))
    await waitFor(() => expect(ipc.called('resume_download')).toEqual([{ id: 1 }]))
    // A single Resume shows that download's progress (the shell decides when).
    await waitFor(() => expect(ipc.called('lifecycle_watch')).toEqual([{ id: 1 }]))
    core = snapshot(summary('downloading'))
    act(() => ipc.emit('voltget://download_state_changed', { id: 1, state: 'downloading' }))
    await progress.findByRole('button', { name: 'Pause' })
    await waitFor(() => expect(within(mainRow()).getByText('Downloading')).toBeTruthy())

    // Live numbers come from the same event to both.
    act(() =>
      ipc.emit('voltget://download_progress', { id: 1, state: 'downloading', downloaded_bytes: 700, total_bytes: 1000, speed_bps: 5_000_000, eta_seconds: 3, multi_link_active: false, per_interface: [] })
    )
    await waitFor(() => expect(progress.getByText('70%')).toBeTruthy())
    await waitFor(() => expect(within(mainRow()).getByText('70%')).toBeTruthy())

    // Cancel from the main window: the Progress window follows the Core.
    core = snapshot(summary('cancelled', { downloaded_bytes: 0 }))
    act(() => ipc.emit('voltget://download_state_changed', { id: 1, state: 'cancelled' }))
    await waitFor(() => expect(progress.getByRole('status').textContent).toBe('Cancelled'))
    mainStore.dispose()
    progressStore.dispose()
  })

  it('a benched network’s reason travels from the Core’s progress event to the window', async () => {
    ipc.handlers.set('contract_version', () => 3)
    ipc.handlers.set('get_snapshot', () => snapshot(summary('downloading')))
    const store = new CoreStore()
    await store.start({ progress: true })
    const { container } = await renderWith(<ProgressWindow />, { store })
    const progress = within(container)
    await progress.findByRole('button', { name: 'Pause' })
    const link = (id: number, name: string, bps: number, state: string, failure?: string, http_status?: number) => ({
      interface_id: id, name, kind: 'ethernet', local_ip: null, connections: bps ? 8 : 0, useful_bps: bps, state, failure, http_status
    })
    act(() =>
      ipc.emit('voltget://download_progress', {
        id: 1, state: 'downloading', downloaded_bytes: 700, total_bytes: 1000, speed_bps: 5_000_000, eta_seconds: 3, multi_link_active: false, per_interface: [],
        volt_boost: { ...boost([]), interfaces: [link(1, 'Ethernet', 5 * MIB, 'healthy'), link(2, 'Wi-Fi', 0, 'offline', 'refused', 302)] }
      })
    )
    const nets = await progress.findByRole('list', { name: 'Networks' })
    await waitFor(() => expect(within(nets).getAllByRole('listitem').map((n) => n.textContent)).toEqual(['Ethernet5.00 MB/s', 'Wi-FiUnavailableServer refused requests from this network']))
    store.dispose()
  })
})

describe('Cancel All', () => {
  const library = [
    item({ id: 1, name: 'a.iso', state: 'downloading' }),
    item({ id: 2, name: 'b.iso', state: 'downloading' }),
    item({ id: 3, name: 'later.zip', state: 'queued' }),
    item({ id: 4, name: 'done.pdf', state: 'completed', done: 1000 })
  ]
  const openCancelAll = async (): Promise<void> => {
    fireEvent.mouseDown(screen.getByRole('menuitem', { name: 'Downloads' }))
    fireEvent.click(screen.getByRole('menuitem', { name: 'Cancel All…' }))
  }

  it('asks with the Core’s count, keeps downloading on the safe answer, then sends one Core command', async () => {
    // The Core's list, deliberately not what the rows alone would suggest.
    ipc.handlers.set('cancel_all_candidates', () => [2, 1])
    ipc.handlers.set('cancel_all', () => 2)
    await renderWith(<MainWindow />, { view: view(library) })
    await screen.findByText('a.iso')
    await openCancelAll()
    const dialog = await screen.findByRole('alertdialog')
    expect(within(dialog).getByText('Cancel all active downloads?')).toBeTruthy()
    expect(within(dialog).getByText('This will discard the partial data of 2 downloads. They cannot be resumed.')).toBeTruthy()
    expect(within(dialog).getAllByRole('button').map((b) => b.textContent)).toEqual(['Keep Downloading', 'Cancel 2 Downloads'])
    // Enter on the default does nothing destructive.
    expect(document.activeElement?.textContent).toBe('Keep Downloading')
    fireEvent.click(within(dialog).getByRole('button', { name: 'Keep Downloading' }))
    await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull())
    expect(ipc.called('cancel_all')).toEqual([])

    await openCancelAll()
    fireEvent.click(within(await screen.findByRole('alertdialog')).getByRole('button', { name: 'Cancel 2 Downloads' }))
    await waitFor(() => expect(ipc.called('cancel_all')).toEqual([{ ids: [2, 1] }]))
    // One authoritative command, not a loop over rows.
    expect(ipc.called('cancel_download')).toEqual([])
  })

  it('with nothing active, there is nothing to confirm', async () => {
    ipc.handlers.set('cancel_all_candidates', () => [])
    await renderWith(<MainWindow />, { view: view([library[0]]) })
    await screen.findByText('a.iso')
    await openCancelAll()
    expect(await screen.findByText('No downloads are active.')).toBeTruthy()
    expect(screen.queryByRole('alertdialog')).toBeNull()
    expect(ipc.called('cancel_all')).toEqual([])
  })

  it('is greyed out when nothing is transferring, and sits after Pause All in the Downloads menu', async () => {
    await renderWith(<MainWindow />, { view: view(library.slice(2)) })
    await screen.findByText('later.zip')
    fireEvent.mouseDown(screen.getByRole('menuitem', { name: 'Downloads' }))
    const items = screen.getAllByRole('menuitem').map((m) => m.textContent ?? '')
    const at = (s: string): number => items.findIndex((x) => x.startsWith(s))
    expect(at('Resume All')).toBeLessThan(at('Pause All'))
    expect(at('Pause All')).toBeLessThan(at('Cancel All…'))
    expect(screen.getByRole('menuitem', { name: 'Cancel All…' }).getAttribute('aria-disabled')).toBe('true')
    expect(screen.queryByRole('menuitem', { name: /Stop All/ })).toBeNull()
  })
})

describe('starting downloads and their Progress windows', () => {
  const probe = { final_url: 'https://example.com/a.zip', file_name: 'a.zip', size: 2048, content_type: 'application/zip', range_capable: true, category: 'archives' }

  it('Download Now asks the shell to show its progress; the Add window closes', async () => {
    ipc.handlers.set('probe_url', () => probe)
    ipc.handlers.set('create_download', () => 42)
    await renderWith(<AddWindow />, { view: view([]) })
    fireEvent.change(screen.getByLabelText('URL'), { target: { value: 'https://example.com/a.zip' } })
    await screen.findByText('2.00 KB', {}, { timeout: 3000 })
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    await waitFor(() => expect(ipc.called('lifecycle_watch')).toEqual([{ id: 42 }]))
    await waitFor(() => expect(windowApi.close).toHaveBeenCalled())
    // The watch comes after the download exists.
    const order = ipc.calls.map((c) => c.cmd)
    expect(order.indexOf('create_download')).toBeLessThan(order.indexOf('lifecycle_watch'))
  })

  it('Download Later shows nothing until the user starts it', async () => {
    ipc.handlers.set('probe_url', () => probe)
    ipc.handlers.set('create_download', () => 43)
    await renderWith(<AddWindow />, { view: view([]) })
    fireEvent.change(screen.getByLabelText('URL'), { target: { value: 'https://example.com/a.zip' } })
    await screen.findByText('2.00 KB', {}, { timeout: 3000 })
    fireEvent.click(screen.getByRole('button', { name: 'Download Later' }))
    await waitFor(() => expect(windowApi.close).toHaveBeenCalled())
    expect(ipc.called('lifecycle_watch')).toEqual([])
  })

  it('Resume of several at once, and Resume All, open no window each', async () => {
    const paused = [item({ id: 1, name: 'a.iso', state: 'paused', done: 5 }), item({ id: 2, name: 'b.iso', state: 'paused', done: 5 })]
    await renderWith(<MainWindow />, { view: view(paused) })
    await screen.findByText('a.iso')
    fireEvent.keyDown(screen.getByRole('grid'), { key: 'a', ctrlKey: true })
    fireEvent.click(screen.getByTitle('Resume the selected downloads — 2 selected'))
    await waitFor(() => expect(ipc.called('resume_download')).toHaveLength(2))
    fireEvent.mouseDown(screen.getByRole('menuitem', { name: 'Downloads' }))
    fireEvent.click(screen.getByRole('menuitem', { name: 'Resume All' }))
    await waitFor(() => expect(ipc.called('resume_all')).toHaveLength(1))
    expect(ipc.called('lifecycle_watch')).toEqual([])
  })

  it('Show Progress is offered only where it means something', async () => {
    const lib = [item({ id: 1, name: 'run.iso', state: 'downloading' }), item({ id: 2, name: 'done.pdf', state: 'completed', done: 1000 })]
    await renderWith(<MainWindow />, { view: view(lib) })
    const grid = await screen.findByRole('grid')
    fireEvent.contextMenu(within(grid).getByText('run.iso'))
    fireEvent.click(await screen.findByRole('menuitem', { name: 'Show Progress' }))
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'progress', download: 1 } }))
    fireEvent.contextMenu(within(grid).getByText('done.pdf'))
    await screen.findByRole('menuitem', { name: 'Open' })
    expect(screen.queryByRole('menuitem', { name: 'Show Progress' })).toBeNull()
  })
})

describe('Options › Downloads: download windows', () => {
  it('both windows are on by default, completion stays open, and each choice is stored', async () => {
    await renderWith(<DownloadsPanel />, { view: view([]) })
    const progress = (await screen.findByRole('checkbox', { name: /Show progress window when a download starts/ })) as HTMLInputElement
    const completion = screen.getByRole('checkbox', { name: /Show download completion window/ }) as HTMLInputElement
    expect(progress.checked && completion.checked).toBe(true)
    expect((screen.getByRole('radio', { name: 'Stay open until I close it' }) as HTMLInputElement).checked).toBe(true)
    const seconds = screen.getByRole('combobox', { name: 'Seconds before it closes' }) as HTMLSelectElement
    expect(seconds.disabled).toBe(true)
    expect(seconds.value).toBe('5')
    // No zero, no sub-second, nothing past the shell's bound.
    expect([...seconds.options].map((o) => Number(o.value))).toEqual([3, 5, 10, 15, 30, 60])

    fireEvent.click(screen.getByRole('radio', { name: /Close automatically after/ }))
    await waitFor(() => expect(ipc.called('ui_prefs_set').at(-1)).toEqual({ patch: { completionClose: 'auto' } }))
    fireEvent.click(progress)
    await waitFor(() => expect(ipc.called('ui_prefs_set').at(-1)).toEqual({ patch: { showProgressWindow: false } }))
    fireEvent.click(completion)
    await waitFor(() => expect(ipc.called('ui_prefs_set').at(-1)).toEqual({ patch: { showCompletionWindow: false } }))
  })

  it('a stored delay outside the bounds is not trusted', async () => {
    const { readPrefs } = await import('../tauri/native')
    expect(readPrefs({ completionCloseSeconds: 0 }).completionCloseSeconds).toBe(5)
    expect(readPrefs({ completionCloseSeconds: 2.5 }).completionCloseSeconds).toBe(5)
    expect(readPrefs({ completionCloseSeconds: 3600 }).completionCloseSeconds).toBe(5)
    expect(readPrefs({ completionCloseSeconds: 10 }).completionCloseSeconds).toBe(10)
    expect(readPrefs({}).showProgressWindow && readPrefs({}).showCompletionWindow).toBe(true)
    expect(readPrefs({}).completionClose).toBe('stay')
  })
})
