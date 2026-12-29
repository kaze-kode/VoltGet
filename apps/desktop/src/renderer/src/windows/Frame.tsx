// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The layout every tool window shares: VoltGet's own title bar (the main
 * window's, `TitleBar`), content, then a button row in the Windows order
 * (secondary actions first, the primary action last). The Progress window
 * brings its own header instead (`header`).
 *
 * Escape closes the window when it is cancellable; Enter runs the primary
 * action unless focus is in a multi-line field. The window's title follows
 * the language live.
 */

import { useEffect, useLayoutEffect, useRef, type ReactNode } from 'react'
import { useI18n } from '../i18n'
import { openTool, windowTitle } from '../app/windows'
import { fitThisWindow, setThisWindowTitle, type ToolWindow } from '../tauri/native'
import { TitleBar } from '../main/TitleBar'
import { requestClose } from '../ui/closeGuard'
import { useMaximized, useWindowActive } from './ProgressChrome'

/**
 * The windows with no maximize button and no Snap Layouts
 * (`windows.rs::maximizable`): About keeps its size, and Add Download, a form
 * that fits its content, resizes but does not maximize.
 */
export const NO_MAXIMIZE: ReadonlySet<ToolWindow> = new Set<ToolWindow>(['about', 'add'])

export function useWindowTitle(kind: ToolWindow, name?: string): void {
  const { t } = useI18n()
  useEffect(() => {
    void setThisWindowTitle(windowTitle(kind, t, name)).catch(() => undefined)
  }, [kind, name, t])
}

export interface FrameProps {
  kind: ToolWindow
  /** For a Properties window: the file name in the title. */
  name?: string
  children: ReactNode
  buttons?: ReactNode
  /** Enter runs this, outside text areas; it is told where Enter was pressed. */
  onEnter?: (target: HTMLElement) => void
  cancellable?: boolean
  className?: string
  /**
   * A form window sized for its content: grows when a language, the display
   * scale or an expanded section needs more room, so its fields and buttons
   * are never scrolled out of reach, and shrinks back to its default size.
   * List windows leave this off; their lists scroll.
   */
  fit?: boolean
  /** Fit to the smaller completion geometry rather than this kind's own. */
  compact?: boolean
  /** A window that draws its own title bar (Progress) puts it here, above the body, in place of VoltGet's title bar. */
  header?: ReactNode
}

export function Frame({ kind, name, children, buttons, onEnter, cancellable = true, className, fit = false, compact = false, header }: FrameProps): JSX.Element {
  const { t } = useI18n()
  useWindowTitle(kind, name)
  const max = useMaximized()
  const active = useWindowActive()
  // Every window has VoltGet's title bar, but the one that brings its own.
  const bar = header === undefined && kind !== 'progress'
  const bodyRef = useRef<HTMLDivElement>(null)
  useEffect(() => {
    const body = bodyRef.current
    if (!fit || !body || typeof ResizeObserver === 'undefined') return
    let frame = 0
    // One fit at a time. The shell scales `content / viewport` by the height
    // the window has when the call lands, so a second call measured before
    // the first one landed grew the window past its content and the next
    // measure shrank it back (402 … 469 → 561 → 672 → 561). A change seen
    // while a fit is in flight is measured again once it has landed.
    let inflight = false
    let again = false
    let live = true
    // Add Download grows downwards from where its top is, so the URL the user
    // is typing in stays put; About keeps growing about its centre.
    const keepTop = kind === 'add'
    const marker = (on: boolean): void => {
      // A test hook for layout-stability checks (GUI-114), never in a release build.
      if (import.meta.env.DEV) document.body.toggleAttribute('data-fitting', on)
    }
    const check = (): void => {
      if (inflight) {
        again = true
        return
      }
      cancelAnimationFrame(frame)
      frame = requestAnimationFrame(() => {
        // The body's natural height: where its last child ends, plus padding.
        const last = body.lastElementChild
        if (!last) return
        const pad = (parseFloat(getComputedStyle(body).paddingBottom) || 0) + (parseFloat(getComputedStyle(last).marginBottom) || 0)
        const ends = last.getBoundingClientRect().bottom - body.getBoundingClientRect().top + body.scrollTop + pad
        // While it overflows, the scroll height is exact.
        const natural = body.scrollHeight > body.clientHeight + (compact ? 1 : 0) ? Math.max(body.scrollHeight, ends) : ends
        // A form (About, Add) in whole pixels: its content can end on a
        // fraction of one, and the shell leaves a change of a pixel or less
        // alone, so a form one pixel short kept a 1 px scrollbar. It asks for
        // the pixel it lacks and one more; the completion view is as it was.
        const content = window.innerHeight - body.clientHeight + (compact ? natural : Math.ceil(natural))
        const short = !compact && content > window.innerHeight && content - window.innerHeight <= 1
        const ask = short ? window.innerHeight + 2 : content
        // A form never shrinks for two pixels or less. At 150 % and 175 % its
        // content rounds to device pixels up to 2 px short of the height it
        // was made at, and taking them back moved Download Now on the first
        // frame (real-app check L-1, GUI-001). It still grows for every pixel
        // it lacks.
        if (!compact && ask < window.innerHeight && window.innerHeight - ask <= 2) return
        if (!(Math.abs(ask - window.innerHeight) > 1 || compact)) return
        inflight = true
        marker(true)
        void fitThisWindow(ask, window.innerHeight, compact, keepTop)
          .catch(() => undefined)
          .finally(() => {
            inflight = false
            marker(false)
            if (live && again) {
              again = false
              check()
            }
          })
      })
    }
    const ro = new ResizeObserver(check)
    const watch = (): void => {
      ro.observe(body)
      for (const c of Array.from(body.children)) ro.observe(c)
    }
    const mo = new MutationObserver(() => {
      watch()
      check()
    })
    watch()
    mo.observe(body, { childList: true, subtree: true })
    check()
    // Text measured in the fallback font is narrower or wider than in Inter:
    // measure once more when the web font is ready.
    void document.fonts?.ready.then(() => live && check())
    return () => {
      live = false
      ro.disconnect()
      mo.disconnect()
      cancelAnimationFrame(frame)
      marker(false)
    }
  }, [fit, compact, kind])
  // A new window's page does not always get keyboard focus with the window;
  // give it to the first field (or the primary button) so Tab, Enter and
  // Escape work at once.
  useEffect(() => {
    try {
      // A Progress or completion window may have been shown without taking
      // focus from what the user was doing (the shell decides); it must not
      // take it itself.
      if (kind !== 'progress') window.focus()
    } catch {
      /* not available (tests) */
    }
    if (document.activeElement && document.activeElement !== document.body) return
    const first = document.querySelector<HTMLElement>('.tool-body input:not([disabled]), .tool-body select:not([disabled]), .tool-body textarea:not([disabled]), .tool-buttons .btn-primary:not([disabled])')
    first?.focus()
  }, [kind])
  const tRef = useRef(t)
  tRef.current = t
  useEffect(() => {
    const onKey = (e: KeyboardEvent): void => {
      // F1 opens Help from every window, as from the main one (GUI-047).
      if (e.key === 'F1' && !e.ctrlKey && !e.altKey && !e.shiftKey) {
        e.preventDefault()
        if (kind !== 'help') void openTool('help', tRef.current).catch(() => undefined)
        return
      }
      if (document.querySelector('.menu, .backdrop')) return
      const el = e.target as HTMLElement
      if (e.key === 'Escape' && cancellable) {
        e.preventDefault()
        // A window with a draft asks first (GUI-012).
        void requestClose()
      } else if (e.key === 'Enter' && onEnter && el.tagName !== 'TEXTAREA' && el.tagName !== 'BUTTON' && !e.shiftKey) {
        e.preventDefault()
        onEnter(el)
      }
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [cancellable, onEnter, kind])
  return (
    <div className={'tool ' + (className ?? '') + (bar ? ' has-titlebar' + (max ? ' is-max' : '') + (active ? '' : ' is-inactive') : '')}>
      {bar ? <TitleBar title={windowTitle(kind, t, name)} maximizable={!NO_MAXIMIZE.has(kind)} /> : header}
      <div className="tool-body" ref={bodyRef}>
        {children}
      </div>
      {buttons && <div className="tool-buttons">{buttons}</div>}
    </div>
  )
}

/**
 * A labelled form row: label on the start side, control on the end side.
 * Its help is the control's description too (`aria-describedby`), so a
 * screen reader says it with the field, not only someone who looks (GUI-093).
 */
export function Field({ label, help, error, htmlFor, children }: { label: string; help?: string; error?: string; htmlFor?: string; children: ReactNode }): JSX.Element {
  const helpId = help && htmlFor ? `${htmlFor}-help` : undefined
  // A refused value's reason, said at the field and tied to its control
  // (GUI-080); the control is marked invalid while it shows.
  const errorId = error && htmlFor ? `${htmlFor}-error` : undefined
  useLayoutEffect(() => {
    const el = htmlFor ? document.getElementById(htmlFor) : null
    const mine = [helpId, errorId].filter((x): x is string => !!x)
    if (!el || !mine.length) return
    const ids = (el.getAttribute('aria-describedby') ?? '').split(/\s+/).filter(Boolean)
    const missing = mine.filter((m) => !ids.includes(m))
    if (missing.length) el.setAttribute('aria-describedby', [...ids, ...missing].join(' '))
    if (errorId) el.setAttribute('aria-invalid', 'true')
    return () => {
      const left = (el.getAttribute('aria-describedby') ?? '').split(/\s+/).filter((x) => x && !mine.includes(x))
      if (left.length) el.setAttribute('aria-describedby', left.join(' '))
      else el.removeAttribute('aria-describedby')
      if (errorId) el.removeAttribute('aria-invalid')
    }
  })
  return (
    <div className="field">
      <label className="field-label" htmlFor={htmlFor}>
        {label}
      </label>
      <div className="field-control">
        {children}
        {help && (
          <div id={helpId} className="field-help">
            {help}
          </div>
        )}
        {error && (
          <div id={errorId} className="field-error" role="alert">
            {error}
          </div>
        )}
      </div>
    </div>
  )
}
