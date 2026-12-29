// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Menu access keys: Alt+letter opens a menu, a letter inside a menu moves to
 * its item, and the keys follow the language.
 */
import { describe, expect, it } from 'vitest'
import { fireEvent, screen, waitFor } from '@testing-library/react'
import { renderWith, view } from './harness'
import { MainWindow } from '../main/MainWindow'
import { initial, matches, mnemonics } from '../ui/mnemonics'

const menus = (labels: string[]) =>
  ['file', 'edit', 'downloads', 'view', 'tools', 'help'].map((id, i) => ({ id, label: labels[i] }))

const alt = (key: string, code: string) => ({ key, code, altKey: true, ctrlKey: false, metaKey: false })

describe('menu access keys', () => {
  it('take the first free letter of each name, in the language shown', () => {
    expect(mnemonics(menus(['File', 'Edit', 'Downloads', 'View', 'Tools', 'Help'])).map((m) => m.key).join('')).toBe('FEDVTH')
    // German: Datei, Bearbeiten, Downloads (D is taken: o), Ansicht, Extras, Hilfe.
    const de = mnemonics(menus(['Datei', 'Bearbeiten', 'Downloads', 'Ansicht', 'Extras', 'Hilfe']))
    expect(de.map((m) => m.key).join('')).toBe('DBOAEH')
    expect(de[2].at).toBe(1)
    // A letter with an accent counts as the letter.
    expect(mnemonics([{ id: 'file', label: 'Édition' }])[0]).toEqual({ key: 'E', at: 0 })
  })

  it('fall back to the English letter, shown after the name, for a name with none', () => {
    const ja = mnemonics(menus(['ファイル', '編集', 'ダウンロード', '表示', 'ツール', 'ヘルプ']))
    expect(ja.map((m) => m.key).join('')).toBe('FEDVTH')
    expect(ja.every((m) => m.at === -1)).toBe(true)
  })

  it('match by the letter typed or by the key pressed', () => {
    expect(matches(alt('f', 'KeyF'), 'F')).toBe(true)
    // An Arabic keyboard: Alt+the key marked F types a different letter.
    expect(matches(alt('ب', 'KeyF'), 'F')).toBe(true)
    expect(matches({ ...alt('f', 'KeyF'), altKey: false }, 'F')).toBe(false)
    expect(matches({ ...alt('f', 'KeyF'), ctrlKey: true }, 'F')).toBe(false)
    expect(initial('Übersicht')).toBe('U')
  })

  it('Alt+F opens File, a letter moves within it, and Escape gives the keyboard back', async () => {
    await renderWith(<MainWindow />, { view: view([]) })
    const table = document.querySelector('.table') as HTMLElement
    table.focus()
    fireEvent.keyDown(window, { key: 'f', code: 'KeyF', altKey: true })
    const menu = await screen.findByRole('menu')
    expect(screen.getByRole('menuitem', { name: 'File' }).getAttribute('aria-expanded')).toBe('true')
    expect(screen.getByRole('menuitem', { name: 'File' }).getAttribute('aria-keyshortcuts')).toBe('Alt+F')

    // Typing a letter moves to the next item starting with it.
    const first = Array.from(menu.querySelectorAll('[role="menuitem"]')).find((el) => !el.getAttribute('aria-disabled'))
    const letter = first?.textContent?.trim()[0] ?? 'A'
    fireEvent.keyDown(menu, { key: letter.toLowerCase() })
    await waitFor(() => expect(menu.querySelector('.menu-item.active')?.textContent?.trim()[0]?.toUpperCase()).toBe(letter.toUpperCase()))

    fireEvent.keyDown(menu, { key: 'Escape' })
    await waitFor(() => expect(screen.queryByRole('menu')).toBeNull())
    // The menu gave the keyboard to its title; Escape there goes back to the list.
    fireEvent.keyDown(document.activeElement as HTMLElement, { key: 'Escape' })
    expect(document.activeElement).toBe(table)
  })
})
