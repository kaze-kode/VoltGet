// SPDX-License-Identifier: AGPL-3.0-only
/**
 * A download's own speed limit: Unlimited or one of the status bar's presets.
 * A limit set another way that is not a preset still shows as itself, so the
 * control never misreports what the Core holds.
 */
import { useI18n } from '../i18n'
import { limitSpeed } from '../i18n/format'
import { SPEED_PRESETS } from '../model/downloads'

interface Props {
  /** Bytes per second, or null for unlimited. */
  value: number | null
  onChange: (bps: number | null) => void
  id?: string
  disabled?: boolean
  /** What "no limit of its own" is called here (default: Unlimited). */
  noneLabel?: string
}

export function SpeedLimitSelect({ value, onChange, id, disabled, noneLabel }: Props): JSX.Element {
  const { t, locale } = useI18n()
  const presets = SPEED_PRESETS as number[]
  const options = value !== null && !presets.includes(value) ? [...presets, value].sort((a, b) => a - b) : presets
  return (
    <select
      id={id}
      className={noneLabel ? 'input fit-select' : 'input narrow'}
      aria-label={id ? undefined : t('props.speedLimit')}
      value={value ?? 0}
      disabled={disabled}
      onChange={(e) => onChange(Number(e.target.value) > 0 ? Number(e.target.value) : null)}
    >
      <option value={0}>{noneLabel ?? t('speed.unlimited')}</option>
      {options.map((bps) => (
        <option key={bps} value={bps}>
          {limitSpeed(bps, locale)}
        </option>
      ))}
    </select>
  )
}
