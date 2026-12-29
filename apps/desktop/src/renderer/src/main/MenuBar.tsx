// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The menu bar, drawn in the page rather than as a native Win32 menu.
 *
 * A native Windows menu bar cannot follow a dark theme, and it would have to
 * be rebuilt in Rust for every language change. This one follows the theme,
 * switches language with the rest of the window, and keeps Windows keyboard
 * behaviour: Alt or F10 focuses it, arrows move between menus, Down or Enter
 * opens one, and while one is open, hovering another title switches to it.
 */

import { forwardRef, useImperativeHandle, useMemo, useRef, useState } from 'react'
import { Menu, type MenuEntry } from '../ui/Menu'
import { matches, mnemonics } from '../ui/mnemonics'

export interface MenuDef {
  id: string
  label: string
  items: MenuEntry[]
}

export interface MenuBarHandle {
  focus: () => void
  /** Alt+letter: open the menu it names, if one does. Returns whether it did. */
  accessKey: (e: KeyboardEvent) => boolean
}

export const MenuBar = forwardRef<MenuBarHandle, { menus: MenuDef[]; label: string }>(function MenuBar({ menus, label }, ref) {
  const [open, setOpen] = useState<{ index: number; keyboard: boolean } | null>(null)
  const [focus, setFocus] = useState(0)
  const buttons = useRef<(HTMLButtonElement | null)[]>([])
  // What had the keyboard before the menu bar took it, for Escape to return to.
  const before = useRef<HTMLElement | null>(null)
  const keys = useMemo(() => mnemonics(menus), [menus])

  const take = (): void => {
    const now = document.activeElement as HTMLElement | null
    if (now && !now.closest('.menubar')) before.current = now
  }

  useImperativeHandle(ref, () => ({
    focus: () => {
      take()
      setFocus(0)
      buttons.current[0]?.focus()
    },
    accessKey: (e) => {
      const i = keys.findIndex((k) => matches(e, k.key))
      if (i < 0) return false
      take()
      buttons.current[i]?.focus()
      openAt(i, true)
      return true
    }
  }))

  const openAt = (index: number, keyboard: boolean): void => {
    const i = (index + menus.length) % menus.length
    setFocus(i)
    setOpen({ index: i, keyboard })
  }

  const current = open ? menus[open.index] : null
  const rect = open ? buttons.current[open.index]?.getBoundingClientRect() : undefined

  return (
    <div className="menubar" role="menubar" aria-label={label}>
      {menus.map((m, i) => (
        <button
          key={m.id}
          ref={(el) => (buttons.current[i] = el)}
          role="menuitem"
          aria-haspopup="menu"
          aria-expanded={open?.index === i}
          aria-keyshortcuts={`Alt+${keys[i]?.key}`}
          // The name alone: the underline is for the eye, and the key is
          // announced from aria-keyshortcuts.
          aria-label={m.label}
          tabIndex={focus === i ? 0 : -1}
          className={'mb-item' + (open?.index === i ? ' open' : '')}
          onMouseDown={(e) => {
            e.preventDefault()
            if (open?.index === i) setOpen(null)
            else {
              if (!open) take()
              openAt(i, false)
            }
          }}
          onMouseEnter={() => {
            if (open && open.index !== i) openAt(i, false)
          }}
          onKeyDown={(e) => {
            const rtl = document.documentElement.dir === 'rtl'
            const next = rtl ? 'ArrowLeft' : 'ArrowRight'
            const prev = rtl ? 'ArrowRight' : 'ArrowLeft'
            if (e.key === next || e.key === prev) {
              const j = (i + (e.key === next ? 1 : -1) + menus.length) % menus.length
              setFocus(j)
              buttons.current[j]?.focus()
            } else if (e.key === 'ArrowDown' || e.key === 'Enter' || e.key === ' ') {
              openAt(i, true)
            } else if (e.key === 'Escape') {
              // Back to where the keyboard was before Alt, not to nowhere.
              const back = before.current
              before.current = null
              if (back && back.isConnected) back.focus()
              else (e.currentTarget as HTMLElement).blur()
            } else return
            e.preventDefault()
          }}
        >
          <Labelled label={m.label} at={keys[i]?.at ?? -1} letter={keys[i]?.key ?? ''} />
        </button>
      ))}
      {open && current && rect && (
        <Menu
          key={current.id}
          items={current.items}
          label={current.label}
          at={{ rect, side: 'below' }}
          autoFocus={open.keyboard}
          onClose={(why) => {
            // Escape, however the menu was opened, leaves its title lit with
            // the keyboard (a second Escape goes back to where it was).
            const i = open.index
            setOpen(null)
            if (open.keyboard || why === 'escape') {
              setFocus(i)
              buttons.current[i]?.focus()
            }
          }}
          onSideways={(dir) => openAt(open.index + dir, true)}
        />
      )}
    </div>
  )
})

/**
 * A menu name with its access key underlined, or the key after the name in
 * brackets when the name has no such letter. The underline is always shown:
 * hiding it until Alt is pressed saves nothing here and hides how to reach
 * the menu.
 */
function Labelled({ label, at, letter }: { label: string; at: number; letter: string }): JSX.Element {
  const chars = Array.from(label)
  if (at < 0) {
    return (
      <>
        {label}
        <span className="mnemonic-suffix" aria-hidden="true">
          {' ('}
          <u>{letter}</u>
          {')'}
        </span>
      </>
    )
  }
  return (
    <>
      {chars.slice(0, at).join('')}
      <u>{chars[at]}</u>
      {chars.slice(at + 1).join('')}
    </>
  )
}
