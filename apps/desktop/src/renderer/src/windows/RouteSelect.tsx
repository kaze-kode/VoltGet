// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The route chooser: which way a download reaches its source.
 *
 * One control, in the one place each window already has for choices like
 * this, and absent entirely when there is no account to choose. A mode
 * selector the size of the window would be a bigger change than the feature.
 */
import { useI18n } from '../i18n'
import { useCore } from '../app/context'
import type { DownloadRoute } from '../tauri/contract'
import { Field } from './Frame'

/**
 * Auto, Direct or the debrid account — shown only when an account is
 * connected and turned on, because otherwise there is nothing to choose
 * between. `null` means Auto, which is also what the Core assumes.
 */
export function RouteSelect({ id, value, onChange }: { id: string; value: DownloadRoute | null; onChange: (r: DownloadRoute | null) => void }): JSX.Element | null {
  const { t } = useI18n()
  const view = useCore()
  const debrid = view.settings.debrid
  if (!debrid?.connected || !debrid.enabled) return null
  return (
    <Field label={t('route.label')} help={t('route.help')} htmlFor={id}>
      <select id={id} className="input" value={value ?? 'auto'} onChange={(e) => onChange(e.target.value === 'auto' ? null : (e.target.value as DownloadRoute))}>
        <option value="auto">{t('route.auto')}</option>
        <option value="native">{t('route.native')}</option>
        <option value="debrid">{t('options.debrid.realDebrid')}</option>
      </select>
    </Field>
  )
}
