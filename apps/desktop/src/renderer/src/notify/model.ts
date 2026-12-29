// SPDX-License-Identifier: AGPL-3.0-only
/**
 * What VoltGet tells the user about things that happen while they are not
 * looking — the source-neutral half of the notification system.
 *
 * Nothing here knows how a notification is drawn. A notification is an
 * event (its id), a category the user can switch off, a severity, some text
 * and the actions it offers. Where it goes — a toast in the window, a notice
 * on the desktop, or nowhere — is decided by `surfaceFor`, from the user's
 * settings and whether the window is on screen. Drawing it on the desktop is
 * the shell's business (`notice.rs`); running an action is the application's
 * own commands'. See docs/NOTIFICATIONS.md.
 */

import type { UiPrefs } from '../tauri/native'

/** The kinds of event a user can switch on or off, one setting each. */
export type NotificationCategory = 'completed' | 'failed' | 'clipboard' | 'extracted' | 'extractFailed' | 'threat' | 'scanFailed' | 'update'

export type NotificationSeverity = 'info' | 'success' | 'warn'

/** What a notification may offer. The application decides what each does. */
export type NotificationActionId = 'open' | 'openFolder' | 'download' | 'retry' | 'show' | 'security' | 'view' | 'install' | 'later'

export interface NotificationAction {
  id: NotificationActionId
  label: string
}

export interface AppNotification {
  /**
   * The event, not the notice: `done:12`, `fail:12`, `clip:3`. Posting
   * the same id twice in quick succession is one notification.
   */
  id: string
  category: NotificationCategory
  severity: NotificationSeverity
  title: string
  body: string
  actions: NotificationAction[]
}

/** The preference that switches each category, all on unless turned off. */
export const CATEGORY_PREF = {
  completed: 'notifyOnDone',
  failed: 'notifyOnFail',
  clipboard: 'notifyOnClipboard',
  extracted: 'notifyOnExtract',
  extractFailed: 'notifyOnExtractFail',
  threat: 'notifyOnThreat',
  scanFailed: 'notifyOnScanFail',
  update: 'notifyOnUpdate'
} as const satisfies Record<NotificationCategory, keyof UiPrefs>

export type Surface = 'inApp' | 'desktop' | 'none'

/**
 * Where a notification goes.
 *
 * * The window in front (shown, not minimised, focused): in the window, if
 *   the user wants to hear about this kind of event. The user is looking at
 *   VoltGet; the desktop does not need to say it again.
 * * Otherwise — hidden, minimised, or open behind another application: on
 *   the desktop, if desktop notifications are on and so is this kind;
 *   otherwise nowhere.
 *
 * Never both. One exception: the clipboard offer in the window *is* the
 * Clipboard Monitor, switched by its own setting, so its category only
 * governs the desktop ("a link copied while VoltGet is hidden").
 */
export function surfaceFor(
  category: NotificationCategory,
  prefs: Pick<UiPrefs, 'notifications' | 'quietHours' | 'quietFrom' | 'quietTo' | (typeof CATEGORY_PREF)[NotificationCategory]>,
  showing: boolean,
  now: Date = new Date()
): Surface {
  const wanted = prefs[CATEGORY_PREF[category]]
  // A copied link is the window's own business, and a threat is always
  // worth a line while the user is looking.
  if (showing) return wanted || category === 'clipboard' || category === 'threat' ? 'inApp' : 'none'
  // Quiet hours hold back the desktop only: whatever happened is in the list
  // when the user looks, as it always is.
  if (prefs.quietHours && inQuietHours(prefs.quietFrom, prefs.quietTo, now)) return 'none'
  return wanted && prefs.notifications ? 'desktop' : 'none'
}

/**
 * Whether `now` falls in quiet hours, `from` inclusive to `to` exclusive, in
 * minutes after local midnight. A span whose end is before its start runs
 * through midnight (22:00 to 07:00). Equal ends are an empty span, not a
 * whole day: silencing everything for ever is the master switch's job.
 */
export function inQuietHours(from: number, to: number, now: Date): boolean {
  const m = now.getHours() * 60 + now.getMinutes()
  if (from === to) return false
  return from < to ? m >= from && m < to : m >= from || m < to
}

/**
 * Bidirectional formatting and control characters. A name carrying U+202E
 * can make `cod.exe` read as `exe.doc`; a notice shows the name as it is.
 * The shell strips them again on its side.
 */
// eslint-disable-next-line no-control-regex
const UNSAFE = /[\u0000-\u001f\u007f-\u009f\u061c\u200e\u200f\u202a-\u202e\u2066-\u2069]/g

/** The longest file name a notice shows before shortening it. */
const MAX_NAME = 80

/** A name as a notification may show it: plain, and not too long. */
export function safeName(name: string): string {
  const plain = name.replace(UNSAFE, '').trim()
  if (plain.length <= MAX_NAME) return plain
  // Keep the extension: it is what tells `report.pdf` from `report.exe`.
  const dot = plain.lastIndexOf('.')
  const ext = dot > 0 && plain.length - dot <= 10 ? plain.slice(dot) : ''
  return plain.slice(0, MAX_NAME - ext.length - 1) + '…' + ext
}

/**
 * Collects events of one kind that arrive together, and hands them over as
 * one batch once they stop arriving. Fifty downloads finishing in the same
 * second are one notification, not fifty.
 */
export class Coalescer<T> {
  private batch: T[] = []
  private timer: ReturnType<typeof setTimeout> | undefined

  constructor(
    private readonly flush: (batch: T[]) => void,
    private readonly quietMs = 600
  ) {}

  add(item: T): void {
    this.batch.push(item)
    clearTimeout(this.timer)
    this.timer = setTimeout(() => {
      const batch = this.batch
      this.batch = []
      this.flush(batch)
    }, this.quietMs)
  }

  dispose(): void {
    clearTimeout(this.timer)
    this.batch = []
  }
}

/**
 * Ids seen recently, so one event reported twice is one notification — and
 * forgotten after a while, so the next real event of the same kind is not
 * suppressed.
 */
export class RecentIds {
  private seen = new Map<string, number>()

  constructor(private readonly ttlMs = 3000) {}

  /** True the first time an id is seen within the window. */
  fresh(id: string, now = Date.now()): boolean {
    for (const [k, t] of this.seen) if (now - t >= this.ttlMs) this.seen.delete(k)
    if (this.seen.has(id)) return false
    this.seen.set(id, now)
    return true
  }
}
