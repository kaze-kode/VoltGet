// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Access keys for the menu bar: Alt+F opens File, as in any Windows program.
 *
 * Each menu takes the first letter of its own name that no menu before it
 * has taken, so the keys follow the language: Datei is Alt+D in German, as
 * German Windows does it. A name with no Latin letter at all (Japanese,
 * Arabic, Persian, Chinese, Thai, Greek, Cyrillic...) takes the menu's
 * English letter instead, shown after the name as Windows shows it: ファイル (F).
 *
 * A key matches by what it types or by where it is. The character covers any
 * layout whose letters are the label's. The physical key (`KeyF`) covers a
 * keyboard in another script, where Alt+the key marked F types something
 * else.
 */

/** The English letter each top-level menu falls back to. */
export const FALLBACK: Readonly<Record<string, string>> = {
  file: 'F',
  edit: 'E',
  downloads: 'D',
  view: 'V',
  tools: 'T',
  help: 'H'
}

export interface Mnemonic {
  /** The letter, upper case A-Z. */
  key: string
  /** Where it is in the label, or -1 when it is shown after the label. */
  at: number
}

/** A label's letters, with diacritics taken off: É is E, ü is U. */
function plain(ch: string): string {
  return ch.normalize('NFD').replace(/[\u0300-\u036f]/g, '').toUpperCase()
}

/** Access keys for menus with these ids and labels, in order. */
export function mnemonics(menus: readonly { id: string; label: string }[]): Mnemonic[] {
  const used = new Set<string>()
  return menus.map((m) => {
    const chars = Array.from(m.label)
    for (let i = 0; i < chars.length; i++) {
      const c = plain(chars[i])
      if (/^[A-Z]$/.test(c) && !used.has(c)) {
        used.add(c)
        return { key: c, at: i }
      }
    }
    // No free Latin letter in the name: the menu's own, then any other.
    const wanted = FALLBACK[m.id] ?? 'A'
    const letters = [wanted, ...'ABCDEFGHIJKLMNOPQRSTUVWXYZ']
    const key = letters.find((l) => !used.has(l)) ?? wanted
    used.add(key)
    return { key, at: -1 }
  })
}

/** Whether a key press is Alt+this access key. */
export function matches(e: Pick<KeyboardEvent, 'key' | 'code' | 'altKey' | 'ctrlKey' | 'metaKey'>, key: string): boolean {
  if (!e.altKey || e.ctrlKey || e.metaKey) return false
  return (e.key.length === 1 && plain(e.key) === key) || e.code === `Key${key}`
}

/** The first letter of a label, for finding an item by typing it. */
export function initial(label: string): string {
  const first = Array.from(label.trim())[0] ?? ''
  return plain(first)
}
