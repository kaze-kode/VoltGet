// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Rows that did not change do not render again when a progress frame
 * arrives (GUI-023), and the main window does not re-subscribe its key
 * listener or read layout every frame (GUI-024).
 */
import { act } from '@testing-library/react'
import { describe, expect, it, vi } from 'vitest'
import { item, renderWith, view } from './harness'

const cellCalls = new Map<number, number>()
vi.mock('../model/columns', async () => {
  const real = await vi.importActual<typeof import('../model/columns')>('../model/columns')
  return {
    ...real,
    renderCell: (...args: Parameters<typeof real.renderCell>) => {
      const id = args[0].id
      cellCalls.set(id, (cellCalls.get(id) ?? 0) + 1)
      return real.renderCell(...args)
    }
  }
})

const { MainWindow } = await import('../main/MainWindow')

describe('progress frames re-render only the row that moved (GUI-023)', () => {
  it('ten rows, one moving: the other nine are not rendered again', async () => {
    const rows = Array.from({ length: 10 }, (_, i) => item({ id: i + 1, state: i === 0 ? 'downloading' : 'queued', done: 10 }))
    const r = await renderWith(<MainWindow />, { view: view(rows) })
    cellCalls.clear()
    for (let f = 0; f < 5; f++) {
      const now = r.store.getSnapshot()
      const moved = { ...now.byId.get(1)!, done: 100 + f * 50, speed: 1000 + f }
      const downloads = now.downloads.map((d) => (d.id === 1 ? moved : d))
      act(() => r.store.set({ ...now, downloads, byId: new Map(downloads.map((d) => [d.id, d])) }))
    }
    expect(cellCalls.get(1) ?? 0).toBeGreaterThan(0)
    for (let id = 2; id <= 10; id++) expect(cellCalls.get(id) ?? 0, `row ${id}`).toBe(0)
  })

  it('the key listener is added once, not again with every frame (GUI-024)', async () => {
    const add = vi.spyOn(window, 'addEventListener')
    const rows = [item({ id: 1, state: 'downloading' })]
    const r = await renderWith(<MainWindow />, { view: view(rows) })
    const keydowns = (): number => add.mock.calls.filter(([type]) => type === 'keydown').length
    const before = keydowns()
    for (let f = 0; f < 5; f++) {
      const now = r.store.getSnapshot()
      const moved = { ...now.byId.get(1)!, done: 100 + f }
      act(() => r.store.set({ ...now, downloads: [moved], byId: new Map([[1, moved]]) }))
    }
    expect(keydowns()).toBe(before)
    add.mockRestore()
  })

  it('five progress frames of ten moving downloads read no computed style (GUI-024)', async () => {
    const rows = Array.from({ length: 10 }, (_, i) => item({ id: i + 1, state: 'downloading', done: 10, speed: 100 }))
    const r = await renderWith(<MainWindow />, { view: view(rows) })
    // Settled after the first paint (fonts, column fitting) before counting.
    await act(async () => new Promise((res) => setTimeout(res, 50)))
    const style = vi.spyOn(window, 'getComputedStyle')
    try {
      for (let f = 0; f < 5; f++) {
        const now = r.store.getSnapshot()
        const downloads = now.downloads.map((d) => ({ ...d, done: d.done + 100 * (f + 1), speed: 1000 + f * d.id }))
        act(() => r.store.set({ ...now, downloads, byId: new Map(downloads.map((d) => [d.id, d])) }))
      }
      expect(style).not.toHaveBeenCalled()
    } finally {
      style.mockRestore()
    }
  })
})
