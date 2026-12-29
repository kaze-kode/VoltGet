// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Drag-and-drop into the main window, and its keyboard twin (Ctrl+V in the
 * list): what is taken, where it goes, what is named back, and that a drag
 * that started inside VoltGet (a row, a column header) is never mistaken for
 * one from outside.
 */
import { describe, expect, it } from 'vitest'
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import { fileKind, isExternalDrag, linksIn, linkTarget, planDrop, shortcutUrl } from '../model/drop'

const MAGNET = 'magnet:?xt=urn:btih:4d479660992273955aa9d4dd047eb04f80164d9a&dn=Sample'

describe('what a drop is', () => {
  it('knows a file by its extension, whatever its case', () => {
    expect(fileKind('ubuntu.torrent')).toBe('torrent')
    expect(fileKind('tool-1.2.meta4')).toBe('metalink')
    expect(fileKind('Tool.METALINK')).toBe('metalink')
    expect(fileKind('Site.URL')).toBe('shortcut')
    expect(fileKind('links.TXT')).toBe('list')
    expect(fileKind('photo.jpg')).toBe('local')
    expect(fileKind('no-extension')).toBe('local')
  })

  it('finds links in a uri-list, a dragged link and prose, each once, without the prose around them', () => {
    expect(linksIn('# comment\r\nhttps://a.example/x.iso\r\nhttps://a.example/x.iso')).toEqual({ urls: ['https://a.example/x.iso'], magnets: [] })
    expect(linksIn('Get it (https://b.example/y.zip), or https://c.example/z.pdf.')).toEqual({ urls: ['https://b.example/y.zip', 'https://c.example/z.pdf'], magnets: [] })
    // A bracket the link opened stays.
    expect(linksIn('https://en.example/wiki/Foo_(bar)').urls).toEqual(['https://en.example/wiki/Foo_(bar)'])
    expect(linksIn(`see ${MAGNET} now`).magnets).toEqual([MAGNET])
    // Not links VoltGet downloads.
    expect(linksIn('file:///C:/x.iso javascript:alert(1) ftp-ish text magnet:?dn=no-hash')).toEqual({ urls: [], magnets: [] })
  })

  it('reads an Internet Shortcut’s URL, and refuses one that points at a local file', () => {
    expect(shortcutUrl('[InternetShortcut]\r\nURL=https://d.example/a.msi\r\nIconIndex=0')).toBe('https://d.example/a.msi')
    expect(shortcutUrl('[{000214A0-0000-0000-C000-000000000046}]\nProp3=19,11\n[InternetShortcut]\nIDList=\nURL=https://e.example/\n')).toBe('https://e.example/')
    expect(shortcutUrl('[InternetShortcut]\nURL=file:///C:/Windows/notepad.exe')).toBeNull()
    expect(shortcutUrl('[Other]\nURL=https://f.example/')).toBeNull()
  })

  it('plans torrents, magnets, links, lists, and names what it cannot take', () => {
    const plan = planDrop(
      [
        { name: 'a.torrent', kind: 'torrent' },
        { name: 'site.url', kind: 'shortcut', text: '[InternetShortcut]\nURL=https://g.example/s.zip' },
        { name: 'list.txt', kind: 'list', text: 'https://h.example/1.bin\nhttps://h.example/2.bin\n' + MAGNET },
        { name: 'empty.txt', kind: 'list', text: 'nothing here' },
        { name: 'holiday.jpg', kind: 'local' },
        { name: 'tool.meta4', kind: 'metalink' }
      ],
      ''
    )
    expect(plan.torrents).toEqual([0])
    expect(plan.metalinks).toEqual([5])
    expect(plan.urls).toEqual(['https://g.example/s.zip'])
    expect(plan.lists).toEqual([{ name: 'list.txt', urls: ['https://h.example/1.bin', 'https://h.example/2.bin'] }])
    expect(plan.magnets).toEqual([MAGNET])
    expect(plan.unusable).toEqual(['empty.txt'])
    expect(plan.local).toEqual(['holiday.jpg'])
  })

  it('leaves out the picture a browser adds to a dragged link', () => {
    const plan = planDrop([{ name: 'image.png', kind: 'local' }], 'https://i.example/image.png')
    expect(plan.local).toEqual([])
    expect(plan.urls).toEqual(['https://i.example/image.png'])
  })

  it('sends one link to Add Download, and several, or any list, to Batch Download', () => {
    expect(linkTarget({ urls: ['https://j.example/a'], lists: [] })).toEqual({ kind: 'add', url: 'https://j.example/a' })
    expect(linkTarget({ urls: ['https://j.example/a', 'https://j.example/b'], lists: [] })).toEqual({ kind: 'batch', text: 'https://j.example/a\nhttps://j.example/b' })
    expect(linkTarget({ urls: [], lists: [{ name: 'l.txt', urls: ['https://j.example/a'] }] })).toEqual({ kind: 'batch', text: 'https://j.example/a' })
    expect(linkTarget({ urls: [], lists: [] })).toEqual({ kind: 'none' })
  })

  it('never takes a drag that started inside VoltGet', () => {
    expect(isExternalDrag(['Files'], false)).toBe(true)
    expect(isExternalDrag(['text/uri-list', 'text/plain'], false)).toBe(true)
    expect(isExternalDrag(['text/plain'], true)).toBe(false)
    expect(isExternalDrag(['application/x-voltget-downloads'], false)).toBe(false)
  })
})

/** A DataTransfer as a drop carries it. */
function transfer(data: Record<string, string>, files: File[] = []): Partial<DataTransfer> {
  const types = [...Object.keys(data), ...(files.length ? ['Files'] : [])]
  return { types, files: files as unknown as FileList, getData: (k: string) => data[k] ?? '', dropEffect: 'none' }
}

const grid = (): HTMLElement => screen.getByRole('grid')
const overlay = (): HTMLElement => document.querySelector('.drop-overlay') as HTMLElement

describe('dropping on the main window', () => {
  it('shows the overlay while something from outside is over the window, and nothing otherwise', async () => {
    await renderWith(<MainWindow />, { view: view([item({ id: 1, name: 'a.iso' })]) })
    await screen.findByText('a.iso')
    expect(overlay().classList.contains('on')).toBe(false)
    expect(overlay().textContent).toBe('')
    fireEvent.dragEnter(grid(), { dataTransfer: transfer({ 'text/uri-list': 'https://k.example/x' }) })
    expect(overlay().classList.contains('on')).toBe(true)
    expect(overlay().textContent).toContain('Drop to add to VoltGet')
    expect(overlay().textContent).toContain('URLs · Torrent files · Magnet links')
    fireEvent.dragLeave(grid(), { dataTransfer: transfer({ 'text/uri-list': 'x' }), relatedTarget: null })
    expect(overlay().classList.contains('on')).toBe(false)
  })

  it('a row dragged to a queue is not a drop from outside: no overlay, nothing added', async () => {
    await renderWith(<MainWindow />, { view: view([item({ id: 1, name: 'a.iso' })]) })
    const row = (await screen.findByText('a.iso')).closest('[role="row"]') as HTMLElement
    const dt = transfer({}) as DataTransfer & { setData: (k: string, v: string) => void }
    dt.setData = () => undefined
    fireEvent.dragStart(row, { dataTransfer: dt })
    fireEvent.dragEnter(grid(), { dataTransfer: transfer({ 'text/plain': 'size' }) })
    expect(overlay().classList.contains('on')).toBe(false)
    fireEvent.drop(grid(), { dataTransfer: transfer({ 'text/plain': 'https://l.example/x' }) })
    await act(async () => undefined)
    expect(ipc.called('open_window')).toEqual([])
  })

  it('one link opens Add Download with it; several open Batch Download', async () => {
    await renderWith(<MainWindow />, { view: view([]) })
    fireEvent.drop(grid(), { dataTransfer: transfer({ 'text/uri-list': 'https://m.example/a.iso' }) })
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'add', args: { url: 'https://m.example/a.iso' } } }))
    fireEvent.drop(grid(), { dataTransfer: transfer({ 'text/plain': 'https://m.example/a.iso https://m.example/b.iso' }) })
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'batch', args: { text: 'https://m.example/a.iso\nhttps://m.example/b.iso' } } }))
  })

  it('a magnet link and a torrent file go to the Torrent window through the shell', async () => {
    await renderWith(<MainWindow />, { view: view([]) })
    fireEvent.drop(grid(), { dataTransfer: transfer({ 'text/plain': MAGNET }) })
    await waitFor(() => expect(ipc.called('drop_magnets')).toEqual([{ links: [MAGNET] }]))
    const bytes = new TextEncoder().encode('d4:infod4:name1:aee')
    fireEvent.drop(grid(), { dataTransfer: transfer({}, [new File([bytes], 'x.torrent')]) })
    await waitFor(() => expect(ipc.called('drop_torrent_file')).toHaveLength(1))
    expect(Array.from(ipc.called('drop_torrent_file')[0] as unknown as Uint8Array)).toEqual(Array.from(bytes))
  })

  it('a Metalink file is reviewed, then goes to the shell as its bytes, and the Core adds its downloads', async () => {
    ipc.handlers.set('drop_metalink_file', () => 2)
    await renderWith(<MainWindow />, { view: view([]) })
    const bytes = new TextEncoder().encode('<metalink xmlns="urn:ietf:params:xml:ns:metalink"><file name="tool.iso"></file></metalink>')
    fireEvent.drop(grid(), { dataTransfer: transfer({}, [new File([bytes], 'tool.meta4')]) })
    // Nothing starts before the user has seen what it adds (GUI-066).
    const dialog = await screen.findByRole('alertdialog', { name: 'Add the downloads in tool.meta4?' })
    expect(dialog.textContent).toMatch(/tool\.iso/)
    expect(ipc.called('drop_metalink_file')).toHaveLength(0)
    fireEvent.click(within(dialog).getByRole('button', { name: 'Add Downloads' }))
    await waitFor(() => expect(ipc.called('drop_metalink_file')).toHaveLength(1))
    expect(Array.from(ipc.called('drop_metalink_file')[0] as unknown as Uint8Array)).toEqual(Array.from(bytes))
    expect(ipc.called('drop_torrent_file')).toHaveLength(0)
    expect(ipc.called('open_window')).toHaveLength(0)
  })

  it('a torrent file the shell refuses is named back', async () => {
    ipc.handlers.set('drop_torrent_file', () => {
      throw { kind: 'invalid_request', message: 'bencode: unexpected end' }
    })
    await renderWith(<MainWindow />, { view: view([]) })
    fireEvent.drop(grid(), { dataTransfer: transfer({}, [new File(['junk'], 'broken.torrent')]) })
    expect(await screen.findByText('broken.torrent is not a torrent file VoltGet can read.')).toBeTruthy()
  })

  it('an Internet Shortcut adds its link; a text file of links opens Batch Download to review them', async () => {
    await renderWith(<MainWindow />, { view: view([]) })
    fireEvent.drop(grid(), { dataTransfer: transfer({}, [new File(['[InternetShortcut]\r\nURL=https://n.example/setup.exe\r\n'], 'Setup.url')]) })
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'add', args: { url: 'https://n.example/setup.exe' } } }))
    fireEvent.drop(grid(), { dataTransfer: transfer({}, [new File(['https://n.example/1\nhttps://n.example/2\n'], 'links.txt')]) })
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'batch', args: { text: 'https://n.example/1\nhttps://n.example/2' } } }))
  })

  it('an ordinary file is already on this PC, and says so rather than doing nothing', async () => {
    await renderWith(<MainWindow />, { view: view([]) })
    fireEvent.drop(grid(), { dataTransfer: transfer({}, [new File(['x'], 'holiday.jpg')]) })
    expect(await screen.findByText('holiday.jpg is already on this PC. VoltGet adds links, torrent files and magnet links.')).toBeTruthy()
    expect(ipc.called('open_window')).toEqual([])
  })

  it('Ctrl+V in the list is the keyboard’s drop; in the search field it is typing', async () => {
    await renderWith(<MainWindow />, { view: view([]) })
    fireEvent.paste(grid(), { clipboardData: transfer({ 'text/plain': 'https://o.example/p.zip' }) })
    await waitFor(() => expect(ipc.called('open_window').at(-1)).toMatchObject({ request: { kind: 'add', args: { url: 'https://o.example/p.zip' } } }))
    const before = ipc.called('open_window').length
    fireEvent.paste(screen.getByRole('searchbox'), { clipboardData: transfer({ 'text/plain': 'https://o.example/q.zip' }) })
    await act(async () => undefined)
    expect(ipc.called('open_window')).toHaveLength(before)
  })
})
