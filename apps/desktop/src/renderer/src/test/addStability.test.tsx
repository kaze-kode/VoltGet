// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Add Download, steady and single (V1 master register GUI-001, GUI-002,
 * GUI-003, GUI-005, GUI-007):
 * - the facts' box is there while the link is checked and keeps its place
 *   when the answer, or a failure, arrives;
 * - a fit is asked once at a time, from the window's top, so the height does
 *   not hunt past the content and back;
 * - Enter with a click, or a double-click, creates one download;
 * - an unchosen queue says Automatic and sends none, so a rule may choose;
 * - Download Now into a full queue says where it waits before closing.
 */
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { act, fireEvent, screen, waitFor } from '@testing-library/react'
import { ipc, windowApi } from './setup'
import { item, MAIN_QUEUE, renderWith, view, showAddDetails } from './harness'
import { AddWindow } from '../windows/AddWindow'
import { installImeGuard } from '../app/browserGuard'

const URL_A = 'https://example.com/a.zip'
const probe = { final_url: URL_A, file_name: 'a.zip', size: 2048, content_type: 'application/zip', range_capable: true, category: 'archives' }

const deferred = <T,>(): { promise: Promise<T>; resolve: (v: T) => void } => {
  let resolve!: (v: T) => void
  const promise = new Promise<T>((r) => (resolve = r))
  return { promise, resolve }
}

async function typeUrl(url = URL_A): Promise<void> {
  fireEvent.change(screen.getByLabelText('URL'), { target: { value: url } })
}

describe('the facts box keeps its place (GUI-001)', () => {
  it('is there while the link is checked, with the same five rows the answer fills', async () => {
    const answer = deferred<typeof probe>()
    ipc.handlers.set('probe_url', () => answer.promise)
    const { container } = await renderWith(<AddWindow />, { view: view([]) })
    showAddDetails()
    // No link yet: nothing is reserved.
    expect(container.querySelector('.probe-facts')).toBeNull()
    await typeUrl()
    // At once, before the probe is even asked: the box and its rows.
    const box = container.querySelector('.probe-facts') as HTMLElement
    expect(box).toBeTruthy()
    expect(box.classList.contains('pending')).toBe(true)
    expect(box.querySelectorAll('dt')).toHaveLength(5)
    expect(box.textContent).toContain('Checking the link…')
    expect(box.textContent).toContain('example.com')
    // The destination line is held too.
    expect(container.querySelectorAll('.resolved')).toHaveLength(1)
    await act(async () => answer.resolve(probe))
    await screen.findByText('2.00 KB', {}, { timeout: 3000 })
    const after = container.querySelector('.probe-facts') as HTMLElement
    // The same element, filled in: nothing was inserted above Download Now.
    expect(after).toBe(box)
    expect(after.classList.contains('pending')).toBe(false)
    expect(after.querySelectorAll('dt')).toHaveLength(5)
  })

  it('a failed check takes the box\'s place without changing its size', async () => {
    ipc.handlers.set('probe_url', () => {
      throw { kind: 'network', message: 'refused' }
    })
    const { container } = await renderWith(<AddWindow />, { view: view([]) })
    showAddDetails()
    await typeUrl()
    await screen.findByText(/Couldn.t retrieve file details/, {}, { timeout: 3000 })
    const slot = container.querySelector('.probe-slot') as HTMLElement
    // The box stays in the cell, hidden, so the cell keeps its height.
    expect(slot.querySelector('.probe-facts')!.getAttribute('aria-hidden')).toBe('true')
    expect(slot.querySelector('.probe-failed')).toBeTruthy()
    // Download Now still works without an answer.
    expect((screen.getByRole('button', { name: 'Download Now' }) as HTMLButtonElement).disabled).toBe(false)
  })
})

describe('one fit at a time, from the top (GUI-002)', () => {
  const descriptors = {
    scrollHeight: Object.getOwnPropertyDescriptor(HTMLElement.prototype, 'scrollHeight'),
    clientHeight: Object.getOwnPropertyDescriptor(HTMLElement.prototype, 'clientHeight')
  }
  let observers: (() => void)[] = []
  beforeEach(() => {
    observers = []
    vi.stubGlobal(
      'ResizeObserver',
      class {
        constructor(cb: () => void) {
          observers.push(cb)
        }
        observe(): void {}
        disconnect(): void {}
      }
    )
    vi.stubGlobal('requestAnimationFrame', (cb: FrameRequestCallback) => window.setTimeout(() => cb(0), 0))
    vi.stubGlobal('cancelAnimationFrame', (h: number) => window.clearTimeout(h))
    // The body needs 900 px and shows 600: the window must grow by 300.
    Object.defineProperty(HTMLElement.prototype, 'scrollHeight', { configurable: true, get(this: HTMLElement) { return this.classList.contains('tool-body') ? 900 : 0 } })
    Object.defineProperty(HTMLElement.prototype, 'clientHeight', { configurable: true, get(this: HTMLElement) { return this.classList.contains('tool-body') ? 600 : 0 } })
    Object.defineProperty(window, 'innerHeight', { configurable: true, value: 768 })
  })
  afterEach(() => {
    vi.unstubAllGlobals()
    for (const [k, d] of Object.entries(descriptors)) if (d) Object.defineProperty(HTMLElement.prototype, k, d)
  })

  it('a change seen while a fit is in flight is measured once more after it lands, never sent alongside it', async () => {
    const first = deferred<null>()
    let n = 0
    ipc.handlers.set('fit_window', () => (++n === 1 ? first.promise : null))
    await renderWith(<AddWindow />, { view: view([]) })
    await waitFor(() => expect(ipc.called('fit_window')).toHaveLength(1))
    // Add grows from its top, so the field being typed in stays put.
    expect(ipc.called('fit_window')[0]).toMatchObject({ content: 768 - 600 + 900, viewport: 768, keepTop: true })
    // The content changes twice more while the first fit is still in flight.
    act(() => observers.forEach((o) => o()))
    act(() => observers.forEach((o) => o()))
    await new Promise((r) => setTimeout(r, 20))
    expect(ipc.called('fit_window')).toHaveLength(1)
    // It lands (the window is now as tall as asked); one more measure follows,
    // taken at the height the window has now, never the stale 768.
    Object.defineProperty(window, 'innerHeight', { configurable: true, value: 1068 })
    Object.defineProperty(HTMLElement.prototype, 'clientHeight', { configurable: true, get(this: HTMLElement) { return this.classList.contains('tool-body') ? 900 : 0 } })
    await act(async () => first.resolve(null))
    await new Promise((r) => setTimeout(r, 20))
    const calls = ipc.called('fit_window')
    expect(calls.length).toBeLessThanOrEqual(2)
    for (const c of calls.slice(1)) expect(c).toMatchObject({ viewport: 1068 })
  })

  it('never shrinks for two pixels or less, so a display scale\'s rounding does not move Download Now', async () => {
    // The body shows 600 and does not overflow; its last child ends at `ends`.
    let ends = 598
    Object.defineProperty(HTMLElement.prototype, 'scrollHeight', { configurable: true, get(this: HTMLElement) { return this.classList.contains('tool-body') ? 600 : 0 } })
    const rect = Element.prototype.getBoundingClientRect
    Element.prototype.getBoundingClientRect = function (this: Element) {
      const parent = this.parentElement
      const bottom = this.classList.contains('tool-body') ? 600 : parent?.classList.contains('tool-body') && parent.lastElementChild === this ? ends : 0
      return { x: 0, y: 0, top: 0, left: 0, right: 0, width: 0, height: bottom, bottom, toJSON: () => ({}) } as DOMRect
    }
    try {
      ipc.handlers.set('fit_window', () => null)
      await renderWith(<AddWindow />, { view: view([]) })
      await new Promise((r) => setTimeout(r, 30))
      // 2 px less than it is: left alone.
      expect(ipc.called('fit_window')).toHaveLength(0)
      // 3 px less: it shrinks.
      ends = 597
      act(() => observers.forEach((o) => o()))
      await waitFor(() => expect(ipc.called('fit_window')).toHaveLength(1))
      expect(ipc.called('fit_window')[0]).toMatchObject({ content: 768 - 600 + 597, viewport: 768 })
      // Short by even one pixel: it grows (by the pixel and one more).
      ends = 601
      act(() => observers.forEach((o) => o()))
      await waitFor(() => expect(ipc.called('fit_window')).toHaveLength(2))
      expect(ipc.called('fit_window')[1]).toMatchObject({ content: 768 + 2 })
    } finally {
      Element.prototype.getBoundingClientRect = rect
    }
  })
})

describe('one download per Download Now (GUI-003)', () => {
  beforeEach(() => {
    ipc.handlers.set('probe_url', () => probe)
  })

  it('Enter and a click at the same moment create one download', async () => {
    const created = deferred<number>()
    ipc.handlers.set('create_download', () => created.promise)
    await renderWith(<AddWindow />, { view: view([]) })
    await typeUrl()
    await screen.findByText('2.00 KB', {}, { timeout: 3000 })
    fireEvent.keyDown(screen.getByLabelText('URL'), { key: 'Enter' })
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    await act(async () => created.resolve(7))
    await waitFor(() => expect(windowApi.close).toHaveBeenCalled(), { timeout: 2000 })
    expect(ipc.called('create_download')).toHaveLength(1)
  })

  it('a double-click on Download Later creates one download', async () => {
    ipc.handlers.set('create_download', () => 8)
    await renderWith(<AddWindow />, { view: view([]) })
    await typeUrl()
    await screen.findByText('2.00 KB', {}, { timeout: 3000 })
    const later = screen.getByRole('button', { name: 'Download Later' })
    fireEvent.click(later)
    fireEvent.click(later)
    await waitFor(() => expect(windowApi.close).toHaveBeenCalled())
    expect(ipc.called('create_download')).toHaveLength(1)
  })

  it('after a refusal the user can try again', async () => {
    let n = 0
    ipc.handlers.set('create_download', () => {
      if (++n === 1) throw { kind: 'io', message: 'disk' }
      return 9
    })
    await renderWith(<AddWindow />, { view: view([]) })
    await typeUrl()
    await screen.findByText('2.00 KB', {}, { timeout: 3000 })
    fireEvent.click(screen.getByRole('button', { name: 'Download Later' }))
    await screen.findByRole('alert')
    await waitFor(() => expect((screen.getByRole('button', { name: 'Download Later' }) as HTMLButtonElement).disabled).toBe(false))
    fireEvent.click(screen.getByRole('button', { name: 'Download Later' }))
    await waitFor(() => expect(ipc.called('create_download')).toHaveLength(2))
  })
})

describe('the queue an unchosen download goes to (GUI-005)', () => {
  it('Quick Add: no queue field, no extra step, and Download Now sends no queue so a rule may choose', async () => {
    ipc.handlers.set('probe_url', () => probe)
    ipc.handlers.set('create_download', () => 12)
    await renderWith(<AddWindow />, { view: view([], { queues: [MAIN_QUEUE, { ...MAIN_QUEUE, id: 2, name: 'Night' }] }) })
    await typeUrl()
    await screen.findByText('2.00 KB', {}, { timeout: 3000 })
    // The compact view: no Queue or Automatic field, and nothing about queues.
    expect(screen.queryByLabelText('Queue')).toBeNull()
    expect(screen.queryByText('Automatic')).toBeNull()
    expect(screen.queryByRole('combobox', { name: /Queue/ })).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    // One click: no confirmation or choice in between.
    await waitFor(() => expect(ipc.called('create_download')).toHaveLength(1))
    expect(screen.queryByRole('alertdialog')).toBeNull()
    expect(ipc.called('create_download')[0]).toMatchObject({ request: { queue: null } })
  })

  it('says Automatic and sends no queue until the user picks one', async () => {
    ipc.handlers.set('probe_url', () => probe)
    ipc.handlers.set('create_download', () => 10)
    await renderWith(<AddWindow />, { view: view([], { queues: [MAIN_QUEUE, { ...MAIN_QUEUE, id: 2, name: 'Night' }] }) })
    showAddDetails()
    const select = screen.getByLabelText('Queue') as HTMLSelectElement
    expect(select.value).toBe('')
    expect(select.options[select.selectedIndex].textContent).toBe('Automatic')
    await typeUrl()
    await screen.findByText('2.00 KB', {}, { timeout: 3000 })
    fireEvent.click(screen.getByRole('button', { name: 'Download Later' }))
    await waitFor(() => expect(ipc.called('create_download')).toHaveLength(1))
    expect(ipc.called('create_download')[0]).toMatchObject({ request: { queue: null } })
  })

  it('a chosen queue is sent, and Automatic can be chosen again', async () => {
    ipc.handlers.set('probe_url', () => probe)
    ipc.handlers.set('create_download', () => 11)
    await renderWith(<AddWindow />, { view: view([], { queues: [MAIN_QUEUE, { ...MAIN_QUEUE, id: 2, name: 'Night' }] }) })
    showAddDetails()
    const select = screen.getByLabelText('Queue') as HTMLSelectElement
    fireEvent.change(select, { target: { value: '2' } })
    fireEvent.change(select, { target: { value: '' } })
    fireEvent.change(select, { target: { value: '2' } })
    await typeUrl()
    await screen.findByText('2.00 KB', {}, { timeout: 3000 })
    fireEvent.click(screen.getByRole('button', { name: 'Download Later' }))
    await waitFor(() => expect(ipc.called('create_download')).toHaveLength(1))
    expect(ipc.called('create_download')[0]).toMatchObject({ request: { queue: 2 } })
  })
})

describe('Download Now into a full queue says so (GUI-007)', () => {
  it('names the queue it waits in before the window closes', async () => {
    ipc.handlers.set('probe_url', () => probe)
    ipc.handlers.set('create_download', () => 42)
    const { store } = await renderWith(<AddWindow />, { view: view([]) })
    await typeUrl()
    await screen.findByText('2.00 KB', {}, { timeout: 3000 })
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    await waitFor(() => expect(ipc.called('create_download')).toHaveLength(1))
    // The Core reports it, waiting in Main.
    act(() => store.set(view([item({ id: 42, url: URL_A, state: 'queued', queueId: 1 })])))
    expect(await screen.findByText('Added to Main. It starts when the queue has room.')).toBeTruthy()
    // Watched, so its Progress window opens when it runs; this window does
    // not become one for a download that waits (GUI-018).
    expect(ipc.called('lifecycle_watch')).toEqual([{ id: 42 }])
    expect(ipc.called('add_becomes_progress')).toEqual([])
    expect(windowApi.close).not.toHaveBeenCalled()
    await waitFor(() => expect(windowApi.close).toHaveBeenCalled(), { timeout: 4000 })
  })

  it('a download that runs closes at once, with its Progress window to follow', async () => {
    ipc.handlers.set('probe_url', () => probe)
    ipc.handlers.set('create_download', () => 43)
    await renderWith(<AddWindow />, { view: view([item({ id: 43, url: URL_A, state: 'downloading' })]) })
    await typeUrl()
    await screen.findByText('2.00 KB', {}, { timeout: 3000 })
    fireEvent.click(screen.getByRole('button', { name: 'Download Now' }))
    await waitFor(() => expect(windowApi.close).toHaveBeenCalled())
    expect(screen.queryByText(/It starts when the queue has room/)).toBeNull()
  })
})

describe('Enter and Escape belong to the input method while it composes (GUI-011)', () => {
  it('composing Enter neither creates nor closes; Enter after composing does', async () => {
    const off = installImeGuard()
    try {
      ipc.handlers.set('probe_url', () => probe)
      ipc.handlers.set('create_download', () => 12)
      await renderWith(<AddWindow />, { view: view([]) })
      await typeUrl()
      await screen.findByText('2.00 KB', {}, { timeout: 3000 })
      const field = screen.getByLabelText('URL')
      fireEvent.keyDown(field, { key: 'Enter', isComposing: true })
      fireEvent.keyDown(field, { key: 'Escape', keyCode: 229 })
      await new Promise((r) => setTimeout(r, 20))
      expect(ipc.called('create_download')).toEqual([])
      expect(windowApi.close).not.toHaveBeenCalled()
      fireEvent.keyDown(field, { key: 'Enter' })
      await waitFor(() => expect(ipc.called('create_download')).toHaveLength(1))
    } finally {
      off()
    }
  })
})
