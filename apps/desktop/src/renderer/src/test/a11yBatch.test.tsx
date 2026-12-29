// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Keyboard and screen-reader reach (V1 master register GUI-030, GUI-031,
 * GUI-032, GUI-036, GUI-041, GUI-046, GUI-060, GUI-093).
 */
import { useState } from 'react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { act, fireEvent, screen, waitFor, within } from '@testing-library/react'
import { ipc } from './setup'
import { item, MAIN_QUEUE, renderWith, view, showAddDetails } from './harness'
import { MainWindow } from '../main/MainWindow'
import { CustomizeToolbar, Toolbar, type ToolbarItem } from '../main/Toolbar'
import { QueuesWindow } from '../windows/QueuesWindow'
import { AddWindow } from '../windows/AddWindow'
import { Menu } from '../ui/Menu'
import { OptionsWindow } from '../windows/OptionsWindow'

afterEach(() => {
  vi.unstubAllGlobals()
})

describe('menus (GUI-031, GUI-032)', () => {
  it('the keyboard item is the active descendant and is scrolled into view', async () => {
    const scrolled: string[] = []
    const proto = HTMLElement.prototype as unknown as { scrollIntoView?: (o?: unknown) => void }
    const before = proto.scrollIntoView
    proto.scrollIntoView = function (this: HTMLElement) {
      scrolled.push(this.textContent ?? '')
    }
    try {
      const items = Array.from({ length: 30 }, (_, i) => ({ id: `i${i}`, label: `Item ${i}`, onSelect: () => undefined }))
      await renderWith(<Menu items={items} at={{ x: 10, y: 10 }} onClose={() => undefined} label="Long" />)
      const menu = screen.getByRole('menu', { name: 'Long' })
      await waitFor(() => expect(menu.getAttribute('aria-activedescendant')).toBeTruthy())
      const first = document.getElementById(menu.getAttribute('aria-activedescendant')!)
      expect(first?.textContent).toContain('Item 0')
      fireEvent.keyDown(menu, { key: 'End' })
      await waitFor(() => expect(document.getElementById(menu.getAttribute('aria-activedescendant')!)?.textContent).toContain('Item 29'))
      expect(scrolled.at(-1)).toContain('Item 29')
    } finally {
      proto.scrollIntoView = before
    }
  })
})

describe('toolbar (GUI-030, GUI-046)', () => {
  it('keeps one tab stop after the button holding it is removed', async () => {
    const commands = { enabled: () => true, run: vi.fn(), pending: () => false, reach: () => null } as never
    function Bar(): JSX.Element {
      const [items, setItems] = useState<ToolbarItem[]>(['add', 'resume', 'pause', 'options'])
      return (
        <>
          <Toolbar items={items} commands={commands} onMenu={() => undefined} onAddMenu={() => undefined} />
          <button onClick={() => setItems(['add', 'resume'])}>shrink</button>
        </>
      )
    }
    await renderWith(<Bar />)
    const bar = (): HTMLElement => screen.getByRole('toolbar', { name: 'Commands' })
    fireEvent.focus(within(bar()).getAllByRole('button').at(-1)!)
    fireEvent.click(screen.getByRole('button', { name: 'shrink' }))
    expect(within(bar()).getAllByRole('button').filter((b) => b.tabIndex === 0)).toHaveLength(1)
  })

  it('Customize Toolbar is a group of checkboxes, and the focused row is the one Move Up moves', async () => {
    const save = vi.fn()
    await renderWith(<CustomizeToolbar items={['add', 'resume', 'pause']} onSave={save} onClose={() => undefined} />)
    expect(screen.queryByRole('listbox')).toBeNull()
    const group = screen.getByRole('group', { name: 'Customize Toolbar…' })
    const boxes = within(group).getAllByRole('checkbox')
    fireEvent.focus(boxes[1])
    fireEvent.click(screen.getByRole('button', { name: 'Move Up' }))
    fireEvent.click(screen.getByRole('button', { name: 'Save' }))
    expect(save.mock.calls[0][0].slice(0, 2)).toEqual(['resume', 'add'])
  })
})

describe('Inspector Pause keeps the focus (GUI-041)', () => {
  it('is aria-disabled while the pause is on its way, never natively disabled', async () => {
    ipc.handlers.set('pause_download', () => new Promise((r) => setTimeout(() => r(null), 50)))
    await renderWith(<MainWindow />, { view: view([item({ id: 1, name: 'run.iso', state: 'downloading' })]) })
    await screen.findByText('run.iso')
    fireEvent.keyDown(screen.getByRole('grid'), { key: 'a', ctrlKey: true })
    const region = await screen.findByRole('region', { name: 'Selected download' })
    const pause = within(region).getByRole('button', { name: /Pause/ })
    pause.focus()
    fireEvent.click(pause)
    await waitFor(() => expect(ipc.called('pause_download')).toHaveLength(1))
    expect((pause as HTMLButtonElement).disabled).toBe(false)
    expect(document.activeElement).toBe(pause)
  })
})

describe('Queue start order by keyboard (GUI-060)', () => {
  it('arrows choose, Alt+Down moves the chosen download down', async () => {
    ipc.handlers.set('move_download', () => null)
    const a = item({ id: 1, name: 'a.zip', state: 'queued' })
    const b = item({ id: 2, name: 'b.zip', state: 'queued' })
    await renderWith(<QueuesWindow />, { view: view([a, b], { queues: [{ ...MAIN_QUEUE, order: [1, 2] }] }) })
    const list = await screen.findByRole('listbox', { name: 'Start order' })
    expect(list.tabIndex).toBe(0)
    fireEvent.keyDown(list, { key: 'ArrowDown' })
    await waitFor(() => expect(list.getAttribute('aria-activedescendant')).toBe('qo-1'))
    fireEvent.keyDown(list, { key: 'ArrowDown', altKey: true })
    await waitFor(() => expect(ipc.called('move_download')).toEqual([{ id: 1, index: 1 }]))
  })

  it('Home and End jump, Alt+Up moves up, and nothing moves past either end', async () => {
    ipc.handlers.set('move_download', () => null)
    const d = [1, 2, 3].map((id) => item({ id, name: `${'abc'[id - 1]}.zip`, state: 'queued' }))
    await renderWith(<QueuesWindow />, { view: view(d, { queues: [{ ...MAIN_QUEUE, order: [1, 2, 3] }] }) })
    const list = await screen.findByRole('listbox', { name: 'Start order' })
    const at = (id: number): Promise<void> => waitFor(() => expect(list.getAttribute('aria-activedescendant')).toBe(`qo-${id}`))
    fireEvent.keyDown(list, { key: 'ArrowDown' })
    await at(1)
    fireEvent.keyDown(list, { key: 'End' })
    await at(3)
    fireEvent.keyDown(list, { key: 'Home' })
    await at(1)
    // The first cannot go further up, nor the last further down.
    fireEvent.keyDown(list, { key: 'ArrowUp', altKey: true })
    fireEvent.keyDown(list, { key: 'End' })
    await at(3)
    fireEvent.keyDown(list, { key: 'ArrowDown', altKey: true })
    await new Promise((r) => setTimeout(r, 20))
    expect(ipc.called('move_download')).toEqual([])
    // Alt+Up moves the last one up one place.
    fireEvent.keyDown(list, { key: 'ArrowUp', altKey: true })
    await waitFor(() => expect(ipc.called('move_download')).toEqual([{ id: 3, index: 1 }]))
  })
})

describe('field help is the control\'s description (GUI-093)', () => {
  it('Add › Advanced: the headers box is described by its help', async () => {
    await renderWith(<AddWindow />, { view: view([]) })
    showAddDetails()
    fireEvent.click(screen.getByRole('button', { name: 'Advanced options' }))
    const headers = await screen.findByLabelText('Extra headers')
    const ids = (headers.getAttribute('aria-describedby') ?? '').split(' ')
    expect(ids).toContain('add-headers-help')
    expect(document.getElementById('add-headers-help')?.textContent).toBe('One per line, as Name: value.')
  })
})

describe('sidebar names at narrow widths (GUI-036)', () => {
  it('every sidebar button keeps a name and a tooltip in the icon rail', async () => {
    vi.stubGlobal('matchMedia', (q: string) => ({ matches: q.includes('900px'), media: q, addEventListener: () => undefined, removeEventListener: () => undefined, addListener: () => undefined, removeListener: () => undefined }))
    await renderWith(<MainWindow />, { view: view([]) })
    const nav = screen.getByRole('navigation', { name: /./ })
    for (const b of within(nav).getAllByRole('button')) {
      expect(b.textContent?.trim().length, b.outerHTML).toBeGreaterThan(0)
      expect(b.getAttribute('title'), b.outerHTML).toBeTruthy()
    }
  })
})

describe('Options page list keeps its tab stop (GUI-090)', () => {
  it('a detail-level change that hides the chosen page moves the stop to the page shown', async () => {
    await renderWith(<OptionsWindow />, { view: view([]), prefs: { detailLevel: 'advanced' } })
    const nav = screen.getByRole('navigation', { name: /Options/ })
    // Proxy shows at Simple now (GUI-086); Data Quotas does not.
    fireEvent.click(within(nav).getByRole('button', { name: 'Data Quotas' }))
    await waitFor(() => expect(within(nav).getByRole('button', { name: 'Data Quotas' }).tabIndex).toBe(0))
    act(() => ipc.emit('voltget://ui_prefs_changed', { detailLevel: 'simple' }))
    await waitFor(() => expect(within(nav).queryByRole('button', { name: 'Data Quotas' })).toBeNull())
    // The page list is one tab stop; the note under it is its own link.
    const stops = within(nav).getAllByRole('button').filter((b) => b.classList.contains('page-tab') && b.tabIndex === 0)
    expect(stops).toHaveLength(1)
    expect(stops[0].getAttribute('aria-current')).toBe('page')
  })

  it('the keyboard goes to that stop when the chosen page is hidden under it (W2, real app)', async () => {
    await renderWith(<OptionsWindow />, { view: view([]), prefs: { detailLevel: 'advanced' } })
    const nav = screen.getByRole('navigation', { name: /Options/ })
    fireEvent.click(within(nav).getByRole('button', { name: 'Data Quotas' }))
    await waitFor(() => expect(within(nav).getByRole('button', { name: 'Data Quotas' }).tabIndex).toBe(0))
    // A control of the chosen page has the keyboard, as it does when the level is changed from the page itself.
    const control = document.querySelector<HTMLElement>('#options-page button, #options-page input, #options-page select')
    control?.focus()
    act(() => ipc.emit('voltget://ui_prefs_changed', { detailLevel: 'simple' }))
    await waitFor(() => expect(within(nav).queryByRole('button', { name: 'Data Quotas' })).toBeNull())
    const stop = within(nav).getAllByRole('button').find((b) => b.classList.contains('page-tab') && b.tabIndex === 0)!
    await waitFor(() => expect(document.activeElement).toBe(stop))
  })

  it('after the change, Tab from the window reaches the page list once, and Shift+Tab leaves it', async () => {
    await renderWith(<OptionsWindow />, { view: view([]), prefs: { detailLevel: 'advanced' } })
    const nav = screen.getByRole('navigation', { name: /Options/ })
    fireEvent.click(within(nav).getByRole('button', { name: 'Data Quotas' }))
    act(() => ipc.emit('voltget://ui_prefs_changed', { detailLevel: 'simple' }))
    await waitFor(() => expect(within(nav).queryByRole('button', { name: 'Data Quotas' })).toBeNull())
    // The order Tab walks: what can take focus, enabled, not hidden.
    const order = Array.from(document.querySelectorAll<HTMLElement>('a[href], button, input, select, textarea, summary, [tabindex]')).filter(
      (el) => el.tabIndex >= 0 && !(el as HTMLButtonElement).disabled && !el.closest('[hidden], [inert]')
    )
    const inNav = order.filter((el) => nav.contains(el) && el.classList.contains('page-tab'))
    expect(inNav).toHaveLength(1)
    expect(inNav[0].getAttribute('aria-current')).toBe('page')
    // Tab from whatever comes before the list lands on it; Shift+Tab from it
    // goes back there.
    const at = order.indexOf(inNav[0])
    expect(at).toBeGreaterThan(-1)
    if (at > 0) expect(nav.contains(order[at - 1]) && order[at - 1].classList.contains('page-tab')).toBe(false)
    expect(order[at + 1] && order[at + 1].classList.contains('page-tab')).toBeFalsy()
  })
})
