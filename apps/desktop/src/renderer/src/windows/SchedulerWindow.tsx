// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Scheduler: rules that start, stop, pause or resume a queue at a time of
 * day — weekly, or once on a date — as a table, and what happens once every
 * download has finished. Rules belong to the Core, which runs them and
 * reports when each runs next.
 */

import { useEffect, useState } from 'react'
import { Pencil, Plus, Trash2 } from 'lucide-react'
import { useI18n, type T } from '../i18n'
import { dateOnly, dateTime } from '../i18n/format'
import { useCore } from '../app/context'
import { queueLabel } from '../model/downloads'
import { currentWindow, onWindowArgs } from '../tauri/native'
import { powerApi, type CompletionAction, type CoreScheduleRule, type ScheduleAction, type ScheduleRuleInput } from '../tauri/power'
import { requestClose, useCloseGuard } from '../ui/closeGuard'
import { useConfirm } from '../ui/ConfirmDialog'
import { Field, Frame } from './Frame'
import { Section, useRun } from './OptionsPanels'
import { DraftContext, useDraftRegistry, useOptionsDraft } from './optionsModel'
import { SpeedScheduleSection } from './TorrentOptions'
import { ICON } from '../ui/icons'

const EVERY_DAY: ScheduleRuleInput['days'] = [true, true, true, true, true, true, true]
const DAY_KEYS = ['day.mon', 'day.tue', 'day.wed', 'day.thu', 'day.fri', 'day.sat', 'day.sun'] as const

const ACTION_LABEL = {
  start_queue: 'scheduler.start',
  stop_queue: 'scheduler.stop',
  pause_queue: 'scheduler.pause',
  resume_queue: 'scheduler.resume'
} as const

/** Today's local date as `YYYY-MM-DD`, what a date input and the Core both read. */
const today = (): string => {
  const d = new Date()
  return `${d.getFullYear()}-${String(d.getMonth() + 1).padStart(2, '0')}-${String(d.getDate()).padStart(2, '0')}`
}

/** A `YYYY-MM-DD` as local midnight, for display. */
const localDate = (ymd: string): number => {
  const [y, m, d] = ymd.split('-').map(Number)
  return new Date(y, m - 1, d).getTime()
}

/** A rule being written; `from` is the rule it started as, serialised. */
interface Draft {
  id: number | null
  rule: ScheduleRuleInput
  from: string
}

const inputOf = (r: ScheduleRuleInput): ScheduleRuleInput => ({ queue: r.queue, action: r.action, days: [...r.days] as ScheduleRuleInput['days'], minute: r.minute, enabled: r.enabled, date: r.date ?? null })

export const hhmm = (minute: number): string => `${String(Math.floor(minute / 60)).padStart(2, '0')}:${String(minute % 60).padStart(2, '0')}`

export function daysLabel(days: readonly boolean[], t: T): string {
  if (days.every(Boolean)) return t('scheduler.everyDay')
  if (days.slice(0, 5).every(Boolean) && !days[5] && !days[6]) return t('scheduler.weekdays')
  if (!days.slice(0, 5).some(Boolean) && days[5] && days[6]) return t('scheduler.weekends')
  return days.map((on, i) => (on ? t(DAY_KEYS[i]) : null)).filter(Boolean).join(', ')
}

export function SchedulerWindow(): JSX.Element {
  const { t, locale } = useI18n()
  const view = useCore()
  const ask = useConfirm()
  const [busy, run] = useRun()
  const [focusQueue, setFocusQueue] = useState<number | undefined>((currentWindow().args as { focus?: number } | null)?.focus)
  const blank = (queue?: number): ScheduleRuleInput => ({ queue: typeof queue === 'number' ? queue : typeof focusQueue === 'number' ? focusQueue : view.queues[0]?.id ?? 1, action: 'start_queue', days: [...EVERY_DAY] as ScheduleRuleInput['days'], minute: 60, enabled: true })
  // A rule being written, and the rule it started as: a form opened and left
  // as it was is not a draft (GUI-012).
  const opened = (id: number | null, rule: ScheduleRuleInput): Draft => ({ id, rule, from: JSON.stringify(rule) })
  // "Schedule…" on a queue opens a new rule for that queue — also when the
  // window is already open, where the new focus used to be ignored.
  const [draft, setDraft] = useState<Draft | null>(() => (typeof focusQueue === 'number' ? opened(null, blank(focusQueue)) : null))
  useEffect(() => {
    let off: (() => void) | undefined
    void onWindowArgs((a) => {
      const f = (a as { focus?: number } | null)?.focus
      if (typeof f !== 'number') return
      setFocusQueue(f)
      setDraft((d) => d ?? opened(null, blank(f)))
    }).then((u) => (off = u))
    return () => off?.()
  }, []) // eslint-disable-line react-hooks/exhaustive-deps
  // Escape, the title bar's × and Close ask before a draft here is lost: the
  // rule being written, or a form below it (GUI-012).
  const [drafts, formDirty] = useDraftRegistry()
  useCloseGuard(formDirty || (!!draft && JSON.stringify(draft.rule) !== draft.from))
  const save = async (): Promise<void> => {
    if (!draft) return
    const ok = await run(() => (draft.id === null ? powerApi.addScheduleRule(draft.rule) : powerApi.updateScheduleRule(draft.id, draft.rule)))
    if (ok) setDraft(null)
  }
  const edit = (r: CoreScheduleRule): void => setDraft(opened(r.id, inputOf(r)))
  const ready = draft ? (draft.rule.date ? /^\d{4}-\d{2}-\d{2}$/.test(draft.rule.date) : draft.rule.days.some(Boolean)) : false

  return (
    <DraftContext.Provider value={drafts}>
    <Frame
      kind="scheduler"
      className="scheduler"
      // Enter saves a schedule only as Save would (GUI-055): a ready draft,
      // nothing in flight, and not from the completion fields below, whose
      // own button is Set.
      onEnter={
        draft
          ? (target) => {
              if (target.id.startsWith('done-')) return
              if (ready && !busy) void save()
            }
          : undefined
      }
      buttons={
        <>
          {/* With no schedule yet, the empty state holds the one Add. */}
          {view.schedule.length > 0 && (
            <button className="btn" onClick={() => setDraft(opened(null, blank()))} disabled={!!draft}>
              <Plus size={ICON.inline} aria-hidden="true" /> {t('scheduler.addSchedule')}
            </button>
          )}
          <span className="spacer" />
          <button className="btn btn-primary" onClick={() => void requestClose()}>{t('common.close')}</button>
        </>
      }
    >
      {/* Two ideas, two sections: what happens at a time (a schedule), and
          what happens once everything has finished (completion). */}
      <Section title={t('scheduler.scheduleTitle')} help={t('scheduler.help') + ' ' + t('scheduler.pauseHelp')}>
      {view.schedule.length === 0 && !draft ? (
        <div className="empty-inline">
          <p className="muted">{t('scheduler.emptyTitle')}</p>
          <button className="btn btn-sm" onClick={() => setDraft(opened(null, blank()))}>
            <Plus size={ICON.inline} aria-hidden="true" /> {t('scheduler.addSchedule')}
          </button>
        </div>
      ) : (
      <div className="list-table grid-rules" role="table" aria-label={t('scheduler.scheduleTitle')}>
        <div className="lt-row lt-head" role="row">
          <span role="columnheader">{t('scheduler.enabled')}</span>
          <span role="columnheader">{t('scheduler.action')}</span>
          <span role="columnheader">{t('scheduler.queue')}</span>
          <span role="columnheader">{t('scheduler.time')}</span>
          <span role="columnheader">{t('scheduler.days')}</span>
          <span role="columnheader">{t('scheduler.next')}</span>
          <span role="columnheader" />
        </div>
        {view.schedule.map((r) => {
          const q = view.queues.find((x) => x.id === r.queue)
          return (
            <div key={r.id} className={'lt-row' + (r.enabled ? '' : ' disabled')} role="row">
              <span role="cell">
                <input
                  type="checkbox"
                  aria-label={t('scheduler.enabled')}
                  checked={r.enabled}
                  disabled={busy}
                  onChange={(e) => void run(() => powerApi.updateScheduleRule(r.id, { ...inputOf(r), enabled: e.target.checked }))}
                />
              </span>
              <span role="cell">{t(ACTION_LABEL[r.action])}</span>
              <span role="cell" className="truncate">{q ? queueLabel(q, t) : '—'}</span>
              <span role="cell" className="num" dir="ltr">{hhmm(r.minute)}</span>
              <span role="cell" className="truncate">{r.date ? t('scheduler.onceOn', { date: dateOnly(localDate(r.date), locale) }) : daysLabel(r.days, t)}</span>
              <span role="cell" className="truncate">{r.next_run_unix ? dateTime(r.next_run_unix * 1000, locale) : t('scheduler.notScheduled')}</span>
              <span role="cell" className="lt-actions">
                <button className="btn btn-sm btn-ghost icon-only" aria-label={t('common.edit')} title={t('common.edit')} onClick={() => edit(r)}>
                  <Pencil size={ICON.inline} />
                </button>
                <button
                  className="btn btn-sm btn-ghost icon-only"
                  aria-label={t('common.remove')}
                  title={t('common.remove')}
                  disabled={busy}
                  onClick={() =>
                    void ask({
                      title: t('scheduler.removeTitle'),
                      tone: 'warn',
                      buttons: [{ label: t('common.cancel'), kind: 'secondary' }, { label: t('common.remove'), kind: 'danger' }],
                      cancelIndex: 0
                    }).then((i) => (i === 1 ? run(() => powerApi.removeScheduleRule(r.id)) : undefined))
                  }
                >
                  <Trash2 size={ICON.inline} />
                </button>
              </span>
            </div>
          )
        })}
      </div>

      )}

      {draft && (
        <div className="subform" role="group" aria-label={draft.id === null ? t('scheduler.addSchedule') : t('common.edit')}>
          <div className="field-pair">
            <Field label={t('scheduler.action')} htmlFor="sr-action">
              <select id="sr-action" className="input" value={draft.rule.action} onChange={(e) => setDraft({ ...draft, rule: { ...draft.rule, action: e.target.value as ScheduleRuleInput['action'] } })}>
                {(Object.keys(ACTION_LABEL) as ScheduleAction[]).map((a) => (
                  <option key={a} value={a}>{t(ACTION_LABEL[a])}</option>
                ))}
              </select>
            </Field>
            <Field label={t('scheduler.queue')} htmlFor="sr-queue">
              <select id="sr-queue" className="input" value={draft.rule.queue} onChange={(e) => setDraft({ ...draft, rule: { ...draft.rule, queue: Number(e.target.value) } })}>
                {view.queues.map((q) => (
                  <option key={q.id} value={q.id}>{queueLabel(q, t)}</option>
                ))}
              </select>
            </Field>
            <Field label={t('scheduler.time')} htmlFor="sr-time">
              <input
                id="sr-time"
                className="input narrow"
                type="time"
                dir="ltr"
                value={hhmm(draft.rule.minute)}
                onChange={(e) => {
                  const [h, m] = e.target.value.split(':').map(Number)
                  if (Number.isFinite(h) && Number.isFinite(m)) setDraft({ ...draft, rule: { ...draft.rule, minute: h * 60 + m } })
                }}
              />
            </Field>
          </div>
          <label className="check-row">
            <input type="checkbox" checked={!!draft.rule.date} onChange={(e) => setDraft({ ...draft, rule: { ...draft.rule, date: e.target.checked ? today() : null } })} />
            <span>{t('scheduler.once')}</span>
          </label>
          {draft.rule.date ? (
            <Field label={t('scheduler.date')} htmlFor="sr-date">
              <input id="sr-date" className="input narrow" type="date" dir="ltr" min={today()} value={draft.rule.date} onChange={(e) => setDraft({ ...draft, rule: { ...draft.rule, date: e.target.value || null } })} />
            </Field>
          ) : (
          <fieldset className="days">
            <legend>{t('scheduler.days')}</legend>
            {DAY_KEYS.map((k, i) => (
              <label key={k} className="day">
                <input
                  type="checkbox"
                  checked={draft.rule.days[i]}
                  onChange={() => {
                    const days = [...draft.rule.days] as ScheduleRuleInput['days']
                    days[i] = !days[i]
                    setDraft({ ...draft, rule: { ...draft.rule, days } })
                  }}
                />
                <span>{t(k)}</span>
              </label>
            ))}
          </fieldset>
          )}
          {!ready && (
            <p id="sr-why" className="field-help warn-text">
              {t('scheduler.notReady')}
            </p>
          )}
          <div className="section-actions">
            <button className="btn" onClick={() => setDraft(null)}>{t('common.cancel')}</button>
            <button className="btn btn-primary" disabled={busy || !ready} aria-describedby={ready ? undefined : 'sr-why'} onClick={() => void save()}>{t('common.save')}</button>
          </div>
        </div>
      )}
      </Section>
      <SpeedScheduleSection http />
      <CompletionSection />
    </Frame>
    </DraftContext.Provider>
  )
}


const COMPLETION_KINDS = ['none', 'exit', 'sleep', 'hibernate', 'shutdown', 'launch_program'] as const

export const completionLabel = (a: CompletionAction, t: T): string => t(`completion.action.${a.kind}`)

/**
 * What happens once every download has finished. Armed for one run: the Core
 * resets it after it happens, and never keeps it across a restart. A program
 * is a path and a list of arguments, one per line — never a command line.
 */
function CompletionSection(): JSX.Element {
  const { t } = useI18n()
  const view = useCore()
  const [busy, run] = useRun()
  const armed = view.completionAction
  const [kind, setKind] = useState<CompletionAction['kind']>(armed.kind)
  const [path, setPath] = useState(armed.kind === 'launch_program' ? armed.path : '')
  const [args, setArgs] = useState(armed.kind === 'launch_program' ? armed.args.join('\n') : '')
  useEffect(() => {
    setKind(armed.kind)
    if (armed.kind === 'launch_program') {
      setPath(armed.path)
      setArgs(armed.args.join('\n'))
    }
  }, [armed])
  // Choosing is not arming (GUI-051): arrowing through the list, or a slip of
  // the mouse, must not leave Shut down set for tonight. "Do nothing" applies
  // at once (it only ever disarms); anything that acts waits for Set.
  const choose = (k: CompletionAction['kind']): void => {
    setKind(k)
    if (k === 'none') void run(() => powerApi.setCompletionAction({ kind: 'none' }))
  }
  const arm = (): void => void run(() => powerApi.setCompletionAction({ kind } as CompletionAction))
  const unarmed = kind !== 'none' && kind !== 'launch_program' && kind !== armed.kind
  // A program typed and not Set yet is a draft (GUI-012).
  const armedProgram = armed.kind === 'launch_program' ? [armed.path, armed.args.join('\n')] : ['', '']
  useOptionsDraft(kind === 'launch_program' && (path !== armedProgram[0] || args !== armedProgram[1]))
  const setProgram = (): void =>
    void run(() =>
      powerApi.setCompletionAction({
        kind: 'launch_program',
        path: path.trim(),
        args: args.split('\n').map((a) => a.trim()).filter(Boolean)
      })
    )
  return (
    <Section title={t('completion.title')} help={t('completion.help')}>
      <Field label={t('completion.then')} htmlFor="done-action">
        <select id="done-action" className="input" value={kind} disabled={busy} onChange={(e) => choose(e.target.value as CompletionAction['kind'])}>
          {COMPLETION_KINDS.map((k) => (
            <option key={k} value={k}>{t(`completion.action.${k}`)}</option>
          ))}
        </select>
      </Field>
      {unarmed && (
        <>
          <p id="done-unset" className="opt-help">{t('completion.setHint')}</p>
          <div className="section-actions">
            <button id="done-set" className="btn btn-primary" disabled={busy} aria-describedby="done-unset" onClick={arm}>{t('completion.set')}</button>
          </div>
        </>
      )}
      {kind === 'launch_program' && (
        <>
          <Field label={t('completion.program')} htmlFor="done-program">
            <input id="done-program" className="input" dir="ltr" spellCheck={false} placeholder="C:\Program Files\…\program.exe" value={path} onChange={(e) => setPath(e.target.value)} />
          </Field>
          <p className="opt-help">{t('completion.programHelp')}</p>
          <Field label={t('completion.args')} htmlFor="done-args">
            <textarea id="done-args" className="input" dir="ltr" rows={3} spellCheck={false} value={args} onChange={(e) => setArgs(e.target.value)} />
          </Field>
          <div className="section-actions">
            <button className="btn btn-primary" disabled={busy || !path.trim()} onClick={setProgram}>{t('completion.set')}</button>
          </div>
        </>
      )}
    </Section>
  )
}
