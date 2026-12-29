// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Search and the contextual filters above the table.
 *
 * The sidebar owns status navigation, so this row does not repeat it: it
 * holds the search, the transfer type, and status chips only where they
 * narrow what the sidebar points at (`refinements`) — every status inside a
 * category, queue, tag or saved filter; Seeding when the type is Torrents.
 * Everything composes ("Video" + "Active" + "Web" + "ubuntu") and nothing
 * resets anything else. Escape in the search field clears it; a second
 * Escape returns focus to the table.
 */

import { forwardRef } from 'react'
import { Search, X } from 'lucide-react'
import { useI18n, type MessageKey } from '../i18n'
import { integer } from '../i18n/format'
import type { ProtocolFilter, StatusFilter } from '../model/downloads'
import { availableGroups, PROTOCOL_GROUP_LABEL } from '../model/transfer'

const LABEL: Record<StatusFilter, MessageKey> = {
  all: 'filter.all',
  active: 'filter.active',
  queued: 'filter.queued',
  paused: 'filter.paused',
  completed: 'filter.completed',
  seeding: 'status.seeding',
  failed: 'filter.failed'
}

export interface FilterBarProps {
  query: string
  onQuery: (q: string) => void
  status: StatusFilter
  onStatus: (s: StatusFilter) => void
  /** The status chips this scope and type call for; none shows no chips. */
  chips: readonly StatusFilter[]
  /** Where a lone chip (Seeding) returns to when it is turned off. */
  chipOff: StatusFilter
  protocol: ProtocolFilter
  onProtocol: (p: ProtocolFilter) => void
  /** Rows shown, and rows in scope before search and filters narrow them. */
  shown: number
  total: number
  onEscapeToTable: () => void
}

export const FilterBar = forwardRef<HTMLInputElement, FilterBarProps>(function FilterBar(p, ref) {
  const { t } = useI18n()
  // One chip is a switch (Seeding, on or off); several are a choice of one.
  const lone = p.chips.length === 1
  return (
    <div className="filterbar">
      <div className="search" role="search">
        <Search size={16} aria-hidden="true" />
        <input
          ref={ref}
          type="search"
          value={p.query}
          placeholder={t('filter.search')}
          aria-label={t('filter.search')}
          spellCheck={false}
          onChange={(e) => p.onQuery(e.target.value)}
          onKeyDown={(e) => {
            if (e.key === 'Escape') {
              e.preventDefault()
              if (p.query) p.onQuery('')
              else p.onEscapeToTable()
            } else if (e.key === 'ArrowDown' || e.key === 'Enter') {
              e.preventDefault()
              p.onEscapeToTable()
            }
          }}
        />
        {p.query && (
          <button className="clear" aria-label={t('filter.clear')} title={t('filter.clear')} onClick={() => p.onQuery('')}>
            <X size={16} />
          </button>
        )}
      </div>
      <select className="input narrow filter-type" aria-label={t('filter.protocol')} title={t('filter.protocol')} value={p.protocol} onChange={(e) => p.onProtocol(e.target.value as ProtocolFilter)}>
        <option value="all">{t('filter.protocol.all')}</option>
        {availableGroups().map((g) => (
          <option key={g} value={g}>
            {t(PROTOCOL_GROUP_LABEL[g])}
          </option>
        ))}
      </select>
      {p.chips.length > 0 && (
        <div
          className="quick"
          role={lone ? 'group' : 'radiogroup'}
          aria-label={t('filter.status')}
          onWheel={(e) => {
            // A mouse wheel moves chips that do not all fit sideways, in the
            // reading direction; nothing else would reveal the last ones.
            const el = e.currentTarget
            if (el.scrollWidth <= el.clientWidth || Math.abs(e.deltaX) >= Math.abs(e.deltaY)) return
            el.scrollLeft += getComputedStyle(el).direction === 'rtl' ? -e.deltaY : e.deltaY
          }}
        >
          {p.chips.map((f) =>
            lone ? (
              <button key={f} aria-pressed={p.status === f} className={'chip' + (p.status === f ? ' on' : '')} onClick={() => p.onStatus(p.status === f ? p.chipOff : f)}>
                {t(LABEL[f])}
              </button>
            ) : (
              <button key={f} role="radio" aria-checked={p.status === f} className={'chip' + (p.status === f ? ' on' : '')} onClick={() => p.onStatus(f)}>
                {t(LABEL[f])}
              </button>
            )
          )}
        </div>
      )}
    </div>
  )
})

/** "12 downloads", or "3 of 12" while a search or filter narrows the view. */
export function viewCount(shown: number, total: number, t: ReturnType<typeof useI18n>['t'], locale: string): string {
  return shown === total ? t('filter.count', { count: total }) : t('filter.countOf', { shown: integer(shown, locale), total: integer(total, locale) })
}

/**
 * The workspace's heading: what the sidebar points at, in the approved
 * design's large title, and how many downloads it holds on the right.
 */
export function WorkspaceHeader({ title, shown, total }: { title: string; shown: number; total: number }): JSX.Element {
  const { t, locale } = useI18n()
  return (
    <div className="workhead">
      <h1 className="workhead-title truncate">{title}</h1>
      <div className="filter-count workhead-count" aria-live="polite">
        {viewCount(shown, total, t, locale)}
      </div>
    </div>
  )
}
