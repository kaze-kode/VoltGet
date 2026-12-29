// SPDX-License-Identifier: AGPL-3.0-only
/**
 * What the sidebar points at, above the table, with its own actions.
 *
 * A queue shows its state (running or stopped), how many of its downloads
 * run at once, its speed limit and its next scheduled start or stop — all
 * the Core's values — with Start/Stop, Schedule and Queue Manager. A
 * category shows where it saves, with Open Folder and Edit. "All downloads"
 * needs no bar. Nothing here is state of its own: every value is read from
 * the Core's snapshot, and every button is a Core command or a window.
 */

import { CalendarClock, FolderOpen, Layers, Pencil, Play, Square } from 'lucide-react'
import { Glyph, ICON } from '../ui/icons'
import { useI18n } from '../i18n'
import { dateTime, speed } from '../i18n/format'
import { categoryLabel, queueLabel, type Scope } from '../model/downloads'
import type { CoreCategory, CoreQueue, CoreScheduleRule } from '../tauri/power'


/** What the next rule will do to this queue, and when. */
const SCOPE_WHEN = { start_queue: 'scope.startsAt', stop_queue: 'scope.stopsAt', pause_queue: 'scope.pausesAt', resume_queue: 'scope.resumesAt' } as const

export interface ScopeBarProps {
  scope: Scope
  queues: readonly CoreQueue[]
  categories: readonly CoreCategory[]
  schedule: readonly CoreScheduleRule[]
  categoryFolders: boolean
  onStartQueue: (id: number) => void
  onStopQueue: (id: number) => void
  onSchedule: (id: number) => void
  onQueueManager: (id: number) => void
  onOpenCategory: (id: string) => void
  onEditCategory: () => void
}

/** The queue's next enabled rule, if any. */
export function nextRule(schedule: readonly CoreScheduleRule[], queue: number): CoreScheduleRule | null {
  let next: CoreScheduleRule | null = null
  for (const r of schedule) if (r.queue === queue && r.enabled && r.next_run_unix !== null && (!next || r.next_run_unix < next.next_run_unix!)) next = r
  return next
}

export function ScopeBar(p: ScopeBarProps): JSX.Element | null {
  const { t, locale } = useI18n()
  const s = p.scope
  if (s.kind === 'queue') {
    const q = p.queues.find((x) => x.id === s.id)
    if (!q) return null
    const rule = nextRule(p.schedule, q.id)
    const when = rule ? dateTime(rule.next_run_unix! * 1000, locale) : ''
    return (
      <div className="scopebar" role="region" aria-label={queueLabel(q, t)}>
        <Layers size={16} aria-hidden="true" />
        <strong className="scope-name">{queueLabel(q, t)}</strong>
        <span className={'scope-chip ' + (q.running ? 'on' : 'off')}>{q.running ? t('queue.running') : t('queue.stopped')}</span>
        <span className="muted">{t('scope.atATime', { count: q.max_active })}</span>
        <span className="muted">{q.limit_bps ? t('statusbar.speedLimited', { limit: speed(q.limit_bps, locale) }) : t('statusbar.speedUnlimited')}</span>
        <span className="muted" title={when || undefined}>
          <CalendarClock size={16} aria-hidden="true" /> {rule ? t(SCOPE_WHEN[rule.action], { when }) : t('scope.notScheduled')}
        </span>
        <span className="spacer" />
        {q.running ? (
          <button className="btn btn-sm" onClick={() => p.onStopQueue(q.id)}>
            <Glyph icon={Square} size={ICON.inline} /> {t('queue.stop')}
          </button>
        ) : (
          <button className="btn btn-sm" onClick={() => p.onStartQueue(q.id)}>
            <Glyph icon={Play} size={ICON.inline} /> {t('queue.start')}
          </button>
        )}
        <button className="btn btn-sm btn-ghost" onClick={() => p.onSchedule(q.id)}>{t('queue.schedule')}</button>
        <button className="btn btn-sm btn-ghost" onClick={() => p.onQueueManager(q.id)}>{t('queue.properties')}</button>
      </div>
    )
  }
  if (s.kind === 'category') {
    const c = p.categories.find((x) => x.id === s.id)
    if (!c) return null
    const folder = p.categoryFolders ? c.folder ?? c.default_folder ?? null : null
    return (
      <div className="scopebar" role="region" aria-label={categoryLabel(c, t)}>
        <strong className="scope-name">{categoryLabel(c, t)}</strong>
        {folder && (
          <span className="muted">
            {t('scope.savesTo')} <bdi dir="ltr">{folder}</bdi>
          </span>
        )}
        <span className="spacer" />
        <button className="btn btn-sm" onClick={() => p.onOpenCategory(c.id)}>
          <FolderOpen size={16} aria-hidden="true" /> {t('category.openFolder')}
        </button>
        <button className="btn btn-sm btn-ghost" onClick={p.onEditCategory}>
          <Pencil size={16} aria-hidden="true" /> {t('category.edit')}
        </button>
      </div>
    )
  }
  return null
}
