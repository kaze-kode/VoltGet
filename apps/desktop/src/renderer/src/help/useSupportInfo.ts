// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Copy Support Information, as one action for the Help menu and the Guide:
 * gather the facts (`support.ts` decides what may be in them), copy them,
 * and say so.
 */

import { useCallback } from 'react'
import { getVersion } from '@tauri-apps/api/app'
import { useI18n } from '../i18n'
import { useCore, usePrefs } from '../app/context'
import { copyText } from '../tauri/clipboard'
import { EXPECTED_CONTRACT_VERSION } from '../tauri/contract'
import { browserApi } from '../tauri/browser'
import { platform } from '../tauri/platform'
import { quotaApi } from '../tauri/quota'
import { summarizeBrowsers } from '../main/StatusBar'
import { useToast } from '../ui/Toasts'
import { supportText, systemFacts } from './support'

export function useSupportInfo(): () => Promise<void> {
  const { t, locale } = useI18n()
  const view = useCore()
  const { prefs } = usePrefs()
  const toast = useToast()
  return useCallback(async () => {
    const [version, system, status, clients, pending, quotas, failures] = await Promise.all([
      getVersion().catch(() => ''),
      systemFacts(),
      browserApi.status().catch(() => []),
      browserApi.clients().catch(() => []),
      browserApi.pendingPairings().catch(() => []),
      quotaApi.list().catch(() => []),
      platform.journal({ kinds: ['failed'], limit: 10 }).catch(() => [])
    ])
    const b = summarizeBrowsers(status, clients, pending.length)
    const browsers = b.total ? `${b.connected}/${b.total} connected (${b.rows.map((r) => `${r.browser} ${r.state}`).join(', ')})` : 'no supported browser found'
    const text = supportText({
      version,
      channel: import.meta.env.DEV ? 'development' : 'release',
      system,
      language: locale,
      detailLevel: prefs.detailLevel,
      contract: EXPECTED_CONTRACT_VERSION,
      downloads: view.downloads,
      browsers,
      proxy: !!view.settings.proxy,
      quotas: quotas.length,
      recentErrors: failures.map((f) => f.code ?? '').filter(Boolean)
    })
    try {
      await copyText(text)
      toast(t('help.support.copied'), 'ok')
    } catch {
      toast(t('help.support.failed'), 'warn')
    }
  }, [t, locale, view.downloads, view.settings.proxy, prefs.detailLevel, toast])
}
