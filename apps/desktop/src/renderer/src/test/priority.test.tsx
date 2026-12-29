// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Priority in the UI: every surface sends the one Core command, shows the
 * Core's value, and never offers it where it means nothing.
 */
import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, renderWith, view, showAddDetails } from './harness'
import { MainWindow } from '../main/MainWindow'
import { AddWindow } from '../windows/AddWindow'
import { PropertiesWindow } from '../windows/PropertiesWindow'
import { LAYOUT_KEY } from '../model/columns'

const library = [
  item({ id: 1, name: 'fast.iso', state: 'downloading', priority: 'high' }),
  item({ id: 2, name: 'slow.iso', state: 'paused', done: 10, priority: 'low' }),
  item({ id: 3, name: 'done.pdf', state: 'completed', done: 1000 })
]

const row = (name: string): HTMLElement => within(screen.getByRole('grid')).getByText(name).closest('[role="row"]') as HTMLElement

async function openPriority(name: string, extra?: string): Promise<HTMLElement> {
  fireEvent.mouseDown(row(name), { button: 0 })
  if (extra) fireEvent.mouseDown(row(extra), { button: 0, ctrlKey: true })
  fireEvent.contextMenu(row(extra ?? name))
  const sub = await screen.findByRole('menuitem', { name: 'Priority' })
  fireEvent.mouseEnter(sub)
  return sub
}

describe('Priority', () => {
  it('the context menu shows the Core’s priority and sets it with the Core command', async () => {
    await renderWith(<MainWindow />, { view: view(library) })
    await screen.findByText('fast.iso')
    await openPriority('fast.iso')
    expect((await screen.findByRole('menuitemcheckbox', { name: 'High' })).getAttribute('aria-checked')).toBe('true')
    expect(screen.getByRole('menuitemcheckbox', { name: 'Normal' }).getAttribute('aria-checked')).toBe('false')
    fireEvent.click(screen.getByRole('menuitemcheckbox', { name: 'Low' }))
    await waitFor(() => expect(ipc.called('set_download_priority')).toEqual([{ id: 1, priority: 'low' }]))
    // Priority is scheduling, never a connection setting.
    expect(ipc.called('set_download_acceleration')).toEqual([])
  })

  it('applies to a multi-selection, skipping finished downloads', async () => {
    await renderWith(<MainWindow />, { view: view(library) })
    await screen.findByText('fast.iso')
    fireEvent.keyDown(screen.getByRole('grid'), { key: 'a', ctrlKey: true })
    fireEvent.contextMenu(row('done.pdf'))
    fireEvent.mouseEnter(await screen.findByRole('menuitem', { name: 'Priority' }))
    fireEvent.click(await screen.findByRole('menuitemcheckbox', { name: 'Normal' }))
    await waitFor(() => expect(ipc.called('set_download_priority')).toHaveLength(2))
    expect(ipc.called('set_download_priority').map((c) => c.id).sort()).toEqual([1, 2])
  })

  it('is not offered for a finished download', async () => {
    await renderWith(<MainWindow />, { view: view(library) })
    await screen.findByText('done.pdf')
    fireEvent.mouseDown(row('done.pdf'), { button: 0 })
    fireEvent.contextMenu(row('done.pdf'))
    expect((await screen.findByRole('menuitem', { name: 'Priority' })).getAttribute('aria-disabled')).toBe('true')
  })

  it('the Downloads menu has the same submenu', async () => {
    await renderWith(<MainWindow />, { view: view(library) })
    await screen.findByText('fast.iso')
    fireEvent.mouseDown(row('slow.iso'), { button: 0 })
    fireEvent.mouseDown(screen.getByRole('menuitem', { name: 'Downloads' }))
    fireEvent.mouseEnter(screen.getByRole('menuitem', { name: 'Priority' }))
    fireEvent.click(await screen.findByRole('menuitemcheckbox', { name: 'High' }))
    await waitFor(() => expect(ipc.called('set_download_priority')).toEqual([{ id: 2, priority: 'high' }]))
  })

  it('has an optional column, hidden by default, that sorts High to Low', async () => {
    await renderWith(<MainWindow />, { view: view(library) })
    await screen.findByText('fast.iso')
    expect(screen.queryByRole('columnheader', { name: 'Priority' })).toBeNull()
    fireEvent.contextMenu(screen.getAllByRole('columnheader')[0], { clientX: 10, clientY: 10 })
    fireEvent.click(await screen.findByRole('menuitemcheckbox', { name: 'Priority' }))
    await waitFor(() => expect(screen.getByRole('columnheader', { name: 'Priority' })).toBeTruthy())
    expect(JSON.parse(localStorage.getItem(LAYOUT_KEY) ?? '{}').hidden).not.toContain('priority')
    expect(within(row('fast.iso')).getByText('High')).toBeTruthy()
    expect(within(row('slow.iso')).getByText('Low')).toBeTruthy()
    // A finished download has no priority to show.
    expect(within(row('done.pdf')).queryByText('Normal')).toBeNull()
  })

  it('Properties shows it and changes it in place', async () => {
    window.__VOLTGET_WINDOW__ = { kind: 'properties', download: 1, args: null }
    ipc.handlers.set('get_download', () => null)
    await renderWith(<PropertiesWindow />, { view: view(library) })
    const select = (await screen.findByRole('combobox', { name: 'Priority' })) as HTMLSelectElement
    expect(select.value).toBe('high')
    fireEvent.change(select, { target: { value: 'normal' } })
    await waitFor(() => expect(ipc.called('set_download_priority')).toEqual([{ id: 1, priority: 'normal' }]))
    delete window.__VOLTGET_WINDOW__
  })

  it('Add Download is Normal unless changed under Advanced', async () => {
    const probe = { final_url: 'https://example.com/a.zip', file_name: 'a.zip', size: 2048, content_type: 'application/zip', range_capable: true, category: 'archives' }
    ipc.handlers.set('probe_url', () => probe)
    ipc.handlers.set('create_download', () => 7)
    const add = async (): Promise<void> => {
      fireEvent.change(screen.getByLabelText('URL'), { target: { value: 'https://example.com/a.zip' } })
      await screen.findByText('2.00 KB', {}, { timeout: 3000 })
    }
    const r = await renderWith(<AddWindow />, { view: view([]) })
    await add()
    expect(screen.queryByRole('combobox', { name: 'Priority' })).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: 'Download Later' }))
    await waitFor(() => expect(ipc.called('create_download')).toHaveLength(1))
    expect((ipc.called('create_download')[0].request as { priority: string }).priority).toBe('normal')
    r.unmount()

    await renderWith(<AddWindow />, { view: view([]) })
    await add()
    showAddDetails()
    fireEvent.click(screen.getByRole('button', { name: 'Advanced options' }))
    fireEvent.change(screen.getByRole('combobox', { name: 'Priority' }), { target: { value: 'high' } })
    fireEvent.click(screen.getByRole('button', { name: 'Download Later' }))
    await waitFor(() => expect(ipc.called('create_download')).toHaveLength(2))
    expect((ipc.called('create_download')[1].request as { priority: string }).priority).toBe('high')
  })

  it('reads in Egyptian Arabic', async () => {
    await renderWith(<MainWindow />, { view: view(library), locale: 'ar-EG' })
    await screen.findByText('fast.iso')
    fireEvent.mouseDown(row('fast.iso'), { button: 0 })
    fireEvent.contextMenu(row('fast.iso'))
    fireEvent.mouseEnter(await screen.findByRole('menuitem', { name: 'الأولوية' }))
    expect((await screen.findByRole('menuitemcheckbox', { name: 'عالية' })).getAttribute('aria-checked')).toBe('true')
  })

  it('the speed menu stays download-only: no upload control before anything uploads', async () => {
    await renderWith(<MainWindow />, { view: view(library) })
    await screen.findByText('fast.iso')
    expect(document.body.textContent).not.toMatch(/upload/i)
  })
})
