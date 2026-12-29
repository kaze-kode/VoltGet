// SPDX-License-Identifier: AGPL-3.0-only
import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor, within } from '@testing-library/react'
import { item, renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import { defaultLayout, LAYOUT_KEY, moveColumn, visibleColumns, withWidth, columnDef, type TableLayout } from '../model/columns'
import { shortcutRows } from '../main/ShortcutsDialog'

const library = [
  item({ id: 1, name: 'ubuntu.iso', state: 'downloading', done: 400, categoryId: 'archives' }),
  item({ id: 2, name: 'report.pdf', state: 'completed', done: 1000, categoryId: 'documents' })
]

async function main(): Promise<void> {
  await renderWith(<MainWindow />, { view: view(library) })
  await screen.findByText('ubuntu.iso')
}

const grid = (): HTMLElement => screen.getByRole('grid')
const headerButton = (name: string): HTMLButtonElement =>
  within(screen.getByRole('columnheader', { name })).getByRole('button') as HTMLButtonElement
const headerButtons = (): HTMLButtonElement[] =>
  screen.getAllByRole('columnheader').map((h) => within(h).getByRole('button') as HTMLButtonElement)
const saved = (): TableLayout => JSON.parse(localStorage.getItem(LAYOUT_KEY) ?? '{}')
const grip = (name: string): HTMLElement => within(screen.getByRole('columnheader', { name })).getByRole('separator')
/** The rows' ids in the order they are drawn (the default sort is newest first). */
const drawnRows = (): string[] => screen.getAllByRole('row').slice(1).map((r) => r.id)

describe('column helpers', () => {
  it('a width stays within the column bounds', () => {
    const l = defaultLayout()
    const size = columnDef('size')
    expect(withWidth(l, 'size', 5).widths.size).toBe(size.min)
    expect(withWidth(l, 'size', 99_999).widths.size).toBe(size.max)
    expect(withWidth(l, 'size', 101.6).widths.size).toBe(102)
  })

  it('a column moves one place among the visible ones, and the name stays first', () => {
    const l = defaultLayout()
    const shown = visibleColumns(l).map((c) => c.id)
    const second = shown[1]
    const third = shown[2]
    const moved = visibleColumns(moveColumn(l, second, 1)).map((c) => c.id)
    expect(moved.slice(0, 3)).toEqual([shown[0], third, second])
    expect(moveColumn(l, second, -1)).toBe(l)
    expect(moveColumn(l, 'name', 1)).toBe(l)
    const last = shown[shown.length - 1]
    expect(moveColumn(l, last, 1)).toBe(l)
  })
})

describe('the header from the keyboard', () => {
  it('is one tab stop that the arrows move along, mirrored right to left', async () => {
    await main()
    const buttons = headerButtons()
    expect(buttons.filter((b) => b.tabIndex === 0)).toHaveLength(1)
    buttons[0].focus()
    fireEvent.keyDown(buttons[0], { key: 'ArrowRight' })
    expect(document.activeElement).toBe(buttons[1])
    expect(buttons[1].tabIndex).toBe(0)
    expect(buttons[0].tabIndex).toBe(-1)
    fireEvent.keyDown(buttons[1], { key: 'End' })
    expect(document.activeElement).toBe(buttons[buttons.length - 1])
    fireEvent.keyDown(buttons[buttons.length - 1], { key: 'Home' })
    expect(document.activeElement).toBe(buttons[0])

    document.documentElement.dir = 'rtl'
    try {
      fireEvent.keyDown(buttons[0], { key: 'ArrowLeft' })
      // Left goes to the next column right to left.
      expect(document.activeElement).toBe(buttons[1])
    } finally {
      document.documentElement.dir = 'ltr'
    }
  })

  it('header keys do not move the list', async () => {
    await main()
    fireEvent.mouseDown(within(grid()).getByText('report.pdf').closest('[role="row"]')!, { button: 0 })
    const before = grid().getAttribute('aria-activedescendant')
    const b = headerButtons()[0]
    b.focus()
    fireEvent.keyDown(b, { key: 'End' })
    fireEvent.keyDown(document.activeElement!, { key: 'PageDown' })
    expect(grid().getAttribute('aria-activedescendant')).toBe(before)
  })

  it('Ctrl+arrows narrow and widen a column, towards its grip', async () => {
    await main()
    const b = headerButton('Size')
    b.focus()
    const start = Number(grip('Size').getAttribute('aria-valuenow'))
    fireEvent.keyDown(b, { key: 'ArrowRight', ctrlKey: true })
    await waitFor(() => expect(saved().widths.size).toBe(start + 16))
    fireEvent.keyDown(b, { key: 'ArrowLeft', ctrlKey: true })
    await waitFor(() => expect(saved().widths.size).toBe(start))
    // Resizing keeps the keyboard on the header.
    expect(document.activeElement).toBe(b)

    document.documentElement.dir = 'rtl'
    try {
      fireEvent.keyDown(b, { key: 'ArrowLeft', ctrlKey: true })
      await waitFor(() => expect(saved().widths.size).toBe(start + 16))
    } finally {
      document.documentElement.dir = 'ltr'
    }
  })

  it('Ctrl+Shift+arrows move a column, and the keyboard stays on it', async () => {
    await main()
    const before = headerButtons().map((b) => b.textContent)
    const second = headerButtons()[1]
    second.focus()
    fireEvent.keyDown(second, { key: 'ArrowRight', ctrlKey: true, shiftKey: true })
    await waitFor(() => expect(headerButtons()[2].textContent).toBe(before[1]))
    expect(headerButtons()[1].textContent).toBe(before[2])
    expect(document.activeElement?.textContent).toBe(before[1])
    // The name column never moves.
    const name = headerButton('Name')
    name.focus()
    fireEvent.keyDown(name, { key: 'ArrowRight', ctrlKey: true, shiftKey: true })
    expect(headerButtons()[0]).toBe(headerButton('Name'))
  })

  it('Ctrl+plus fits a column, Down goes to the list, Shift+F10 opens the column menu', async () => {
    await main()
    const b = headerButton('Size')
    b.focus()
    fireEvent.keyDown(b, { key: '+', ctrlKey: true })
    await waitFor(() => expect(saved().widths.size).toBeGreaterThan(0))
    fireEvent.keyDown(b, { key: 'F10', shiftKey: true })
    expect(await screen.findByRole('menuitemcheckbox', { name: 'Queue' })).toBeTruthy()
    fireEvent.keyDown(screen.getByRole('menu'), { key: 'Escape' })
    await waitFor(() => expect(screen.queryByRole('menu')).toBeNull())
    // Closing the menu returns to the column that opened it.
    expect(document.activeElement).toBe(headerButton('Size'))
    fireEvent.keyDown(headerButton('Size'), { key: 'ArrowDown' })
    expect(document.activeElement).toBe(grid())
    expect(grid().getAttribute('aria-activedescendant')).toBe(drawnRows()[0])
  })

  it('a column grip is a splitter: it has a value and answers the arrows, Home, End and Enter', async () => {
    await main()
    const g = grip('Size')
    const size = columnDef('size')
    expect(g.tabIndex).toBe(-1)
    expect(Number(g.getAttribute('aria-valuemin'))).toBe(size.min)
    expect(Number(g.getAttribute('aria-valuemax'))).toBe(size.max)
    const start = Number(g.getAttribute('aria-valuenow'))
    g.focus()
    fireEvent.keyDown(g, { key: 'ArrowRight' })
    await waitFor(() => expect(Number(grip('Size').getAttribute('aria-valuenow'))).toBe(start + 4))
    fireEvent.keyDown(grip('Size'), { key: 'Home' })
    await waitFor(() => expect(saved().widths.size).toBe(size.min))
    fireEvent.keyDown(grip('Size'), { key: 'End' })
    await waitFor(() => expect(saved().widths.size).toBe(size.max))
    fireEvent.keyDown(grip('Size'), { key: 'Enter' })
    await waitFor(() => expect(saved().widths.size).toBeLessThan(size.max))
  })
})

describe('cells from the keyboard', () => {
  it('Left and Right move from cell to cell; Up and Down keep the column', async () => {
    await main()
    grid().focus()
    const [firstRow, secondRow] = drawnRows()
    fireEvent.keyDown(grid(), { key: 'ArrowDown' })
    expect(grid().getAttribute('aria-activedescendant')).toBe(firstRow)
    fireEvent.keyDown(grid(), { key: 'ArrowRight' })
    const cols = screen.getAllByRole('columnheader')
    const first = within(cols[0]).getByRole('button').textContent
    const active = (): HTMLElement => document.getElementById(grid().getAttribute('aria-activedescendant')!)!
    expect(active().getAttribute('role')).toBe('gridcell')
    expect(active().getAttribute('aria-colindex')).toBe('1')
    expect(active().className).toContain('cell-focused')
    expect(first).toBeTruthy()
    fireEvent.keyDown(grid(), { key: 'ArrowRight' })
    expect(active().getAttribute('aria-colindex')).toBe('2')
    fireEvent.keyDown(grid(), { key: 'ArrowDown' })
    expect(active().id.startsWith(`cell-${secondRow.slice(4)}-`)).toBe(true)
    expect(active().getAttribute('aria-colindex')).toBe('2')
    // Left past the first cell goes back to the whole row.
    fireEvent.keyDown(grid(), { key: 'ArrowLeft' })
    fireEvent.keyDown(grid(), { key: 'ArrowLeft' })
    expect(grid().getAttribute('aria-activedescendant')).toBe(secondRow)
    expect(grid().getAttribute('aria-colcount')).toBe(String(cols.length))
  })
})

describe('the shortcuts list', () => {
  it('names the new keys', () => {
    const labels = shortcutRows((k) => k).map(([, label]) => label)
    expect(labels).toEqual(expect.arrayContaining(['shortcuts.cells', 'shortcuts.resizeColumn', 'shortcuts.moveColumn', 'shortcuts.autoSizeColumn']))
  })
})
