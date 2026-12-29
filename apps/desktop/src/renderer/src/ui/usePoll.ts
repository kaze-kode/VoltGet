// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Reading something again every few seconds, only while the window is on
 * screen (GUI-070). A tool window hidden with the main window — or behind
 * it, minimised — asks nothing of the Core; shown again, it reads at once
 * and carries on.
 *
 * Hidden to the tray, a window's page still says `document.visibilityState`
 * is "visible": WebView2 is not told (W2, measured in the real app for a
 * minute). So the shell says so itself (`voltget://shell_hidden`, tray.rs)
 * when it hides a window to the tray and when it shows it again.
 */

import { useEffect, useRef } from 'react'
import { listen } from '@tauri-apps/api/event'

export const EV_SHELL_HIDDEN = 'voltget://shell_hidden'

let shellHidden = false
const watchers = new Set<() => void>()
let listening = false

/** Start following the shell's word on this window being hidden (idempotent). */
export function watchShell(): void {
  if (listening || typeof window === 'undefined') return
  listening = true
  void listen<boolean>(EV_SHELL_HIDDEN, (e) => {
    shellHidden = e.payload === true
    for (const w of Array.from(watchers)) w()
  }).catch(() => {
    listening = false
  })
}

/** Whether this window is off screen: the page's own word, or the shell's. */
export const windowHidden = (): boolean => (typeof document !== 'undefined' && document.hidden) || shellHidden

/**
 * Call `read` now and every `ms` while the window is on screen; nothing while
 * it is hidden, and at once when it is shown again. Returns the stop, for an
 * effect's cleanup.
 */
export function pollWhileShown(read: () => void, ms: number): () => void {
  let timer: number | undefined
  const stop = (): void => {
    if (timer !== undefined) window.clearInterval(timer)
    timer = undefined
  }
  const start = (): void => {
    stop()
    if (windowHidden()) return
    read()
    timer = window.setInterval(read, ms)
  }
  const onVisibility = (): void => (windowHidden() ? stop() : timer === undefined ? start() : undefined)
  watchShell()
  start()
  document.addEventListener('visibilitychange', onVisibility)
  watchers.add(onVisibility)
  return () => {
    stop()
    document.removeEventListener('visibilitychange', onVisibility)
    watchers.delete(onVisibility)
  }
}

export function usePoll(fn: () => void, ms: number): void {
  const ref = useRef(fn)
  ref.current = fn
  useEffect(() => pollWhileShown(() => ref.current(), ms), [ms])
}
