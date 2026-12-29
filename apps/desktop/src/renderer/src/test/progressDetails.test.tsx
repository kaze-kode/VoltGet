// SPDX-License-Identifier: AGPL-3.0-only
/**
 * More Details: the same Progress window grown downwards, the compact part
 * kept as it was. One checkbox per file only where inclusion can change,
 * folders ticking as one with a mixed state between, never down to no file;
 * an HTTP download's one file with nothing to tick; and the window given back
 * the height it had on Less Details.
 */
import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { afterEach, describe, expect, it } from 'vitest'
import { cleanup, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { DETAILS_MAX_PX, ProgressWindow } from '../windows/ProgressWindow'
import type { CoreTorrentFile, CoreTorrentSummary } from '../tauri/contract'
import type { DownloadItem } from '../tauri/store'

const MIB = 1024 * 1024

afterEach(() => {
  delete window.__VOLTGET_WINDOW__
})

const summary: CoreTorrentSummary = { phase: 'downloading', info_hash: 'ab'.repeat(20), uploaded_bytes: 0, upload_bps: 0, peers_connected: 3, peers_known: 9 }
const file = (index: number, path: string, length: number, selected: boolean, done = 0): CoreTorrentFile => ({ index, path, length, selected, priority: selected ? 'normal' : 'skip', downloaded_bytes: done })
const torrent = (p: Partial<DownloadItem> = {}): DownloadItem =>
  item({ id: 1, name: 'Ubuntu', protocol: 'bittorrent' as never, state: 'downloading', total: 100 * MIB, done: 40 * MIB, speed: MIB, torrent: summary, ...p })

async function openDetails(d: DownloadItem, files: CoreTorrentFile[] | null) {
  ipc.handlers.set('get_download', () => (files ? { torrent: { info_hash: 'ab'.repeat(20), files, trackers: [], total_bytes: 0, piece_length: 0, uploaded_bytes: 0 } } : { final_url: d.url, range_capable: true }))
  ipc.handlers.set('torrent_health', () => null)
  window.__VOLTGET_WINDOW__ = { kind: 'progress', download: d.id, args: null }
  const r = await renderWith(<ProgressWindow />, { view: view([d]) })
  await screen.findAllByText(d.name)
  fireEvent.click(screen.getByRole('button', { name: 'More Details' }))
  return r
}

const rows = () => within(screen.getByRole('table', { name: 'Files' })).getAllByRole('row').slice(1)

describe('More Details', () => {
  it('opens below the compact part, which stays: the V, the graph, the percentage and the bar are all still there', async () => {
    const { container } = await openDetails(torrent(), [file(0, 'Ubuntu/a.iso', 90 * MIB, true, 40 * MIB), file(1, 'Ubuntu/SUMS', 1, false)])
    for (const part of ['.pw-hero', '.pw-graph', '.pw-pct', '.pw-range', '.pw-context']) expect(container.querySelector(part), part).toBeTruthy()
    // After them, in this order: the files, then where and what.
    const details = container.querySelector('#pw-details') as HTMLElement
    expect(details.previousElementSibling!.classList.contains('pw-context')).toBe(true)
    await waitFor(() => expect(Array.from(details.querySelectorAll('h3')).map((h) => h.textContent)).toEqual(['Files(2)', 'Destination', 'Transfer details']))
  })

  it('a multi-file torrent: one checkbox per file and per folder, a mixed folder, excluded files not downloaded', async () => {
    await openDetails(torrent(), [file(0, 'Ubuntu/a.iso', 90 * MIB, true, 40 * MIB), file(1, 'Ubuntu/SUMS', 256, false), file(2, 'Ubuntu/docs/README', 2048, true)])
    await waitFor(() => expect(rows()).toHaveLength(5))
    const text = rows().map((r) => r.textContent)
    expect(text[0]).toContain('Ubuntu')
    expect(text[2]).toContain('Not downloaded')
    // One checkbox in each row, never a second one for selecting the row.
    for (const r of rows()) expect(within(r).getAllByRole('checkbox')).toHaveLength(1)
    const folder = within(rows()[0]).getByRole('checkbox')
    expect(folder.getAttribute('aria-checked')).toBe('mixed')
    expect((folder as HTMLInputElement).indeterminate).toBe(true)
  })

  it('unticking a file asks the Core for the rest; unticking the last one is refused, nothing sent', async () => {
    await openDetails(torrent(), [file(0, 'a.iso', 90 * MIB, true), file(1, 'b.txt', 10, true)])
    await waitFor(() => expect(rows()).toHaveLength(2))
    fireEvent.click(within(rows()[1]).getByRole('checkbox'))
    await waitFor(() => expect(ipc.called('set_torrent_files')).toEqual([{ id: 1, files: [0] }]))
  })

  it('never down to no file', async () => {
    await openDetails(torrent(), [file(0, 'a.iso', 90 * MIB, true), file(1, 'b.txt', 10, false)])
    await waitFor(() => expect(rows()).toHaveLength(2))
    fireEvent.click(within(rows()[0]).getByRole('checkbox'))
    expect(await screen.findByText('Keep at least one file.')).toBeTruthy()
    expect(ipc.called('set_torrent_files')).toEqual([])
  })

  it('a one-file torrent and an HTTP download: the file, with nothing to tick', async () => {
    await openDetails(torrent(), [file(0, 'a.iso', 90 * MIB, true, 40 * MIB)])
    await waitFor(() => expect(rows()).toHaveLength(1))
    expect(within(rows()[0]).queryByRole('checkbox')).toBeNull()
    delete window.__VOLTGET_WINDOW__
    cleanup()
    const http = item({ id: 2, name: 'b.zip', state: 'downloading', total: 100, done: 25, speed: 10, boost: { state: 'standby', active_connections: 4 } as never })
    await openDetails(http, null)
    expect(rows()).toHaveLength(1)
    expect(within(rows()[0]).queryByRole('checkbox')).toBeNull()
    expect(rows()[0].textContent).toContain('25%')
    // An HTTP download keeps its connection figures, and no swarm.
    expect(screen.getByText('Wire speed')).toBeTruthy()
    expect(document.querySelector('#pw-details')!.textContent).not.toMatch(/peers|seeds/i)
  })

  // jsdom lays nothing out: the panel shows 80 px of content that is taller.
  // Every other box keeps the setup's 600 px.
  async function grownBy(content: number, owed = 0) {
    const sh = Object.getOwnPropertyDescriptor(HTMLElement.prototype, 'scrollHeight')
    const ch = Object.getOwnPropertyDescriptor(HTMLElement.prototype, 'clientHeight')
    Object.defineProperty(HTMLElement.prototype, 'scrollHeight', { configurable: true, get(this: HTMLElement) { return this.id === 'pw-details' ? content : this.classList.contains('tool-body') ? 600 + owed : 0 } })
    Object.defineProperty(HTMLElement.prototype, 'clientHeight', { configurable: true, get(this: HTMLElement) { return this.id === 'pw-details' ? 80 : 600 } })
    const restore = () => {
      if (sh) Object.defineProperty(HTMLElement.prototype, 'scrollHeight', sh)
      if (ch) Object.defineProperty(HTMLElement.prototype, 'clientHeight', ch)
      Object.defineProperty(window, 'innerHeight', { configurable: true, value: 768 })
    }
    try {
      await openDetails(torrent(), [file(0, 'a.iso', 90 * MIB, true)])
      await waitFor(() => expect(ipc.called('fit_window').at(-1)).toMatchObject({ keepTop: true, compact: false }))
      return { grow: ipc.called('fit_window').at(-1) as { content: number; viewport: number }, restore }
    } catch (e) {
      restore()
      throw e
    }
  }

  it('grows the window downwards by what it needs, and Less Details gives back the height it had', async () => {
    const { grow, restore } = await grownBy(300)
    try {
      // 300 px of content in an 80 px panel: 220 px more, from the top down.
      expect(grow).toMatchObject({ viewport: 768, content: 768 + 300 - 80 })
      // jsdom's window never actually grows; pretend the shell did.
      Object.defineProperty(window, 'innerHeight', { configurable: true, value: grow.content })
      fireEvent.click(screen.getByRole('button', { name: 'Less Details' }))
      await waitFor(() => expect(ipc.called('fit_window').at(-1)).toMatchObject({ content: grow.viewport, keepTop: true }))
    } finally {
      restore()
    }
  })

  it('pays first what the compact part and the panel frame overflow by, so the content gets its full room', async () => {
    // The body overflows by 85 px before the panel shows anything.
    const { grow, restore } = await grownBy(300, 85)
    try {
      expect(grow).toMatchObject({ viewport: 768, content: 768 + 85 + 300 - 80 })
    } finally {
      restore()
    }
  })

  it('however much the frame claims to owe, never more than twice DETAILS_MAX_PX over the opening height', async () => {
    const { grow, restore } = await grownBy(300, 5000)
    try {
      expect(grow.content).toBe(768 + 2 * DETAILS_MAX_PX)
    } finally {
      restore()
    }
  })

  it('never grows by more than DETAILS_MAX_PX, however long the list', async () => {
    const { grow, restore } = await grownBy(5000)
    try {
      expect(grow.content - grow.viewport).toBeLessThanOrEqual(DETAILS_MAX_PX)
      expect(grow.content).toBe(768 + DETAILS_MAX_PX - 80)
    } finally {
      restore()
    }
  })
})

// Owner decisions: the HTTP details' spacing polish, and every network in
// More Details › Networks (Multi-WAN addendum). Synthetic fixtures.
describe('More Details › Networks and spacing', () => {
  const read = (p: string): string => readFileSync(resolve(__dirname, p), 'utf8').replace(/\r\n/g, '\n')
  const cells = (table: HTMLElement): string[][] => Array.from(table.querySelectorAll('tr')).map((r) => Array.from(r.children).map((c) => c.textContent ?? ''))

  it('a downloading torrent lists its networks from the Core’s attribution: speed, share, and no share for one carrying nothing', async () => {
    const sources = [
      { interfaceId: 1, name: 'Ethernet', localIp: null, speed: MIB, bytes: 5, connections: 0 },
      { interfaceId: 2, name: 'Wi-Fi', localIp: null, speed: 0, bytes: 3, connections: 0 }
    ]
    const { container } = await openDetails(torrent({ sources }), [file(0, 'a.iso', 90 * MIB, true)])
    const table = await screen.findByRole('table', { name: 'Networks' })
    expect(cells(table)).toEqual([
      ['Ethernet', '1.00 MB/s', '100%', 'Active'],
      ['Wi-Fi', '0 B/s', '—', 'Idle']
    ])
    // A torrent's details keep their approved spacing.
    expect(container.querySelector('#pw-details')!.classList.contains('is-http')).toBe(false)
  })

  it('a seeding torrent has no Networks: the Core has no per-network upload', async () => {
    const sources = [{ interfaceId: 1, name: 'Ethernet', localIp: null, speed: MIB, bytes: 5, connections: 0 }]
    await openDetails(torrent({ state: 'completed', done: 100 * MIB, speed: 0, sources, torrent: { ...summary, phase: 'seeding', upload_bps: 2048 } }), [file(0, 'a.iso', 100 * MIB, true, 100 * MIB)])
    await screen.findByText('Destination')
    expect(screen.queryByRole('table', { name: 'Networks' })).toBeNull()
  })

  it('an HTTP download’s details are the tighter ones: 6 px between sections and above them, the cap unchanged', async () => {
    const http = item({ id: 1, name: 'big.iso', state: 'downloading', total: 100 * MIB, done: 40 * MIB, speed: MIB, sources: [{ interfaceId: 1, name: 'Ethernet', localIp: null, speed: MIB, bytes: 5, connections: 4 }], boost: { state: 'active', active_connections: 4 } as never })
    const { container } = await openDetails(http, null)
    expect(container.querySelector('#pw-details')!.classList.contains('is-http')).toBe(true)
    const css = read('../styles/desktop.css')
    expect(css).toMatch(/\.pw-more-details \{[^}]*gap: 10px;[^}]*padding: 10px 2px 4px;/)
    expect(css).toMatch(/\.pw-more-details\.is-http \{\s*gap: 6px;\s*padding-top: 6px;\s*\}/)
    expect(DETAILS_MAX_PX).toBe(360)
  })

  it('a long adapter name on the rail is shortened, never to nothing', () => {
    expect(read('../styles/desktop.css')).toMatch(/\.pw-rail-nets \.pw-rail-name \{\s*min-width: 4em;\s*\}/)
  })
})
