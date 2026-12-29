// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Smart Quick Add (GUI-018, owner decision 2026-10-17): Add Download opens
 * compact — the link, what the probe found in one line, Download Now — and
 * the full form (the file's facts, Save as, Save to, category, queue, file
 * type, Advanced) is one click away under Show Details, unchanged. Download
 * Now never waits for the details or for the probe's answer; warnings and a
 * taken file name are never hidden behind the details.
 */
import { act, fireEvent, screen, waitFor } from '@testing-library/react'
import { afterEach, describe, expect, it } from 'vitest'
import { ipc } from './setup'
import { renderWith, view } from './harness'
import { AddWindow } from '../windows/AddWindow'

afterEach(() => {
  delete window.__VOLTGET_WINDOW__
})

const probe = { final_url: 'https://example.com/a.zip', file_name: 'a.zip', size: 2048, content_type: 'application/zip', range_capable: true, category: 'archives' }

function deferred<T>(): { promise: Promise<T>; resolve: (v: T) => void } {
  let resolve!: (v: T) => void
  const promise = new Promise<T>((r) => (resolve = r))
  return { promise, resolve }
}

describe('Smart Quick Add (GUI-018)', () => {
  it('opens compact: the link and Download Now, the details closed but one click away', async () => {
    ipc.handlers.set('probe_url', () => probe)
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { url: 'https://example.com/a.zip' } }
    const { container } = await renderWith(<AddWindow />, { view: view([]) })
    expect(screen.getByLabelText('URL')).toBeTruthy()
    expect(screen.getByRole('button', { name: 'Download Now' })).toBeTruthy()
    const toggle = screen.getByRole('button', { name: 'Show Details' })
    expect(toggle.getAttribute('aria-expanded')).toBe('false')
    for (const label of ['Save as', 'Save to', 'Category', 'Queue']) expect(screen.queryByLabelText(label)).toBeNull()
    expect(screen.queryByRole('button', { name: 'Advanced options' })).toBeNull()
    // What the probe found, in one line.
    expect(await screen.findByText('2.00 KB', {}, { timeout: 3000 })).toBeTruthy()
    expect(container.querySelector('.add-summary')?.textContent).toContain('a.zip')

    fireEvent.click(toggle)
    const hide = screen.getByRole('button', { name: 'Hide Details' })
    expect(hide.getAttribute('aria-expanded')).toBe('true')
    expect(hide.getAttribute('aria-controls')).toBe('add-details')
    for (const label of ['Save as', 'Save to', 'Category', 'Queue']) expect(screen.getByLabelText(label)).toBeTruthy()
    expect(container.querySelector('.probe-facts')?.querySelectorAll('dt')).toHaveLength(5)
    expect(screen.getByRole('button', { name: 'Advanced options' })).toBeTruthy()
    fireEvent.click(hide)
    expect(screen.queryByLabelText('Save as')).toBeNull()
  })

  it('the summary line keeps its place from the first frame through the answer', async () => {
    const answer = deferred<typeof probe>()
    ipc.handlers.set('probe_url', () => answer.promise)
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { url: 'https://example.com/a.zip' } }
    const { container } = await renderWith(<AddWindow />, { view: view([]) })
    const line = container.querySelector('.add-summary') as HTMLElement
    expect(line).toBeTruthy()
    expect(line.textContent).toContain('Checking the link')
    await act(async () => answer.resolve(probe))
    await screen.findByText('2.00 KB', {}, { timeout: 3000 })
    expect(container.querySelector('.add-summary')).toBe(line)
  })

  it('Download Now needs neither the details nor the probe’s answer', async () => {
    ipc.handlers.set('probe_url', () => new Promise(() => undefined))
    ipc.handlers.set('create_download', () => 5)
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { url: 'https://example.com/slow.zip' } }
    await renderWith(<AddWindow />, { view: view([]) })
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    await waitFor(() => expect(ipc.called('create_download')).toHaveLength(1))
    // The defaults: the Core's folder, name and queue rules, Volt Boost automatic.
    expect(ipc.called('create_download')[0]).toMatchObject({
      request: { url: 'https://example.com/slow.zip', destination_dir: '', queue: null, start_immediately: true, policy: { acceleration: null } }
    })
  })

  it('a failed check, a web page and a taken name are said without opening the details', async () => {
    ipc.handlers.set('probe_url', () => ({ ...probe, content_type: 'text/html', file_name: 'index.html' }))
    ipc.handlers.set('preview_destination', () => ({ folder: 'C:\\dl', file_name: 'index (1).html', renamed: true, category: 'other' }))
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { url: 'https://example.com/page' } }
    await renderWith(<AddWindow />, { view: view([]) })
    expect(await screen.findByText(/not a file/i, {}, { timeout: 3000 })).toBeTruthy()
    expect(await screen.findByText(/already exists/)).toBeTruthy()
    expect(screen.getByText('index (1).html')).toBeTruthy()
    expect(screen.queryByLabelText('Save as')).toBeNull()
  })

  it('a refused check is said in Quick Add, and Download Now still works', async () => {
    ipc.handlers.set('probe_url', () => {
      throw { kind: 'network', message: 'refused' }
    })
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { url: 'https://example.com/a.zip' } }
    await renderWith(<AddWindow />, { view: view([]) })
    expect(await screen.findByText(/Couldn.t retrieve file details/, {}, { timeout: 3000 })).toBeTruthy()
    expect((screen.getByRole('button', { name: 'Download Now' }) as HTMLButtonElement).disabled).toBe(false)
  })

  it('choosing another name for a duplicate opens the details at the name', async () => {
    ipc.handlers.set('probe_url', () => probe)
    ipc.handlers.set('find_existing', () => 3)
    window.__VOLTGET_WINDOW__ = { kind: 'add', download: null, args: { url: 'https://example.com/a.zip' } }
    const { item } = await import('./harness')
    await renderWith(<AddWindow />, { view: view([item({ id: 3, url: 'https://example.com/a.zip', state: 'completed', done: 1000 })]) })
    await screen.findByText('2.00 KB', {}, { timeout: 3000 })
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    fireEvent.click(await screen.findByRole('button', { name: 'Choose Another Name' }))
    await waitFor(() => expect(document.activeElement).toBe(screen.getByLabelText('Save as')))
    expect(ipc.called('create_download')).toEqual([])
  })
})
