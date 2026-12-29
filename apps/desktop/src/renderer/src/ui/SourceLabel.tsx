// SPDX-License-Identifier: AGPL-3.0-only
/**
 * A download's source, as one line: who serves it, then how it is doing.
 *
 *   MediaFire · ⛨ Source verified
 *
 * The name is primary; the health follows, quieter, with its icon and a
 * restrained tone (success green only for Verified). Everything comes from
 * the Core's presentation (`model/source`); nothing is read from the URL.
 */

import { forwardRef } from 'react'
import { useI18n } from '../i18n'
import { healthShort, healthText, sourceName, sourceText, SOURCE_HEALTH } from '../model/source'
import type { CoreSourcePresentation } from '../tauri/contract'
import { Glyph, ICON } from './icons'

/**
 * `short`: a shorter word for the health, shown instead of it only while the
 * line carries `use-short` (set by whoever measures the slot); the full word
 * stays for screen readers, and the tooltip is always the whole line.
 *
 * `scoped`: the line sits under a heading that already says Source (the
 * table's column), so the health reads in its short form there ("Direct
 * HTTP · Verified"); screen readers and the tooltip still get the whole
 * health ("Direct HTTP · Source verified"). Anywhere else the
 * health says what was verified — the source, never the file's contents.
 */
export const SourceLabel = forwardRef<HTMLSpanElement, { source: CoreSourcePresentation; className?: string; short?: string; scoped?: boolean }>(function SourceLabel({ source, className, short, scoped }, ref) {
  const { t } = useI18n()
  const def = SOURCE_HEALTH[source.health]
  const full = healthText(source, t)
  const health = scoped ? healthShort(source, t) : full
  const status = health ? (
    <span className={`src-health tone-${def.tone}${def.busy ? ' busy' : ''}`}>
      {def.icon && <Glyph icon={def.icon} className="src-icon" size={ICON.inline} />}
      {short && short !== health ? (
        <span className="truncate">
          <span className="src-h-full">{health}</span>
          <span className="src-h-short" aria-hidden="true">
            {short}
          </span>
        </span>
      ) : (
        <span className="truncate">
          {scoped && full !== health ? (
            <>
              <span aria-hidden="true">{health}</span>
              <span className="sr-only">{full}</span>
            </>
          ) : (
            health
          )}
        </span>
      )}
    </span>
  ) : null
  return (
    <span ref={ref} className={'src' + (className ? ' ' + className : '')} title={sourceText(source, t)}>
      {def.alone && status ? (
        status
      ) : (
        <>
          <bdi className="src-name truncate">{sourceName(source, t)}</bdi>
          {status && (
            <>
              <span className="src-sep" aria-hidden="true">·</span>
              {status}
            </>
          )}
        </>
      )}
    </span>
  )
})
