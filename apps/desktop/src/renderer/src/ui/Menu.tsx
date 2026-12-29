// SPDX-License-Identifier: AGPL-3.0-only
/**
 * A desktop popup menu: the menu bar's dropdowns, row and column-header
 * context menus, the sidebar's queue menu.
 *
 * Behaves like a Windows menu: arrow keys move, Home/End jump, Enter or
 * Space activates, the arrow towards the submenu (→ in LTR, ← in RTL) opens
 * it and the opposite arrow closes it, Escape closes one level, a click
 * outside closes everything. Disabled items stay visible and skip focus.
 * Menus are kept inside the window.
 *
 * With the mouse, a submenu opens after a short rest on its row (passing
 * over it does nothing), and an open one stays open for a moment while the
 * pointer crosses a neighbouring row on its way into it, as Windows menus
 * do. A click on the row opens it at once.
 */

import { useEffect, useId, useLayoutEffect, useRef, useState, type ReactNode } from 'react'
import { initial } from './mnemonics'
import { createPortal } from 'react-dom'
import { Check, ChevronRight } from 'lucide-react'

export type MenuEntry =
  | {
      kind?: 'item'
      id: string
      label: string
      shortcut?: string
      disabled?: boolean
      checked?: boolean
      danger?: boolean
      icon?: ReactNode
      onSelect: () => void
    }
  | { kind: 'separator'; id?: string }
  | { kind: 'submenu'; id: string; label: string; disabled?: boolean; icon?: ReactNode; items: MenuEntry[] }
  | { kind: 'label'; id: string; label: string }

type Item = Exclude<MenuEntry, { kind: 'separator' } | { kind: 'label' }>

const isFocusable = (e: MenuEntry): e is Item => (e.kind === undefined || e.kind === 'item' || e.kind === 'submenu') && !e.disabled

export interface MenuProps {
  items: MenuEntry[]
  /** Where to open: a point (context menu) or below/beside a rectangle. */
  at: { x: number; y: number } | { rect: DOMRect; side: 'below' | 'beside' }
  /** `escape`: closed by Escape (the menu bar then keeps the keyboard). */
  onClose: (why?: 'escape') => void
  /** Called by the root menu with ←/→ so the menu bar can switch menus. */
  onSideways?: (dir: -1 | 1) => void
  label?: string
  /** Focus the first item on open (keyboard-opened menus). */
  autoFocus?: boolean
  level?: number
  /** Closes the whole tree; a submenu gets its root's. */
  onDone?: () => void
  /** The pointer came into this (sub)menu: its parent keeps it open. */
  onPointerIn?: () => void
}

const rtl = (): boolean => document.documentElement.dir === 'rtl'

/** How long the pointer rests on a submenu's row before it opens. */
export const SUBMENU_OPEN_MS = 150
/** How long an open submenu waits for the pointer crossing a sibling row. */
export const SUBMENU_GRACE_MS = 300


export function Menu({ items, at, onClose, onSideways, label, autoFocus = true, level = 0, onDone, onPointerIn }: MenuProps): JSX.Element {
  const done = onDone ?? onClose
  const ref = useRef<HTMLDivElement>(null)
  const [pos, setPos] = useState<{ left: number; top: number } | null>(null)
  const [active, setActive] = useState<number>(-1)
  // The item the keyboard is on is the menu's active descendant, so a screen
  // reader says each one while the arrows move (GUI-032), and it is scrolled
  // into view in a menu taller than the window (GUI-031).
  const base = useId()
  const itemId = (i: number): string => `${base}-item-${i}`
  useEffect(() => {
    if (active < 0) return
    ref.current?.querySelector<HTMLElement>(`[data-index="${active}"]`)?.scrollIntoView?.({ block: 'nearest' })
  }, [active])
  const [open, setOpen] = useState<{ index: number; rect: DOMRect; keyboard: boolean } | null>(null)
  // Pointer intent: a pending submenu open, a pending close of the open one.
  const opening = useRef<number | undefined>(undefined)
  const closing = useRef<number | undefined>(undefined)
  const settle = (): void => {
    window.clearTimeout(opening.current)
    window.clearTimeout(closing.current)
  }
  useEffect(() => settle, [])

  useLayoutEffect(() => {
    const el = ref.current
    if (!el) return
    const { width, height } = el.getBoundingClientRect()
    const vw = window.innerWidth
    const vh = window.innerHeight
    let left: number
    let top: number
    if ('rect' in at) {
      if (at.side === 'below') {
        left = rtl() ? at.rect.right - width : at.rect.left
        top = at.rect.bottom
      } else {
        left = rtl() ? at.rect.left - width + 2 : at.rect.right - 2
        top = at.rect.top - 4
        if (!rtl() && left + width > vw) left = at.rect.left - width + 2
        if (rtl() && left < 0) left = at.rect.right - 2
      }
    } else {
      left = rtl() ? at.x - width : at.x
      top = at.y
    }
    left = Math.max(4, Math.min(left, vw - width - 4))
    if (top + height > vh - 4) top = Math.max(4, ('rect' in at && at.side === 'below' ? at.rect.top - height : vh - height - 4))
    setPos({ left, top })
  }, [at])

  useEffect(() => {
    if (autoFocus) setActive(items.findIndex(isFocusable))
    ref.current?.focus()
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])

  useEffect(() => {
    if (level > 0) return
    const down = (e: MouseEvent): void => {
      if (!(e.target as HTMLElement).closest('.menu')) onClose()
    }
    const blur = (): void => onClose()
    window.addEventListener('mousedown', down, true)
    window.addEventListener('blur', blur)
    window.addEventListener('resize', blur)
    return () => {
      window.removeEventListener('mousedown', down, true)
      window.removeEventListener('blur', blur)
      window.removeEventListener('resize', blur)
    }
  }, [level, onClose])

  const move = (dir: 1 | -1, from = active): void => {
    for (let n = 1; n <= items.length; n++) {
      const i = (from + dir * n + items.length * n) % items.length
      if (isFocusable(items[i])) {
        setActive(i)
        return
      }
    }
  }

  const activate = (i: number, keyboard: boolean): void => {
    const e = items[i]
    if (!e || !isFocusable(e)) return
    settle()
    if (e.kind === 'submenu') {
      const node = ref.current?.querySelector<HTMLElement>(`[data-index="${i}"]`)
      if (node) setOpen({ index: i, rect: node.getBoundingClientRect(), keyboard })
      return
    }
    done()
    e.onSelect()
  }

  const onKey = (e: React.KeyboardEvent): void => {
    const into = rtl() ? 'ArrowLeft' : 'ArrowRight'
    const out = rtl() ? 'ArrowRight' : 'ArrowLeft'
    if (open) return
    switch (e.key) {
      case 'ArrowDown':
        move(1)
        break
      case 'ArrowUp':
        move(-1)
        break
      case 'Home':
        setActive(items.findIndex(isFocusable))
        break
      case 'End':
        move(-1, 0)
        break
      case 'Enter':
      case ' ':
        if (active >= 0) activate(active, true)
        break
      case 'Escape':
        onClose('escape')
        break
      default:
        // A letter moves to the next item that starts with it, as in any
        // Windows menu.
        if (e.key.length === 1 && e.key !== ' ' && !e.ctrlKey && !e.altKey && !e.metaKey) {
          const want = initial(e.key)
          for (let n = 1; n <= items.length; n++) {
            const i = (Math.max(active, 0) + n) % items.length
            const it = items[i]
            if (isFocusable(it) && initial(it.label) === want) {
              setActive(i)
              break
            }
          }
          break
        }
        if (e.key === into && active >= 0 && items[active]?.kind === 'submenu') activate(active, true)
        else if (e.key === into && level === 0 && onSideways) onSideways(rtl() ? -1 : 1)
        else if (e.key === out && level > 0) onClose()
        else if (e.key === out && level === 0 && onSideways) onSideways(rtl() ? 1 : -1)
        else return
    }
    e.preventDefault()
    e.stopPropagation()
  }

  const sub = open ? items[open.index] : null

  return createPortal(
    <>
      <div
        ref={ref}
        className="menu"
        role="menu"
        aria-label={label}
        aria-activedescendant={active >= 0 && !!items[active] && isFocusable(items[active]) ? itemId(active) : undefined}
        tabIndex={-1}
        onKeyDown={onKey}
        onContextMenu={(e) => e.preventDefault()}
        onMouseEnter={onPointerIn}
        style={{ left: pos?.left ?? -9999, top: pos?.top ?? -9999, zIndex: 1000 + level }}
      >
        {items.map((e, i) => {
          if (e.kind === 'separator') return <div key={e.id ?? `sep-${i}`} className="menu-sep" role="separator" />
          if (e.kind === 'label') return <div key={e.id} className="menu-label" role="presentation">{e.label}</div>
          const isSub = e.kind === 'submenu'
          const checked = !isSub && e.checked
          return (
            <div
              key={e.id}
              id={itemId(i)}
              data-index={i}
              role={!isSub && e.checked !== undefined ? 'menuitemcheckbox' : 'menuitem'}
              aria-checked={!isSub && e.checked !== undefined ? e.checked : undefined}
              aria-disabled={e.disabled || undefined}
              aria-haspopup={isSub ? 'menu' : undefined}
              aria-keyshortcuts={!isSub && e.shortcut ? e.shortcut : undefined}
              aria-expanded={isSub ? open?.index === i : undefined}
              className={'menu-item' + (i === active ? ' active' : '') + (e.disabled ? ' disabled' : '') + (!isSub && e.danger ? ' danger' : '')}
              onMouseEnter={() => {
                if (e.disabled) return
                setActive(i)
                window.clearTimeout(opening.current)
                if (isSub) {
                  window.clearTimeout(closing.current)
                  if (open?.index !== i) opening.current = window.setTimeout(() => activate(i, false), SUBMENU_OPEN_MS)
                } else if (open) {
                  window.clearTimeout(closing.current)
                  closing.current = window.setTimeout(() => setOpen(null), SUBMENU_GRACE_MS)
                }
              }}
              onMouseDown={(ev) => ev.preventDefault()}
              onClick={() => activate(i, false)}
            >
              <span className="menu-check">{checked ? <Check size={16} /> : e.icon ?? null}</span>
              <span className="menu-text">{e.label}</span>
              {!isSub && e.shortcut && <span className="menu-kbd" dir="ltr" aria-hidden="true">{e.shortcut}</span>}
              {isSub && <ChevronRight className="menu-arrow" size={16} aria-hidden="true" />}
            </div>
          )
        })}
      </div>
      {open && sub && sub.kind === 'submenu' && (
        <Menu
          items={sub.items}
          at={{ rect: open.rect, side: 'beside' }}
          level={level + 1}
          onDone={done}
          autoFocus={open.keyboard}
          label={sub.label}
          onPointerIn={() => {
            // Arrived: the submenu stays, and its row is the one lit.
            window.clearTimeout(closing.current)
            window.clearTimeout(opening.current)
            setActive(open.index)
          }}
          onClose={() => {
            setOpen(null)
            ref.current?.focus()
          }}
        />
      )}
    </>,
    document.body
  )
}
