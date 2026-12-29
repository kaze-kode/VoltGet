// SPDX-License-Identifier: AGPL-3.0-only
/**
 * "Check for updates", with its answer on the same line. The same control
 * in Options and in About: one command, one status, one wording.
 *
 * The answer is honest about what happened. Being offline is "Unable to
 * check", never "up to date"; a build with no update source says so and
 * offers no button that could only fail.
 */

import { useI18n } from '../i18n'
import { ltr } from '../i18n/format'
import { productVersion } from '../app/version'
import { useUpdateStatus } from '../app/useUpdate'
import { faultText, updateLine } from '../model/updateView'
import { showMainWindow } from '../tauri/native'
import { openUpdateDialog, updateApi } from '../tauri/update'

export function UpdateCheck(): JSX.Element {
  const { t } = useI18n()
  const s = useUpdateStatus()
  const line = updateLine(s)
  const busy = !s || ['checking', 'downloading', 'verifying', 'installing'].includes(s.state)
  const view = (): void => {
    void showMainWindow()
      .then(() => openUpdateDialog())
      .catch(() => undefined)
  }
  return (
    <div className="update-check">
      <button className="btn" disabled={!s?.configured || busy} onClick={() => void updateApi.check().catch(() => undefined)}>
        {t('update.check')}
      </button>
      {line && (
        <span className="update-line" data-tone={line.tone} role="status">
          {t(line.key, { version: ltr(productVersion(s?.release?.version ?? '')) })}
          {s?.state === 'failed' && !s.security && s.fault && s.fault !== 'not_configured' && (
            <small>{t(faultText(s.fault))}</small>
          )}
        </span>
      )}
      {line?.view && (
        <button className="link-btn" onClick={view}>
          {t('update.view')}
        </button>
      )}
    </div>
  )
}
