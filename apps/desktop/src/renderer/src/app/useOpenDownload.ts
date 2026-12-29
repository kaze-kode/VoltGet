// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Open a finished download, the way every Open in VoltGet does it.
 *
 * The shell decides whether the malware scan allows it (see
 * `native.rs::open_download`); this turns its answer into what the user
 * sees. While the scan runs: a line saying so. For a threat: a line saying
 * VoltGet will not open it, and Windows Security to see why — never an
 * "open anyway". With no verdict (the scan failed, was interrupted, or the
 * file changed since): the user decides, in a dialog that says what is
 * known.
 */

import { useCallback, useEffect } from 'react'
import { commandError } from './errors'
import { useI18n } from '../i18n'
import { safeName } from '../notify/model'
import { openDownload, showMainWindow } from '../tauri/native'
import { scanApi } from '../tauri/scan'
import { useConfirm } from '../ui/ConfirmDialog'
import { useToast } from '../ui/Toasts'
import { watchShell, windowHidden } from '../ui/usePoll'

const kindOf = (e: unknown): string | undefined => (e && typeof e === 'object' && 'kind' in e ? String((e as { kind: unknown }).kind) : undefined)

/** Opens `id`; `true` if it was opened. Other failures are thrown on. */
export function useOpenDownload(): (id: number, name?: string) => Promise<boolean> {
  const { t } = useI18n()
  const toast = useToast()
  const ask = useConfirm()
  // Hidden to the tray, the page still says it is visible (WebView2 is not
  // told): the shell's word is what says the main window is off screen.
  useEffect(() => watchShell(), [])
  return useCallback(
    async (id: number, name?: string): Promise<boolean> => {
      try {
        await openDownload(id)
        return true
      } catch (e) {
        // What the scan says is said where it can be seen: Open from a
        // desktop notice runs here with the main window in the tray (GUI-052).
        const k = kindOf(e)
        if ((k === 'scan_pending' || k === 'threat_detected' || k === 'scan_decision') && windowHidden()) await showMainWindow().catch(() => undefined)
        switch (k) {
          case 'scan_pending':
            toast(t('scan.stillScanning'), 'info')
            return false
          case 'threat_detected':
            toast(t('scan.threatNoOpen'), 'warn', {
              label: t('scan.openSecurity'),
              // Windows Security that cannot open is said, not swallowed (GUI-039).
              onClick: () =>
                void scanApi.openWindowsSecurity().catch((err) => {
                  const { text, detail } = commandError(err, t)
                  toast(text, 'warn', undefined, detail)
                })
            })
            return false
          case 'scan_decision': {
            const choice = await ask({
              title: t('scan.decideTitle'),
              body: t('scan.decideBody'),
              detail: name ? safeName(name) : undefined,
              tone: 'warn',
              buttons: [
                { label: t('common.cancel'), kind: 'secondary' },
                { label: t('scan.scanAgain'), kind: 'secondary' },
                { label: t('scan.openAnyway'), kind: 'danger' }
              ],
              cancelIndex: 0
            })
            if (choice === 1) {
              await scanApi.rescan(id)
              return false
            }
            if (choice !== 2) return false
            await openDownload(id, true)
            return true
          }
          default:
            throw e
        }
      }
    },
    [ask, t, toast]
  )
}
