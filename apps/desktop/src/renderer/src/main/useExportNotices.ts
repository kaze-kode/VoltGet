// SPDX-License-Identifier: AGPL-3.0-only
/**
 * How each Cloud export ended (GUI-099), said the way a download's end is:
 * through the notification centre, in the window when VoltGet is in front,
 * otherwise on the desktop, under the user's "completed" and "failed"
 * switches. Sent, or why not, with what to do: Retry (a failure that may
 * pass, a full account once room is made), Sign in again (the service asked
 * for it). Not for a retry still to come, a shutdown or the user's own
 * cancel: the Core sends none for those. Never claims an export it did not
 * verify: only `completed` says "sent".
 */

import { useEffect } from 'react'
import { listen } from '@tauri-apps/api/event'
import { useI18n } from '../i18n'
import { useStore } from '../app/context'
import { openTool } from '../app/windows'
import { cloudApi, type ExportEnded } from '../tauri/cloud'
import { exportErrorKey } from '../model/cloud'
import { safeName, type NotificationAction } from '../notify/model'
import type { Notifier } from '../notify/useNotifier'

export const EV_EXPORT_ENDED = 'voltget://export_ended'

export function useExportNotices(notifier: Notifier): void {
  const { t } = useI18n()
  const store = useStore()
  useEffect(() => {
    let off: (() => void) | undefined
    let gone = false
    void listen<ExportEnded>(EV_EXPORT_ENDED, (e) => {
      const x = e.payload
      if (!x || typeof x.id !== 'number') return
      const file = safeName(x.remote_name || store?.getSnapshot().byId.get(x.id)?.name || '')
      const destination = safeName(x.label)
      const id = `export:${x.id}:${x.seq}:${x.state}`
      if (x.state === 'completed') {
        void notifier.post(
          {
            id,
            category: 'completed',
            severity: 'success',
            title: t(x.local_removed ? 'cloud.ended.completedRemoved' : 'cloud.ended.completed', { file, destination }),
            body: '',
            actions: []
          },
          () => undefined
        )
        return
      }
      const signIn = x.state === 'auth_required'
      // A place that was removed cannot be tried again (P5-UI-CONTRACT).
      const retry = !signIn && x.error?.code !== 'destination_removed'
      const actions: NotificationAction[] = [
        ...(retry ? [{ id: 'retry' as const, label: t('common.retry') }] : []),
        ...(signIn ? [{ id: 'show' as const, label: t('cloud.reconnect') }] : [])
      ]
      const title = signIn
        ? t('cloud.ended.signIn', { destination })
        : x.state === 'quota_exceeded'
          ? t('cloud.ended.full', { destination })
          : t('cloud.ended.failed', { file, destination })
      void notifier.post(
        { id, category: 'failed', severity: 'warn', title, body: x.error ? t(exportErrorKey(x.error.code)) : '', actions },
        (a) => {
          if (a === 'retry') void cloudApi.retryExport(x.id, x.seq).catch(() => undefined)
          if (a === 'show') void openTool('options', t, { args: { focus: 'cloud' } }).catch(() => undefined)
        }
      )
    })
      .then((u) => (gone ? u() : (off = u)))
      .catch(() => undefined)
    return () => {
      gone = true
      off?.()
    }
  }, [notifier, store, t])
}
