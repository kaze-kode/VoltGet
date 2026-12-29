// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Desktop notices: what VoltGet says when its window is not on screen.
 *
 * The shell draws them (`src-tauri/src/notice.rs`) and this is the whole of
 * the frontend's side of that seam: a notice goes out, an action comes back.
 * Nothing here knows how a notice is rendered, and nothing in the shell knows
 * what an action means — the id travels out and back untouched, and the main
 * window turns it into one of the commands it already has.
 */

import { invoke } from '@tauri-apps/api/core'
import { listen, type UnlistenFn } from '@tauri-apps/api/event'

export type NoticeKind = 'info' | 'success' | 'warn'

export interface NoticeAction {
  /** Meaningful to whoever sent the notice; opaque to the shell. */
  id: string
  label: string
}

export interface DesktopNotice {
  /** The event, not the notice: a second one with the same id replaces it. */
  id: string
  title: string
  body: string
  /** A third line, in the reader's direction: why a download failed. */
  detail?: string
  kind: NoticeKind
  actions?: NoticeAction[]
  /** Milliseconds on screen; absent takes the default. */
  timeout_ms?: number | null
}

/** Show it, unless Windows asked for quiet — then `false`, and nothing shown. */
export const showNotice = (notice: DesktopNotice): Promise<boolean> => invoke<boolean>('notice_show', { notice })

/**
 * The user chose an action: the main window is told, and the notice closes —
 * or, with `keep` (more wait in it), stays to show the next one (GUI-053).
 */
export const chooseNotice = (id: string, action: string, keep = false): Promise<void> => invoke('notice_action', keep ? { id, action, keep } : { id, action })

/** Dismissed or timed out. Nothing else happens. */
export const dismissNotice = (): Promise<void> => invoke('notice_dismiss')

/**
 * The chime a finished download plays, played by the shell through Windows'
 * sound API (`chime.rs`): `false` when Windows would not play it.
 */
export const playChime = (): Promise<boolean> => invoke<boolean>('play_chime')

/** Grow the notice to fit text that did not fit. */
export const fitNotice = (content: number, viewport: number): Promise<void> => invoke('notice_fit', { content, viewport })

export const onNoticeAction = (cb: (e: { id: string; action: string }) => void): Promise<UnlistenFn> =>
  listen<{ id: string; action: string }>('voltget://notice_action', (e) => cb(e.payload))

/**
 * Whether a download's own window (Progress or completion) is open. That
 * window already shows what happened to it, so a notification would say it
 * twice.
 */
export const downloadWindowOpen = (id: number): Promise<boolean> =>
  invoke<boolean | null>('download_window_open', { id }).then((open) => open === true)

/** The close button put the main window in the notification area. */
export const onHiddenToTray = (cb: () => void): Promise<UnlistenFn> => listen('voltget://hidden_to_tray', () => cb())
