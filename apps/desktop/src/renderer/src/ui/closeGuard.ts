// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Closing a window that holds something the user typed (GUI-012).
 *
 * Escape, the title bar's ×, Alt+F4 and the system menu's Close are easy to
 * press by accident, so a window with a draft asks before any of them throws
 * it away. A Cancel button the user chose is not an accident and closes as it
 * always did.
 */

import { useEffect, useRef } from 'react'
import { useI18n } from '../i18n'
import { closeThisWindow, holdThisWindowClose } from '../tauri/native'
import { useConfirm } from './ConfirmDialog'

/** `true` at once with nothing to lose, so a clean window closes in the same moment. */
type Guard = () => true | Promise<boolean>

let guard: Guard | null = null
let closer: (() => Promise<void>) | null = null
/** The question on screen: another close while it is up waits for its answer. */
let asking: Promise<void> | null = null

/** Close this window, unless its draft's owner says to keep it. */
export function requestClose(): Promise<void> {
  if (asking) return asking
  const ok = guard ? guard() : true
  if (ok === true) return (closer ?? closeThisWindow)()
  asking = ok
    .then((yes) => (yes ? (closer ?? closeThisWindow)() : undefined))
    .finally(() => {
      asking = null
    })
  return asking
}

/**
 * What "close" means in this window, when it is not simply closing: Add
 * Download with more waiting shows the next one (GUI-010).
 */
export function useCloser(fn: () => Promise<void>): void {
  useEffect(() => {
    closer = fn
    return () => {
      if (closer === fn) closer = null
    }
  }, [fn])
}

let holders = 0
let letGo: (() => void) | null = null

/**
 * While `active`, Alt+F4 and the system menu's Close go the way of the
 * title bar's × (`requestClose`) instead of closing the window outright. Only
 * a window with something to lose holds, so a clean one still closes at once.
 */
export function useHoldClose(active: boolean): void {
  useEffect(() => {
    if (!active) return
    if (holders++ === 0) letGo = holdThisWindowClose(() => void requestClose().catch(() => undefined))
    return () => {
      if (--holders === 0) {
        letGo?.()
        letGo = null
      }
    }
  }, [active])
}

/**
 * While `dirty`, Escape, the title bar's close and the OS's close ask
 * "Discard what you typed?" first; Keep editing (the default) leaves the
 * window as it is.
 */
export function useCloseGuard(dirty: boolean): void {
  useHoldClose(dirty)
  const { t } = useI18n()
  const ask = useConfirm()
  const state = useRef({ dirty, t, ask })
  state.current = { dirty, t, ask }
  useEffect(() => {
    const mine: Guard = () => {
      const { dirty: d, t: tt, ask: a } = state.current
      if (!d) return true
      return a({
        title: tt('draft.discardTitle'),
        body: tt('draft.discardBody'),
        tone: 'warn',
        buttons: [
          { label: tt('draft.keep'), kind: 'secondary' },
          { label: tt('draft.discard'), kind: 'danger' }
        ],
        cancelIndex: 0
      }).then((i) => i === 1)
    }
    guard = mine
    return () => {
      if (guard === mine) {
        guard = null
        asking = null
      }
    }
  }, [])
}
