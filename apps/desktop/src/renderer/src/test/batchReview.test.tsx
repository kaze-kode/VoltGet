// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Add Batch for a page's links (ENG-085) and URL ranges (ENG-072): each
 * ready link can be left out, Select All / None, a filter by text and by
 * type; only checked, shown links are added; nothing is created until the
 * user says so; what the browser sent with each link goes with it. Ranges
 * expand in the Core, and the preview's count is the Core's.
 */
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import { ipc } from './setup'
import { renderWith, view } from './harness'
import { BatchWindow, typeOfLink } from '../windows/BatchWindow'
import { reviewLinks } from '../main/BrowserPrompts'

afterEach(() => {
  delete window.__VOLTGET_WINDOW__
})

const page = (n: number) =>
  Array.from({ length: n }, (_, i) => ({
    url: i % 4 === 0 ? `https://files.example/pack-${i}.zip` : i % 4 === 1 ? `https://files.example/doc-${i}.pdf` : `https://site.example/page-${i}`,
    referrer: 'https://site.example/list',
    cookie: `sid=${i}`,
    user_agent: 'Browser/1'
  }))

describe('Download all links in Add Batch (ENG-085)', () => {
  it('the main window opens Add Batch with each link and what the browser sent with it', async () => {
    const links = page(3).map((l) => ({ ...l, file_name: null }))
    await reviewLinks(links, ((k: string) => k) as never)
    const req = ipc.called('open_window')[0].request as { kind: string; args: { text: string; links: unknown[] } }
    expect(req.kind).toBe('batch')
    expect(req.args.text.split('\n')).toHaveLength(3)
    expect(req.args.links).toEqual(links.map(({ url, referrer, cookie, user_agent }) => ({ url, referrer, cookie, user_agent })))
  })

  it('200 links: filter, Select None / All, and only the checked shown links are added, with their context', async () => {
    ipc.handlers.set('create_batch', (a) => ({ items: ((a.request as { text: string }).text.split('\n')).map((url, i) => ({ line: i + 1, url, outcome: 'added', id: i + 1 })) }))
    const links = page(200)
    window.__VOLTGET_WINDOW__ = { kind: 'batch', download: null, args: { text: links.map((l) => l.url).join('\n'), links } }
    await renderWith(<BatchWindow />, { view: view([]) })
    expect(screen.getByText(/nothing is downloaded until you choose/)).toBeTruthy()
    expect(screen.getAllByRole('checkbox', { name: /^https:/ })).toHaveLength(200)
    // Nothing was created by opening it.
    expect(ipc.called('create_batch')).toEqual([])

    // Only archives.
    fireEvent.change(screen.getByLabelText('Type'), { target: { value: 'archives' } })
    expect(screen.getAllByRole('checkbox', { name: /^https:/ })).toHaveLength(50)
    expect(screen.getByText(/Links the filter hides are not added: 150/)).toBeTruthy()
    // Leave one out.
    fireEvent.click(screen.getByRole('checkbox', { name: 'https://files.example/pack-0.zip' }))
    fireEvent.click(screen.getByRole('button', { name: 'Download 49' }))
    await waitFor(() => expect(ipc.called('create_batch')).toHaveLength(1))
    const sent = ipc.called('create_batch')[0].request as { text: string; browser: { url: string; cookie: string }[]; start: boolean }
    const urls = sent.text.split('\n')
    expect(urls).toHaveLength(49)
    expect(urls.every((u) => u.endsWith('.zip'))).toBe(true)
    expect(urls).not.toContain('https://files.example/pack-0.zip')
    expect(sent.start).toBe(true)
    expect(sent.browser.find((l) => l.url === 'https://files.example/pack-4.zip')?.cookie).toBe('sid=4')
  })

  it('Select None leaves nothing to add; Select All brings them back; a text filter narrows', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'batch', download: null, args: { text: page(20).map((l) => l.url).join('\n') } }
    await renderWith(<BatchWindow />, { view: view([]) })
    fireEvent.click(screen.getByRole('button', { name: 'Select None' }))
    expect((screen.getByRole('button', { name: 'Download 0' }) as HTMLButtonElement).disabled).toBe(true)
    fireEvent.click(screen.getByRole('button', { name: 'Select All' }))
    expect(screen.getByRole('button', { name: 'Download 20' })).toBeTruthy()
    fireEvent.change(screen.getByLabelText('Show links containing'), { target: { value: 'doc-' } })
    expect(screen.getAllByRole('checkbox', { name: /^https:/ })).toHaveLength(5)
    expect(screen.getByRole('button', { name: 'Download 5' })).toBeTruthy()
  })

  it('a link is typed by its file name, as the categories say', () => {
    const cats = view([]).categories
    expect(typeOfLink('https://a.example/x/movie.MKV?sig=1', cats)).toBe('video')
    expect(typeOfLink('https://a.example/report.pdf', cats)).toBe('documents')
    expect(typeOfLink('https://a.example/page', cats)).toBe('other')
    expect(typeOfLink('not a url', cats)).toBe('other')
  })
})

describe('URL ranges (ENG-072)', () => {
  it('expanded by the Core: its preview and its count, and the batch is sent with ranges on', async () => {
    ipc.handlers.set('preview_batch', () => ({
      new: 3,
      duplicates: 1,
      invalid: 0,
      items: [1, 2, 3].map((n) => ({ line: 1, url: `https://a.example/f${n}.bin`, outcome: 'added', id: 0 })).concat([{ line: 2, url: 'https://a.example/f1.bin', outcome: 'duplicate_line' } as never]),
      truncated: false
    }))
    ipc.handlers.set('create_batch', () => ({ items: [] }))
    window.__VOLTGET_WINDOW__ = { kind: 'batch', download: null, args: { text: 'https://a.example/f[1-3].bin\nhttps://a.example/f1.bin' } }
    await renderWith(<BatchWindow />, { view: view([]) })
    fireEvent.click(screen.getByRole('checkbox', { name: /Expand ranges/ }))
    await waitFor(() => expect(ipc.called('preview_batch')).toEqual([{ text: 'https://a.example/f[1-3].bin\nhttps://a.example/f1.bin', patterns: true }]))
    expect(await screen.findByText(/To be added: 3; repeated or already in VoltGet: 1; not valid: 0/)).toBeTruthy()
    const table = screen.getByRole('table', { name: 'Preview' })
    expect(within(table).getByText('https://a.example/f3.bin')).toBeTruthy()
    fireEvent.click(screen.getByRole('button', { name: 'Add 3 Later' }))
    await waitFor(() => expect(ipc.called('create_batch')).toHaveLength(1))
    expect(ipc.called('create_batch')[0]).toMatchObject({ request: { patterns: true, start: false, text: 'https://a.example/f[1-3].bin\nhttps://a.example/f1.bin' } })
  })
})
