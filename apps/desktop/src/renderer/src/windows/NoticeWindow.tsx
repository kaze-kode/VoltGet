// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The notice itself: one small card in the corner of the screen.
 *
 * It is a window because the main window is not on screen — that is the only
 * reason it exists — but it behaves like a notification and not like a
 * window: the shell gives it no decorations, no taskbar button and no focus,
 * and it closes itself after a few seconds whether or not anyone looked at
 * it. Ignoring it is an answer, and so is the ×.
 *
 * A notice arriving while one shows waits behind it, warnings first, and
 * comes next — it never wipes the one being read (GUI-053). One with the
 * same id replaces it in place, which is what makes a burst of clipboard
 * notifications one notice. The pointer or the keyboard on the card holds
 * its clock; leaving starts it again. Once the card has the keyboard, F1
 * opens Help (GUI-047).
 */

import { useEffect, useRef, useState } from 'react'
import { AlertTriangle, Check, Info, X } from 'lucide-react'
import { useI18n } from '../i18n'
import { openTool } from '../app/windows'
import { chooseNotice, dismissNotice, fitNotice, type DesktopNotice } from '../tauri/notice'
import { currentWindow, onWindowArgs } from '../tauri/native'
import { ICON as SIZE } from '../ui/icons'

/** How long a notice stays. Longer when there is something to decide. */
const WITH_ACTIONS = 10_000
const PLAIN = 6_000

const ICON = { info: Info, success: Check, warn: AlertTriangle }

const initial = (): DesktopNotice | null => (currentWindow().args as DesktopNotice | null) ?? null

/** Where a newcomer goes in the waiting line: warnings before the rest, else in arrival order. */
export function enqueueNotice(queue: readonly DesktopNotice[], n: DesktopNotice): DesktopNotice[] {
  const rest = queue.filter((q) => q.id !== n.id)
  if (n.kind !== 'warn') return [...rest, n]
  const at = rest.findIndex((q) => q.kind !== 'warn')
  return at < 0 ? [...rest, n] : [...rest.slice(0, at), n, ...rest.slice(at)]
}

export function NoticeWindow(): JSX.Element | null {
  const { t } = useI18n()
  const [notice, setNotice] = useState<DesktopNotice | null>(initial)
  const [waiting, setWaiting] = useState<DesktopNotice[]>([])
  const timer = useRef<number | undefined>(undefined)
  const shown = useRef(notice)
  shown.current = notice
  const waitingRef = useRef(waiting)
  waitingRef.current = waiting

  // Another notice arrives as arguments, the way every other window is asked
  // to show something new: the same one replaces it, another waits its turn.
  useEffect(() => {
    let off: (() => void) | undefined
    void onWindowArgs((a) => {
      const n = (a as DesktopNotice | null) ?? null
      if (!n) return
      const cur = shown.current
      if (!cur || cur.id === n.id) setNotice(n)
      else setWaiting((q) => enqueueNotice(q, n))
    }).then((u) => (off = u))
    return () => off?.()
  }, [])

  /** Done with this one: the next, or the window goes. */
  const next = (): void => {
    const [head, ...rest] = waitingRef.current
    if (head) {
      setWaiting(rest)
      setNotice(head)
    } else void dismissNotice().catch(() => undefined)
  }
  const nextRef = useRef(next)
  nextRef.current = next

  // The card takes the keyboard only once clicked, and F1 then opens Help, as
  // in every window (GUI-047, D13). The notice stays: F1 is not an answer.
  const tRef = useRef(t)
  tRef.current = t
  useEffect(() => {
    const onKey = (e: KeyboardEvent): void => {
      if (e.key !== 'F1' || e.ctrlKey || e.altKey || e.shiftKey) return
      e.preventDefault()
      void openTool('help', tRef.current).catch(() => undefined)
    }
    window.addEventListener('keydown', onKey)
    return () => window.removeEventListener('keydown', onKey)
  }, [])

  // Each notice starts its own clock, so one is not cut short by the one
  // before it; hovering or focusing the card holds it (GUI-053).
  const [held, setHeld] = useState(false)
  useEffect(() => {
    if (!notice || held) return
    window.clearTimeout(timer.current)
    const ms = notice.timeout_ms ?? (notice.actions?.length ? WITH_ACTIONS : PLAIN)
    timer.current = window.setTimeout(() => nextRef.current(), ms)
    return () => window.clearTimeout(timer.current)
  }, [notice, held])

  // The window is sized to what the card needs: taller for a longer
  // language, a larger display scale or a two-line file name, shorter for a
  // one-line notice. The card fills the window (it is the window's edge), so
  // its natural height is read with that stretch lifted for one layout.
  const card = useRef<HTMLDivElement>(null)
  useEffect(() => {
    if (!notice) return
    const frame = window.requestAnimationFrame(() => {
      const el = card.current
      if (!el) return
      el.style.minHeight = '0'
      const needed = el.offsetHeight
      el.style.minHeight = ''
      void fitNotice(needed, window.innerHeight).catch(() => undefined)
    })
    return () => window.cancelAnimationFrame(frame)
  }, [notice])

  if (!notice) return null
  const Icon = ICON[notice.kind] ?? Info
  return (
    <div
      ref={card}
      className={'desk-notice ' + notice.kind}
      role="alert"
      onPointerEnter={() => setHeld(true)}
      onPointerLeave={() => setHeld(false)}
      onFocus={() => setHeld(true)}
      onBlur={(e) => {
        if (!e.currentTarget.contains(e.relatedTarget as Node | null)) setHeld(false)
      }}
    >
      <span className="desk-notice-icon">
        <Icon size={SIZE.control} />
      </span>
      <div className="desk-notice-text">
        <strong className="desk-notice-title">{notice.title}</strong>
        {notice.body && (
          // The block takes the page's direction; the text inside is
          // isolated, so a Latin file name in an Arabic notice sits on the
          // reading side without reordering around it.
          <div className="desk-notice-body" title={notice.body}>
            <bdi>{notice.body}</bdi>
          </div>
        )}
        {notice.detail && <div className="desk-notice-detail">{notice.detail}</div>}
      </div>
      <button
        type="button"
        className="desk-notice-close"
        aria-label={t('common.close')}
        onClick={() => next()}
      >
        <X size={SIZE.inline} />
      </button>
      {waiting.length > 0 && <span className="desk-notice-more">+{waiting.length}</span>}
      {!!notice.actions?.length && (
        <div className="desk-notice-actions">
          {notice.actions.map((a, i) => (
            <button
              key={a.id}
              type="button"
              className={'btn btn-sm' + (i === 0 ? ' btn-primary' : '')}
              onClick={() => {
                const more = waitingRef.current.length > 0
                void chooseNotice(notice.id, a.id, more).catch(() => undefined)
                if (more) next()
              }}
            >
              {a.label}
            </button>
          ))}
        </div>
      )}
    </div>
  )
}
