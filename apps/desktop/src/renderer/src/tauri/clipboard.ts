// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The clipboard, in both directions.
 *
 * **Out**: [`copyText`] is the one way VoltGet writes to the clipboard.
 * Everything that copies — Copy URL, Copy path, and anything added later —
 * goes through it, so the monitor is always told first and VoltGet's own
 * writes never come back as an offer to download what the user already has.
 * Calling `navigator.clipboard.writeText` directly would work and would be
 * wrong; that is what the suppression is for.
 *
 * **In**: copied text that turned out to hold links arrives as
 * `voltget://clipboard_candidate`, carrying the links and nothing else. The
 * text they were found in never leaves the shell — see
 * `src-tauri/src/clipboard.rs`.
 */

import { invoke } from '@tauri-apps/api/core'
import { listen, type UnlistenFn } from '@tauri-apps/api/event'

/** Which of VoltGet's two add flows a link belongs to. */
export type ClipboardKind = 'direct' | 'magnet'

export interface ClipboardLink {
  url: string
  kind: ClipboardKind
}

/** What one clipboard change turned out to hold. Never empty. */
export interface ClipboardCandidate {
  links: ClipboardLink[]
}

export const EV_CLIPBOARD_CANDIDATE = 'voltget://clipboard_candidate'

/**
 * Put `text` on the clipboard as VoltGet.
 *
 * The shell is told before the write, not after: Windows posts the clipboard
 * change as the write happens, and a suppression registered afterwards would
 * lose the race with its own notification. The suppression is scoped to this
 * exact text and lasts seconds, so the user copying the same link by hand a
 * moment later is still offered it.
 */
export async function copyText(text: string): Promise<void> {
  await invoke('clipboard_self_copy', { text }).catch(() => undefined)
  await navigator.clipboard.writeText(text)
}

/**
 * The one direct link the clipboard holds right now, read by the shell on
 * this request only (W2): Add Download opened by hand starts with it, as it
 * does with a link the monitor offered. Never started; typing replaces it.
 */
export const linkNow = (): Promise<string | null> => invoke<string | null>('clipboard_link_now').catch(() => null)

export const onClipboardCandidate = (cb: (c: ClipboardCandidate) => void): Promise<UnlistenFn> =>
  listen<ClipboardCandidate>(EV_CLIPBOARD_CANDIDATE, (e) => cb(e.payload))

/** How long a copied link stays the one Add Download starts with. */
export const RECENT_LINK_MS = 120_000

let recent: { url: string; at: number } | null = null

/**
 * Remember the link the monitor just offered (GUI-119), so Add Download can
 * start with it filled in: copy a link, Ctrl+N, Enter. Only what the shell
 * already chose to offer — one direct link that passed the user's
 * exclusions — never the clipboard's text, which never leaves the shell.
 */
export function rememberCandidate(c: ClipboardCandidate, now = Date.now()): void {
  const direct = c.links.filter((l) => l.kind === 'direct')
  recent = c.links.length === 1 && direct.length === 1 ? { url: direct[0].url, at: now } : null
}

/** The link to start Add Download with, once: taken, it is not offered again. */
export function takeRecentLink(now = Date.now()): string | null {
  const r = recent
  recent = null
  return r && now - r.at <= RECENT_LINK_MS ? r.url : null
}
