// SPDX-License-Identifier: AGPL-3.0-only
/**
 * VoltGet's own title bar (Owner Addendum 02; Owner Override 04: one chrome
 * for every VoltGet window). The main window's, and every tool window's
 * through `Frame` — Settings, About, Add Download, Properties, Network … —
 * the same bar: the Volt V, the window's name, and its minimize, maximize /
 * restore and close — the Progress window's chrome, in the main window's
 * hierarchy:
 *
 *   [V] VoltGet                                             —   □   ×
 *   [V] Options — VoltGet                                   —   □   ×
 *   [V] About VoltGet — VoltGet                                  —   ×
 *
 * It replaces the system caption (the windows have no decorations), and is a
 * real title bar: the whole bar drags the window (Tauri's
 * `data-tauri-drag-region="deep"`, every part of it that is not a control),
 * a double-click maximizes or restores a window that can be (Tauri does
 * nothing for one that is not resizable), dragging it to a screen edge snaps,
 * a right-click on it or Alt+Space opens the window's system menu, and the
 * maximize button offers Windows 11's Snap Layouts (`caption.rs`). A window
 * that keeps its size (About), or a form that fits its content (Add
 * Download), has no maximize button (`windows.rs::maximizable`). The frame — rounded
 * corners, shadow, resize borders, Win+arrows — stays the system's
 * (`windows.rs::own_frame`), and the window's title stays set for the taskbar
 * and Alt+Tab.
 */

import { useEffect } from 'react'
import { showSystemMenu } from '../tauri/native'
import { VoltMark, WindowControls } from '../windows/ProgressChrome'

export interface TitleBarProps {
  /** What the bar names: the product in the main window, the window's localised title in a tool window. */
  title?: string
  /** A window that keeps its size has no maximize button and no Snap Layouts. */
  maximizable?: boolean
}

export function TitleBar({ title = 'VoltGet', maximizable = true }: TitleBarProps): JSX.Element {
  // Alt+Space: the window's system menu under the bar's start, as a native
  // caption shows it (Move, Size and Close from the keyboard).
  useEffect(() => {
    const onKey = (e: KeyboardEvent): void => {
      if (!e.altKey || e.ctrlKey || e.metaKey || e.shiftKey || (e.code !== 'Space' && e.key !== ' ')) return
      e.preventDefault()
      void showSystemMenu(false).catch(() => undefined)
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [])
  return (
    <header
      className="titlebar"
      data-tauri-drag-region="deep"
      onContextMenu={(e) => {
        // The bar's own menu is the window's, as on any Windows title bar;
        // its buttons keep theirs (none).
        e.preventDefault()
        if (!(e.target as Element).closest('button')) void showSystemMenu(true).catch(() => undefined)
      }}
    >
      <VoltMark className="titlebar-logo" id="titlebar-logo" />
      {/* The main window: the product's name, the same in every language (as
          the taskbar shows it). A tool window: its title, as the taskbar shows it. */}
      <span className="titlebar-title">{title}</span>
      <WindowControls snap={maximizable} maximizable={maximizable} />
    </header>
  )
}
