// SPDX-License-Identifier: AGPL-3.0-only
/**
 * "You copied a download link" — an offer, and never more than an offer.
 *
 * The rule this follows is that copying is not asking. Text reaches the
 * clipboard for a hundred reasons a download manager has no business acting
 * on, so a recognised link produces one small notice in VoltGet's own window
 * and nothing else: no focus taken, no window in front of whatever the user
 * is actually doing, no download created. Ignoring it is a complete answer —
 * it expires — and so is dismissing it. Only the button starts anything, and
 * what it starts is the ordinary Add window, pre-filled, exactly as if the
 * URL had been typed there.
 *
 * Routing follows the link, not a guess: one `http(s)` link opens Add
 * Download, one magnet opens Add Torrent, and several open Batch Download
 * with all of them listed. Several links are never silently reduced to the
 * first one.
 *
 * Only the main window uses this. The shell emits the candidate to every
 * webview, so a hook in a tool window would put the same notice on screen
 * twice.
 */

import { useEffect } from 'react'
import { useI18n } from '../i18n'
import { ltr } from '../i18n/format'
import { openTool } from '../app/windows'
import { commandError } from '../app/errors'
import { useToast } from '../ui/Toasts'
import { onClipboardCandidate, rememberCandidate, takeRecentLink, type ClipboardCandidate, type ClipboardLink } from '../tauri/clipboard'
import { safeName } from '../notify/model'
import type { Notifier } from '../notify/useNotifier'

/** How long a link's label may be before its middle is dropped. */
const LABEL_MAX = 44

/**
 * Bidirectional overrides, zero-width characters and controls. A label is
 * read by a person deciding whether to download something, so it must not be
 * able to read as one thing while the URL says another.
 */
const DECEPTIVE = /[\u0000-\u001f\u007f\u200b-\u200f\u202a-\u202e\u2060-\u2069\ufeff]/

/** Drop the middle, which is where a long name repeats itself. */
export function shorten(s: string, max = LABEL_MAX): string {
  if (s.length <= max) return s
  const head = Math.ceil((max - 1) * 0.6)
  return `${s.slice(0, head)}\u2026${s.slice(s.length - (max - 1 - head))}`
}

/**
 * Percent-decoded for reading, unless decoding would reveal something the
 * scan refused in its raw form: `%E2%80%AE` is a perfectly ordinary-looking
 * token that decodes to a right-to-left override.
 */
function decode(s: string): string {
  try {
    const d = decodeURIComponent(s.replace(/\+/g, ' '))
    return DECEPTIVE.test(d) ? s : d
  } catch {
    return s
  }
}

/** What to call a link in one line: its file name, or failing that its host. */
export function linkLabel(link: ClipboardLink): string {
  if (link.kind === 'magnet') {
    const dn = /[?&]dn=([^&]*)/i.exec(link.url)?.[1]
    return shorten(dn ? decode(dn) : link.url)
  }
  try {
    const u = new URL(link.url)
    const last = u.pathname.split('/').filter(Boolean).pop()
    return shorten(last ? decode(last) : u.host)
  } catch {
    return shorten(link.url)
  }
}

/** The window this candidate belongs in, pre-filled with it. */
export function openFor(c: ClipboardCandidate, t: ReturnType<typeof useI18n>['t']): Promise<void> {
  if (c.links.length > 1) return openTool('batch', t, { args: { text: c.links.map((l) => l.url).join('\n') } })
  const [one] = c.links
  // Taken here, so Ctrl+N later does not offer the same link a second time.
  takeRecentLink()
  return one.kind === 'magnet' ? openTool('torrent', t, { args: { magnet: one.url } }) : openTool('add', t, { args: { url: one.url } })
}

/**
 * What a notification may call a link: its file name, never the link. A
 * magnet without a name is just "Magnet link copied" — its trackers can carry
 * a private passkey, and a notice can be read on the lock screen.
 */
export function noticeLabel(link: ClipboardLink): string {
  if (link.kind === 'magnet' && !/[?&]dn=/i.test(link.url)) return ''
  return safeName(linkLabel(link))
}

/**
 * Each candidate is its own event. Copying the same link again after
 * dismissing it is a new offer: whether a copy is a repeat is the monitor's
 * decision (it drops the same text copied again within seconds), and a
 * candidate that reaches here has already passed it.
 */
let candidates = 0
const candidateId = (): string => `clip:${++candidates}`

/**
 * Offer copied links through the notification centre: a toast in the window
 * when it is on screen, a desktop notice when it is not — never both.
 *
 * The toast is the Clipboard Monitor itself and follows only its own switch;
 * the desktop notice is also a notification the user can turn off (Options ›
 * Notifications). Either way the only thing the offer can do is open the Add
 * window the link belongs in.
 */
export function useClipboardPrompt(notifier: Notifier): void {
  const { t } = useI18n()
  const toast = useToast()

  useEffect(() => {
    let off: (() => void) | undefined
    let gone = false
    void onClipboardCandidate((c) => {
      if (!c?.links?.length) return
      rememberCandidate(c)
      const [one] = c.links
      const many = c.links.length > 1
      void notifier.post(
        {
          id: candidateId(),
          category: 'clipboard',
          severity: 'info',
          title: many
            ? t('clipboard.toast.many', { count: c.links.length })
            : t(one.kind === 'magnet' ? 'clipboard.notice.magnet' : 'clipboard.notice.link'),
          // The file name, not the link: a notice can be read over a shoulder
          // or on a lock screen, and the name is what identifies it anyway.
          body: many ? '' : noticeLabel(one),
          actions: [{ id: 'download', label: t('clipboard.download') }]
        },
        (action) => {
          // A window that could not open is said, not swallowed (GUI-039).
          if (action === 'download') void openFor(c, t).catch((e) => toast(commandError(e, t).text, 'warn', undefined, commandError(e, t).detail))
        },
        {
          inApp: {
            text: many
              ? t('clipboard.toast.many', { count: c.links.length })
              : t(one.kind === 'magnet' ? 'clipboard.toast.magnet' : 'clipboard.toast.link', { name: ltr(linkLabel(one)) }),
            // The full link, for a user who wants to check it before clicking.
            // The text it was copied from is not here and never was.
            detail: c.links.map((l) => l.url).join('\n'),
            dismissLabel: t('clipboard.dismiss')
          }
        }
      )
    })
      .then((u) => (gone ? u() : (off = u)))
      .catch(() => undefined)
    return () => {
      gone = true
      off?.()
    }
  }, [t, notifier])
}
