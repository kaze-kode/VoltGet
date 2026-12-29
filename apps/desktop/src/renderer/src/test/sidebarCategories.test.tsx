// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The sidebar reads Downloads, Library, Organize. Torrents are downloads: no
 * section of their own, found in the same status views as everything else,
 * with Seeding offered above the table only when the type is Torrents. The
 * row above the table does not repeat the sidebar's status views; in a
 * category it refines, and Clear Filters keeps the category.
 */
import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { item, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import type { CoreCategory } from '../tauri/power'
import type { DownloadItem } from '../tauri/store'

const cat = (id: string, name: string): CoreCategory => ({ id, name, extensions: [], mime_prefixes: [], folder: null, builtin: true, default_folder: name })
const CATEGORIES = [cat('documents', 'Documents'), cat('video', 'Video'), cat('audio', 'Audio'), cat('archives', 'Archives'), cat('applications', 'Applications'), cat('other', 'Other')]

const torrent = (id: number, name: string, phase: 'downloading' | 'seeding'): DownloadItem =>
  item({
    id,
    name,
    protocol: 'bittorrent',
    categoryId: 'other',
    state: phase === 'seeding' ? 'completed' : 'downloading',
    torrent: { phase, info_hash: 'a'.repeat(40), uploaded_bytes: 0, upload_bps: 0, peers_connected: 1, peers_known: 2 } as DownloadItem['torrent']
  })

/** The controlled dataset: every category, every state, and two torrents. */
const LIBRARY: DownloadItem[] = [
  item({ id: 1, name: 'plan.docx', categoryId: 'documents', state: 'downloading' }),
  item({ id: 2, name: 'report.pdf', categoryId: 'documents', state: 'completed' }),
  item({ id: 3, name: 'talk.mp4', categoryId: 'video', state: 'paused' }),
  item({ id: 4, name: 'src.zip', categoryId: 'archives', state: 'queued' }),
  item({ id: 5, name: 'backup.7z', categoryId: 'archives', state: 'completed' }),
  item({ id: 6, name: 'setup.exe', categoryId: 'applications', state: 'failed' }),
  item({ id: 7, name: 'disk.bin', categoryId: 'other', state: 'downloading' }),
  torrent(8, 'distro.iso', 'downloading'),
  torrent(9, 'shared.iso', 'seeding')
]

const main = (): Promise<unknown> => renderWith(<MainWindow />, { view: view(LIBRARY, { categories: CATEGORIES }) })
const nav = (): HTMLElement => screen.getByRole('navigation', { name: /./ })
const section = (name: string): HTMLElement => within(nav()).getByRole('group', { name })
const shown = (): string[] =>
  screen
    .queryAllByRole('row')
    .slice(1)
    .map((r) => LIBRARY.find((d) => r.textContent?.includes(d.name))?.name ?? '?')
    .sort()
const click = (group: string, label: string): void => void fireEvent.click(within(section(group)).getByRole('button', { name: new RegExp(`^${label}`) }))
const current = (): string[] => within(nav()).queryAllByRole('button').filter((b) => b.getAttribute('aria-current') === 'page').map((b) => b.textContent ?? '')
const type = (value: string): void => void fireEvent.change(screen.getByRole('combobox', { name: 'Transfer type' }), { target: { value } })

describe('the sidebar', () => {
  it('reads Downloads, Library, Organize, in the DOM as on screen, and has no Torrents section', async () => {
    await main()
    const sections = Array.from(nav().querySelectorAll(':scope > .nav-section')).map((g) => g.getAttribute('aria-label'))
    expect(sections).toEqual(['Downloads', 'Library', 'Organize'])
    expect(screen.queryByRole('group', { name: 'Torrents' })).toBeNull()
    const statuses = within(section('Downloads')).getAllByRole('button').map((b) => b.textContent?.replace(/\d+$/, ''))
    expect(statuses).toEqual(['All', 'Active', 'Queued', 'Paused', 'Completed', 'Failed'])
    // Organize reads Queues, Tags, Saved filters, each opening to its items.
    const groups = within(section('Organize')).getAllByRole('button').map((b) => b.textContent)
    expect(groups).toEqual(['Queues', 'Tags', 'Saved filters'])
    const queues = within(section('Organize')).getByRole('button', { name: 'Queues' })
    expect(queues.getAttribute('aria-expanded')).toBe('false')
    fireEvent.click(queues)
    expect(queues.getAttribute('aria-expanded')).toBe('true')
    expect(within(section('Organize')).getByRole('group', { name: 'Queues' })).toBeTruthy()
  })

  it('torrents are in the same views as every other download; a seeding one is Completed', async () => {
    await main()
    click('Downloads', 'Active')
    await waitFor(() => expect(shown()).toEqual(['disk.bin', 'distro.iso', 'plan.docx']))
    click('Downloads', 'Completed')
    await waitFor(() => expect(shown()).toEqual(['backup.7z', 'report.pdf', 'shared.iso']))
    // The count says the same as the list.
    expect(within(section('Downloads')).getByRole('button', { name: /^Completed/ }).textContent).toBe('Completed3')
  })

  it('the row above the table does not repeat the sidebar’s statuses', async () => {
    await main()
    click('Downloads', 'Paused')
    await waitFor(() => expect(shown()).toEqual(['talk.mp4']))
    expect(screen.queryByRole('radiogroup', { name: 'Status filter' })).toBeNull()
    expect(screen.queryByRole('radio', { name: 'Paused' })).toBeNull()
  })

  it('Seeding is offered when the type is Torrents, narrows Completed, and goes with the type', async () => {
    await main()
    expect(screen.queryByRole('button', { name: 'Seeding' })).toBeNull()
    type('torrent')
    await waitFor(() => expect(shown()).toEqual(['distro.iso', 'shared.iso']))
    const seeding = screen.getByRole('button', { name: 'Seeding' })
    expect(seeding.getAttribute('aria-pressed')).toBe('false')
    fireEvent.click(seeding)
    await waitFor(() => expect(shown()).toEqual(['shared.iso']))
    expect(seeding.getAttribute('aria-pressed')).toBe('true')
    // Seeding is part of Completed, and the sidebar says so.
    expect(current()).toEqual([expect.stringMatching(/^Completed/)])
    // Off again: back to Completed torrents.
    fireEvent.click(seeding)
    await waitFor(() => expect(shown()).toEqual(['shared.iso']))
    expect(current()).toEqual([expect.stringMatching(/^Completed/)])
    // Another type has no Seeding: the chip goes, and no hidden status stays.
    fireEvent.click(screen.getByRole('button', { name: 'Seeding' }))
    type('all')
    expect(screen.queryByRole('button', { name: 'Seeding' })).toBeNull()
    await waitFor(() => expect(shown()).toEqual(['backup.7z', 'report.pdf', 'shared.iso']))
  })

  it('a category shows exactly its downloads, in any state, and says how many', async () => {
    await main()
    const expected: Record<string, string[]> = {
      Documents: ['plan.docx', 'report.pdf'],
      Video: ['talk.mp4'],
      Archives: ['backup.7z', 'src.zip'],
      Applications: ['setup.exe'],
      Other: ['disk.bin', 'distro.iso', 'shared.iso']
    }
    for (const [name, rows] of Object.entries(expected)) {
      click('Library', name)
      await waitFor(() => expect(shown()).toEqual(rows))
      expect(screen.getByText(new RegExp(`^${rows.length} download`))).toBeTruthy()
      expect(document.querySelector('.scope-name')?.textContent).toBe(name)
      expect(current()).toHaveLength(1)
    }
  })

  it('in a category, the status chips, search and type refine it, visibly', async () => {
    await main()
    click('Library', 'Documents')
    fireEvent.click(screen.getByRole('radio', { name: 'Active' }))
    await waitFor(() => expect(shown()).toEqual(['plan.docx']))
    fireEvent.click(screen.getByRole('radio', { name: 'Completed' }))
    await waitFor(() => expect(shown()).toEqual(['report.pdf']))
    fireEvent.click(screen.getByRole('radio', { name: 'All' }))
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'plan' } })
    await waitFor(() => expect(shown()).toEqual(['plan.docx']))
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: '' } })
    click('Library', 'Other')
    type('torrent')
    await waitFor(() => expect(shown()).toEqual(['distro.iso', 'shared.iso']))
    // A torrent's Seeding joins the category's chips.
    fireEvent.click(screen.getByRole('radio', { name: 'Seeding' }))
    await waitFor(() => expect(shown()).toEqual(['shared.iso']))
  })

  it('Clear Filters keeps the category and resets only the refinements', async () => {
    await main()
    click('Library', 'Documents')
    fireEvent.click(screen.getByRole('radio', { name: 'Paused' }))
    await screen.findByText('No downloads match the current filters.')
    fireEvent.click(screen.getByRole('button', { name: 'Clear Filters' }))
    await waitFor(() => expect(shown()).toEqual(['plan.docx', 'report.pdf']))
    expect(document.querySelector('.scope-name')?.textContent).toBe('Documents')
    expect((screen.getByRole('radio', { name: 'All' }) as HTMLInputElement).getAttribute('aria-checked')).toBe('true')
  })

  it('an empty category says it is empty, and offers Add URL, not Clear Filters', async () => {
    await main()
    click('Library', 'Audio')
    const message = await screen.findByText('No downloads in this category.')
    expect(within(message.parentElement as HTMLElement).getByRole('button', { name: 'Add URL' })).toBeTruthy()
    expect(screen.queryByText('No downloads match the current filters.')).toBeNull()
    expect(screen.queryByRole('button', { name: 'Clear Filters' })).toBeNull()
  })

  it('an empty Downloads view says what it lacks, not that a filter hides it', async () => {
    await renderWith(<MainWindow />, { view: view([LIBRARY[1]], { categories: CATEGORIES }) })
    click('Downloads', 'Failed')
    expect(await screen.findByText('Nothing has failed.')).toBeTruthy()
    expect(screen.queryByText('No downloads match the current filters.')).toBeNull()
    expect(screen.queryByRole('button', { name: 'Clear Filters' })).toBeNull()
    // A search in that view is a filter again, with the way back.
    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'zzqx' } })
    await screen.findByText('No downloads match the current filters.')
    expect(screen.getByRole('button', { name: 'Clear Filters' })).toBeTruthy()
  })

  it('leaving Downloads › Failed for a category keeps no hidden failed status', async () => {
    await main()
    click('Downloads', 'Failed')
    await waitFor(() => expect(shown()).toEqual(['setup.exe']))
    click('Library', 'Archives')
    await waitFor(() => expect(shown()).toEqual(['backup.7z', 'src.zip']))
    expect((screen.getByRole('radio', { name: 'All' }) as HTMLInputElement).getAttribute('aria-checked')).toBe('true')
    expect(current()).toEqual([expect.stringMatching(/^Archives/)])
  })
})
