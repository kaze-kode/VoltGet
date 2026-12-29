// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The notification centre: the one place every source — downloads, the
 * clipboard, archives — posts through.
 *
 * It decides where a notification goes (`surfaceFor`), draws it in the window
 * or hands it to the shell's desktop notice, and routes the action the user
 * chooses back to the source that posted it. It implements no action itself:
 * the source passes `run`, which calls the application's own commands.
 *
 * A desktop notification can be acted on for as long as it can be seen:
 * VoltGet's own notice shows one at a time, but a Windows toast stays in the
 * notification centre after the next one arrives. So the routes of the last
 * few are kept, by id, in memory only, and a click on any of them reaches
 * the source that posted it. Nothing else is stored: there is no history
 * beyond the notification centre's own, which Windows keeps and VoltGet
 * clears when it exits.
 */

import { useCallback, useEffect, useMemo, useRef } from 'react'
import { useI18n } from '../i18n'
import { usePrefs } from '../app/context'
import { thisWindowShowing } from '../tauri/native'
import { onNoticeAction, showNotice } from '../tauri/notice'
import { useToastSpec, type ToastSpec } from '../ui/Toasts'
import { RecentIds, surfaceFor, type AppNotification, type NotificationActionId, type Surface } from './model'

/** How the in-window form differs from the notification, when it does. */
export type InApp = Partial<Pick<ToastSpec, 'text' | 'detail' | 'dismissLabel' | 'kind'>>

export interface Notifier {
  /**
   * Post a notification. `run` performs the action the user picks, with the
   * application's own commands. `detail` is a third line on the desktop
   * notice (why a download failed); `inApp` adjusts the toast.
   */
  post(n: AppNotification, run: (action: NotificationActionId) => void, opts?: { detail?: string; inApp?: InApp }): Promise<Surface>
}

const TOAST_KIND = { success: 'ok', info: 'info', warn: 'warn' } as const

/** Routes kept for clickable desktop notifications: the shell keeps 32 toasts. */
export const MAX_ROUTES = 32

export function useNotifier(): Notifier {
  const { t } = useI18n()
  const { prefs } = usePrefs()
  const toastSpec = useToastSpec()
  const prefsRef = useRef(prefs)
  prefsRef.current = prefs
  const recent = useRef(new RecentIds())
  // Routes of the desktop notifications that may still be clicked.
  const routes = useRef(new Map<string, (a: NotificationActionId) => void>())

  useEffect(() => {
    let off: (() => void) | undefined
    let gone = false
    void onNoticeAction((e) => {
      const run = routes.current.get(e.id)
      if (!run) return
      routes.current.delete(e.id)
      run(e.action as NotificationActionId)
    })
      .then((u) => (gone ? u() : (off = u)))
      .catch(() => undefined)
    return () => {
      gone = true
      off?.()
    }
  }, [])

  const post = useCallback<Notifier['post']>(
    async (n, run, opts = {}) => {
      // The same event reported twice is one notification.
      if (!recent.current.fresh(n.id)) return 'none'
      const showing = await thisWindowShowing()
      const where = surfaceFor(n.category, prefsRef.current, showing)
      if (where === 'inApp') {
        toastSpec({
          key: n.category,
          text: opts.inApp?.text ?? (n.body ? `${n.title}: ${n.body}` : n.title),
          detail: opts.inApp?.detail,
          kind: opts.inApp?.kind ?? TOAST_KIND[n.severity],
          duration: 10000,
          dismissLabel: opts.inApp?.dismissLabel ?? t('common.close'),
          actions: n.actions.map((a) => ({ label: a.label, onClick: () => run(a.id) }))
        })
      } else if (where === 'desktop') {
        routes.current.delete(n.id)
        routes.current.set(n.id, run)
        // As many as the shell keeps toasts for; the oldest goes first.
        while (routes.current.size > MAX_ROUTES) routes.current.delete(routes.current.keys().next().value as string)
        const shown = await showNotice({
          id: n.id,
          title: n.title,
          body: n.body,
          detail: opts.detail,
          kind: n.severity,
          actions: n.actions.map((a) => ({ id: a.id, label: a.label }))
        }).catch(() => false)
        if (!shown) {
          // Windows asked for quiet: nothing is on screen to act on.
          routes.current.delete(n.id)
          return 'none'
        }
      }
      return where
    },
    [t, toastSpec]
  )

  return useMemo(() => ({ post }), [post])
}
