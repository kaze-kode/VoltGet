// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Wall-clock marks on the way from a click to a window showing a download.
 *
 * Each mark is the first time something happened in this window, in Unix
 * milliseconds, so marks from the main window, the shell (see
 * `windows.rs::trace`) and a Progress window line up on one clock. They are
 * used by development/QA timing instrumentation and read by nothing in the
 * app; recording one is a clock read and an object write.
 */

declare global {
  interface Window {
    __VOLTGET_TRACE__?: Record<string, number>
  }
}

export type TraceMark =
  /** Main window: the open command was dispatched to the shell. */
  | 'dispatch'
  /** Main window: the shell answered the open command. */
  | 'invoked'
  /** This window's script started running. */
  | 'script'
  /** Preferences, language and the Core's snapshot are in hand. */
  | 'booted'
  /** The Progress window painted its first frame for a download. */
  | 'shell'
  /** That frame carried the download's own state (name, progress). */
  | 'state'
  /** The first frame painted after a live sample from the Core. */
  | 'live'
  /** The throughput history the Core kept before this window opened arrived. */
  | 'history'

/** Record `name` the first time it happens. */
export function mark(name: TraceMark): void {
  if (typeof window === 'undefined') return
  const marks = (window.__VOLTGET_TRACE__ ??= {})
  marks[name] ??= Date.now()
}

/** Record `name` once the frame now being built has been painted. */
export function markPainted(name: TraceMark): void {
  if (typeof window === 'undefined' || window.__VOLTGET_TRACE__?.[name] !== undefined) return
  if (typeof requestAnimationFrame !== 'function') return mark(name)
  // After the next frame starts: the frame holding this render has gone out.
  requestAnimationFrame(() => setTimeout(() => mark(name), 0))
}

/** Forget every mark, so the next open is measured from scratch. */
export function resetTrace(): void {
  if (typeof window !== 'undefined') window.__VOLTGET_TRACE__ = {}
}
