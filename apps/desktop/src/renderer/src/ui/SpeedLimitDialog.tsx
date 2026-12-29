// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Custom speed limit: a number and a unit, checked as it is typed.
 *
 *   ┌ Custom speed limit ─────────────────┐
 *   │ Limit  [ 7,5      ] [ MB/s ▾ ]       │
 *   │ Between 1 KB/s and 10 GB/s.          │
 *   │                  [Cancel] [Apply]    │
 *   └──────────────────────────────────────┘
 *
 * Apply is enabled only for a valid value; Enter applies it and Escape
 * leaves the limit as it was. The number accepts the locale's decimal
 * separator and digits (see `model/speedLimit`).
 */
import { useId, useRef, useState } from 'react'
import { Gauge } from 'lucide-react'
import { useI18n } from '../i18n'
import { limitSpeed } from '../i18n/format'
import { MAX_LIMIT, MIN_LIMIT, parseLimit, splitLimit, type LimitUnit } from '../model/speedLimit'
import { useFocusTrap } from './focusTrap'

interface Props {
  /** What the limit applies to, as the dialog's title says it. */
  title: string
  /** The limit it holds now, to start from. */
  value: number | null
  onApply: (bps: number) => void
  onClose: () => void
}

export function SpeedLimitDialog({ title, value, onApply, onClose }: Props): JSX.Element {
  const { t, locale } = useI18n()
  const start = splitLimit(value, locale)
  const [text, setText] = useState(start.text)
  const [unit, setUnit] = useState<LimitUnit>(start.unit)
  const [touched, setTouched] = useState(false)
  const box = useRef<HTMLDivElement>(null)
  const input = useRef<HTMLInputElement>(null)
  useFocusTrap(box, input)
  const titleId = useId()
  const hintId = useId()
  const inputId = useId()
  const parsed = parseLimit(text, unit, locale)
  const range = t('speed.customRange', { min: limitSpeed(MIN_LIMIT, locale), max: limitSpeed(MAX_LIMIT, locale) })
  // Said only once something has been typed: an empty box is not an error.
  const problem = !parsed.ok && touched ? (parsed.reason === 'range' ? range : parsed.reason === 'number' ? t('speed.customNotNumber') : t('speed.customEmpty')) : null
  const apply = (): void => {
    if (!parsed.ok) {
      setTouched(true)
      input.current?.focus()
      return
    }
    onApply(parsed.bps)
    onClose()
  }
  return (
    <div className="backdrop" onMouseDown={onClose}>
      <div
        ref={box}
        className="dialog speed-dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        onMouseDown={(e) => e.stopPropagation()}
        onKeyDown={(e) => {
          if (e.key === 'Escape') {
            e.stopPropagation()
            onClose()
          }
        }}
      >
        <div className="c-head">
          <span className="c-icon" aria-hidden="true"><Gauge size={18} /></span>
          <h2 id={titleId}>{title}</h2>
        </div>
        <form
          onSubmit={(e) => {
            e.preventDefault()
            apply()
          }}
        >
          <label className="speed-field" htmlFor={inputId}>
            <span>{t('speed.customLabel')}</span>
          </label>
          <div className="input-row">
            <input
              ref={input}
              id={inputId}
              className="input narrow num"
              inputMode="decimal"
              dir="ltr"
              autoComplete="off"
              spellCheck={false}
              value={text}
              aria-invalid={problem ? true : undefined}
              aria-describedby={hintId}
              onChange={(e) => {
                setText(e.target.value)
                setTouched(true)
              }}
            />
            <select className="input" aria-label={t('speed.customUnit')} value={unit} onChange={(e) => setUnit(e.target.value as LimitUnit)}>
              <option value="KB">KB/s</option>
              <option value="MB">MB/s</option>
            </select>
          </div>
          <p id={hintId} className={'small ' + (problem ? 'field-error' : 'muted')} role={problem ? 'alert' : undefined}>
            {problem ?? range}
          </p>
          <div className="dialog-buttons">
            <span className="spacer" />
            <button type="button" className="btn btn-secondary" onClick={onClose}>
              {t('common.cancel')}
            </button>
            <button type="submit" className="btn btn-primary" disabled={!parsed.ok}>
              {t('common.apply')}
            </button>
          </div>
        </form>
      </div>
    </div>
  )
}
