// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Options pages for the platform (A+B Stage B): Rules and the rule tester,
 * Tags and saved filters, Providers, Data (export, import, backup, restore,
 * the journal's retention), and the local API. Each calls the Core's own
 * commands; nothing here decides anything the Core does not.
 */

import { useCallback, useEffect, useState } from 'react'
import { AlertTriangle, FolderOpen, Pencil, Plus, Trash2, X } from 'lucide-react'
import { cloudApi } from '../tauri/cloud'
import { useI18n, type MessageKey } from '../i18n'
import { bytes, dateTime, integer } from '../i18n/format'
import { useCore } from '../app/context'
import { categoryLabel, queueLabel } from '../model/downloads'
import { chooseFolder } from '../tauri/native'
import {
  platform,
  type Action,
  type Condition,
  type GroupBy,
  type LocalApiStatus,
  type ProviderDescriptor,
  type Ef2Plan,
  type RestorePlan,
  type Retention,
  type Rule,
  type RuleInput,
  type RuleOutcome,
  type SavedFilter,
  type SearchQuery,
  type TagInfo
} from '../tauri/platform'
import { useConfirm } from '../ui/ConfirmDialog'
import { useToastSpec } from '../ui/Toasts'
import { Field } from './Frame'
import { Section, useRun } from './OptionsPanels'
import { ICON } from '../ui/icons'

const MB = 1024 * 1024

// ── rules ──────────────────────────────────────────────────────────────────

const CONDITION_KINDS: Condition['kind'][] = ['domain', 'extension', 'file_name', 'mime', 'size_at_least', 'size_at_most', 'route', 'category', 'tag', 'browser', 'provider', 'network_type', 'metered', 'queue', 'time_window']
const ACTION_KINDS: Action['kind'][] = ['set_category', 'set_folder', 'set_queue', 'set_priority', 'set_speed_limit', 'set_acceleration', 'avoid_metered', 'add_tag', 'dont_start', 'export_to']
const DAYS = ['mon', 'tue', 'wed', 'thu', 'fri', 'sat', 'sun'] as const

function blankCondition(kind: Condition['kind']): Condition {
  switch (kind) {
    case 'extension':
      return { kind, values: [] }
    case 'size_at_least':
    case 'size_at_most':
      return { kind, bytes: 100 * MB }
    case 'file_name':
      return { kind, pattern: '' }
    case 'route':
      return { kind, value: 'https' }
    case 'network_type':
      return { kind, value: 'ethernet' }
    case 'metered':
      return { kind, value: true }
    case 'queue':
      return { kind, value: 1 }
    case 'time_window':
      return { kind, from_minute: 22 * 60, to_minute: 7 * 60, days: [true, true, true, true, true, true, true] }
    default:
      return { kind, value: '' } as Condition
  }
}

function blankAction(kind: Action['kind']): Action {
  switch (kind) {
    case 'set_queue':
      return { kind, value: 1 }
    case 'set_priority':
      return { kind, value: 'high' }
    case 'set_speed_limit':
      return { kind, bps: MB }
    case 'set_acceleration':
      return { kind, single_connection: true }
    case 'set_folder':
      return { kind, path: '' }
    case 'avoid_metered':
    case 'dont_start':
      return { kind }
    case 'export_to':
      return { kind, destination: 0, delete_local: false }
    default:
      return { kind, value: '' } as Action
  }
}

const blankRule = (): RuleInput => ({ name: '', enabled: true, priority: 10, match_all: true, conditions: [blankCondition('extension')], actions: [blankAction('set_folder')], stop: false })

const minutesText = (m: number): string => `${String(Math.floor(m / 60)).padStart(2, '0')}:${String(m % 60).padStart(2, '0')}`
const textMinutes = (s: string): number => {
  const [h, m] = s.split(':').map(Number)
  return Math.min(24 * 60 - 1, Math.max(0, (h || 0) * 60 + (m || 0)))
}

function ConditionEditor({ c, onChange }: { c: Condition; onChange: (c: Condition) => void }): JSX.Element {
  const { t } = useI18n()
  const view = useCore()
  switch (c.kind) {
    case 'extension':
      return <input className="input" dir="ltr" placeholder="iso, zip, 7z" aria-label={t('rules.value')} value={c.values.join(', ')} onChange={(e) => onChange({ ...c, values: e.target.value.split(',').map((s) => s.trim()) })} />
    case 'size_at_least':
    case 'size_at_most':
      return (
        <span className="input-row">
          <input className="input narrow" type="number" min={0} aria-label={t('rules.value')} value={Math.round(c.bytes / MB)} onChange={(e) => onChange({ ...c, bytes: Math.max(0, Number(e.target.value) || 0) * MB })} />
          <span className="muted">MB</span>
        </span>
      )
    case 'file_name':
      return <input className="input" dir="ltr" placeholder="*.part?.rar" aria-label={t('rules.value')} value={c.pattern} onChange={(e) => onChange({ ...c, pattern: e.target.value })} />
    case 'route':
      return (
        <select className="input" aria-label={t('rules.value')} value={c.value} onChange={(e) => onChange({ ...c, value: e.target.value as typeof c.value })}>
          {(['https', 'http', 'ftp', 'media', 'torrent'] as const).map((r) => (
            <option key={r} value={r}>{t(`rules.route.${r}`)}</option>
          ))}
        </select>
      )
    case 'category':
      return (
        <select className="input" aria-label={t('rules.value')} value={c.value} onChange={(e) => onChange({ ...c, value: e.target.value })}>
          <option value="" />
          {view.categories.map((cat) => (
            <option key={cat.id} value={cat.id}>{categoryLabel(cat, t)}</option>
          ))}
        </select>
      )
    case 'network_type':
      return (
        <select className="input" aria-label={t('rules.value')} value={c.value} onChange={(e) => onChange({ ...c, value: e.target.value as typeof c.value })}>
          {(['ethernet', 'wifi', 'cellular', 'other'] as const).map((n) => (
            <option key={n} value={n}>{t(`rules.network.${n}`)}</option>
          ))}
        </select>
      )
    case 'metered':
      return (
        <select className="input" aria-label={t('rules.value')} value={c.value ? 'yes' : 'no'} onChange={(e) => onChange({ ...c, value: e.target.value === 'yes' })}>
          <option value="yes">{t('rules.metered.yes')}</option>
          <option value="no">{t('rules.metered.no')}</option>
        </select>
      )
    case 'queue':
      return (
        <select className="input" aria-label={t('rules.value')} value={c.value} onChange={(e) => onChange({ ...c, value: Number(e.target.value) })}>
          {view.queues.map((q) => (
            <option key={q.id} value={q.id}>{queueLabel(q, t)}</option>
          ))}
        </select>
      )
    case 'provider':
      return (
        <select className="input" aria-label={t('rules.value')} value={c.value} onChange={(e) => onChange({ ...c, value: e.target.value })}>
          <option value="none">{t('rules.provider.none')}</option>
          <option value="real_debrid">Real-Debrid</option>
        </select>
      )
    case 'time_window':
      return (
        <span className="input-row wrap">
          <input className="input narrow" type="time" aria-label={t('rules.from')} value={minutesText(c.from_minute)} onChange={(e) => onChange({ ...c, from_minute: textMinutes(e.target.value) })} />
          <span className="muted">–</span>
          <input className="input narrow" type="time" aria-label={t('rules.to')} value={minutesText(c.to_minute)} onChange={(e) => onChange({ ...c, to_minute: textMinutes(e.target.value) })} />
          {DAYS.map((d, i) => (
            <label key={d} className="check small">
              <input type="checkbox" checked={c.days[i]} onChange={(e) => onChange({ ...c, days: c.days.map((v, j) => (j === i ? e.target.checked : v)) })} />
              {t(`day.${d}` as MessageKey)}
            </label>
          ))}
        </span>
      )
    default:
      return (
        <input
          className="input"
          dir="ltr"
          aria-label={t('rules.value')}
          placeholder={c.kind === 'domain' ? 'example.com' : c.kind === 'mime' ? 'video/*' : c.kind === 'browser' ? '*' : ''}
          value={(c as { value: string }).value}
          onChange={(e) => onChange({ ...c, value: e.target.value } as Condition)}
        />
      )
  }
}

function ActionEditor({ a, onChange }: { a: Action; onChange: (a: Action) => void }): JSX.Element | null {
  const { t } = useI18n()
  const view = useCore()
  switch (a.kind) {
    case 'set_category':
      return (
        <select className="input" aria-label={t('rules.value')} value={a.value} onChange={(e) => onChange({ ...a, value: e.target.value })}>
          <option value="" />
          {view.categories.map((cat) => (
            <option key={cat.id} value={cat.id}>{categoryLabel(cat, t)}</option>
          ))}
        </select>
      )
    case 'set_folder':
      return (
        <span className="input-row">
          <input className="input" dir="ltr" aria-label={t('rules.value')} value={a.path} onChange={(e) => onChange({ ...a, path: e.target.value })} />
          <button className="btn btn-sm icon-only" aria-label={t('common.browse')} title={t('common.browse')} onClick={() => void chooseFolder(a.path).then((f) => f && onChange({ ...a, path: f }))}>
            <FolderOpen size={ICON.inline} />
          </button>
        </span>
      )
    case 'set_queue':
      return (
        <select className="input" aria-label={t('rules.value')} value={a.value} onChange={(e) => onChange({ ...a, value: Number(e.target.value) })}>
          {view.queues.map((q) => (
            <option key={q.id} value={q.id}>{queueLabel(q, t)}</option>
          ))}
        </select>
      )
    case 'set_priority':
      return (
        <select className="input" aria-label={t('rules.value')} value={a.value} onChange={(e) => onChange({ ...a, value: e.target.value as typeof a.value })}>
          {(['low', 'normal', 'high'] as const).map((p) => (
            <option key={p} value={p}>{t(`priority.${p}` as MessageKey)}</option>
          ))}
        </select>
      )
    case 'set_speed_limit':
      return (
        <span className="input-row">
          <input className="input narrow" type="number" min={0} aria-label={t('rules.value')} value={a.bps ? Math.round(a.bps / 1024) : 0} onChange={(e) => onChange({ ...a, bps: Number(e.target.value) > 0 ? Number(e.target.value) * 1024 : null })} />
          <span className="muted">{t('rules.kbps')}</span>
        </span>
      )
    case 'set_acceleration':
      return (
        <select className="input" aria-label={t('rules.value')} value={a.single_connection ? 'one' : 'auto'} onChange={(e) => onChange({ ...a, single_connection: e.target.value === 'one' })}>
          <option value="auto">{t('rules.acceleration.auto')}</option>
          <option value="one">{t('rules.acceleration.one')}</option>
        </select>
      )
    case 'add_tag':
      return <input className="input" maxLength={40} aria-label={t('rules.value')} value={a.value} onChange={(e) => onChange({ ...a, value: e.target.value })} />
    case 'export_to':
      // Removing the local copy is a second choice, made here and only here:
      // it happens once the upload is verified, never before.
      return (
        <span className="input-row">
          <select className="input" aria-label={t('rules.value')} value={a.destination} onChange={(e) => onChange({ ...a, destination: Number(e.target.value) })}>
            <option value={0} />
            {(view.settings.cloud?.destinations ?? []).map((d) => (
              <option key={d.id} value={d.id}>{d.label}</option>
            ))}
          </select>
          <label className="check-row">
            <input type="checkbox" checked={a.delete_local} onChange={(e) => onChange({ ...a, delete_local: e.target.checked })} />
            <span>{t('rules.exportDeleteLocal')}</span>
          </label>
        </span>
      )
    default:
      return null
  }
}

export function RulesPanel(): JSX.Element {
  const { t } = useI18n()
  const ask = useConfirm()
  const [busy, run] = useRun()
  const [rules, setRules] = useState<Rule[] | null>(null)
  const [draft, setDraft] = useState<{ id: number | null; rule: RuleInput } | null>(null)
  const [testUrl, setTestUrl] = useState('')
  const [outcome, setOutcome] = useState<RuleOutcome | null>(null)
  // Rules that send to a service that was removed (GUI-104): marked in the list.
  const [orphaned, setOrphaned] = useState<Set<number>>(new Set())
  const reload = useCallback(async () => {
    setRules(await platform.rules().catch(() => []))
    setOrphaned(new Set((await cloudApi.rulesWithoutDestination().catch(() => [])).map((u) => u.rule)))
  }, [])
  useEffect(() => void reload(), [reload])
  const save = async (): Promise<void> => {
    if (!draft) return
    const rule = { ...draft.rule, conditions: draft.rule.conditions.map((c) => (c.kind === 'extension' ? { ...c, values: c.values.filter(Boolean) } : c)) }
    if (await run(() => (draft.id === null ? platform.addRule(rule) : platform.updateRule(draft.id, rule)))) {
      setDraft(null)
      await reload()
    }
  }
  const setRule = (patch: Partial<RuleInput>): void => setDraft((d) => (d ? { ...d, rule: { ...d.rule, ...patch } } : d))
  return (
    <>
      <Section title={t('rules.title')} help={t('rules.help')}>
        <div className="list-table grid-vrules" role="table" aria-label={t('rules.title')} aria-busy={rules === null}>
          <div className="lt-row lt-head" role="row">
            <span role="columnheader">{t('rules.enabled')}</span>
            <span role="columnheader">{t('rules.name')}</span>
            <span role="columnheader">{t('rules.order')}</span>
            <span role="columnheader">{t('rules.summary')}</span>
            <span role="columnheader" />
          </div>
          {rules !== null && rules.length === 0 && <div className="lt-empty muted">{t('rules.none')}</div>}
          {(rules ?? []).map((r) => (
            <div key={r.id} className={'lt-row' + (r.enabled ? '' : ' disabled')} role="row">
              <span role="cell">
                <input type="checkbox" aria-label={t('rules.enabled')} checked={r.enabled} disabled={busy} onChange={(e) => void run(() => platform.updateRule(r.id, { ...r, enabled: e.target.checked })).then(reload)} />
              </span>
              <span role="cell" className="truncate" title={r.name}>{r.name} <span className="muted small">v{r.version}</span></span>
              <span role="cell" className="num">{r.priority}</span>
              <span role="cell" className="truncate muted">
                {t('rules.shape', { conditions: r.conditions.length, actions: r.actions.length })}
                {r.stop ? ' · ' + t('rules.stops') : ''}
                {orphaned.has(r.id) && (
                  <span className="warn-text">
                    {' · '}
                    <AlertTriangle size={ICON.inline} aria-hidden="true" /> {t('cloud.error.destination_removed')}
                  </span>
                )}
              </span>
              <span role="cell" className="lt-actions">
                <button className="btn btn-sm btn-ghost icon-only" aria-label={t('common.edit')} title={t('common.edit')} onClick={() => setDraft({ id: r.id, rule: { ...r } })}>
                  <Pencil size={ICON.inline} />
                </button>
                <button
                  className="btn btn-sm btn-ghost icon-only"
                  aria-label={t('common.remove')}
                  title={t('common.remove')}
                  disabled={busy}
                  onClick={() =>
                    void ask({ title: t('rules.removeTitle'), body: r.name, tone: 'warn', buttons: [{ label: t('common.cancel'), kind: 'secondary' }, { label: t('common.remove'), kind: 'danger' }], cancelIndex: 0 }).then((i) =>
                      i === 1 ? run(() => platform.removeRule(r.id)).then(reload) : undefined
                    )
                  }
                >
                  <Trash2 size={ICON.inline} />
                </button>
              </span>
            </div>
          ))}
        </div>
        {!draft && (
          <div className="section-actions">
            <button className="btn" onClick={() => setDraft({ id: null, rule: blankRule() })}>
              <Plus size={ICON.inline} aria-hidden="true" /> {t('rules.add')}
            </button>
          </div>
        )}
        {draft && (
          <div className="subform" role="group" aria-label={draft.id === null ? t('rules.add') : t('common.edit')}>
            <div className="field-pair">
              <Field label={t('rules.name')} htmlFor="r-name">
                <input id="r-name" className="input" maxLength={80} value={draft.rule.name} onChange={(e) => setRule({ name: e.target.value })} />
              </Field>
              <Field label={t('rules.order')} htmlFor="r-order">
                <input id="r-order" className="input narrow" type="number" value={draft.rule.priority} onChange={(e) => setRule({ priority: Number(e.target.value) || 0 })} />
              </Field>
              <Field label={t('rules.match')} htmlFor="r-match">
                <select id="r-match" className="input" value={draft.rule.match_all ? 'all' : 'any'} onChange={(e) => setRule({ match_all: e.target.value === 'all' })}>
                  <option value="all">{t('rules.matchAll')}</option>
                  <option value="any">{t('rules.matchAny')}</option>
                </select>
              </Field>
            </div>
            <fieldset className="rule-parts">
              <legend>{t('rules.when')}</legend>
              {draft.rule.conditions.map((c, i) => (
                <div key={i} className="input-row rule-part">
                  <select
                    className="input"
                    aria-label={t('rules.condition')}
                    value={c.kind}
                    onChange={(e) => setRule({ conditions: draft.rule.conditions.map((x, j) => (j === i ? blankCondition(e.target.value as Condition['kind']) : x)) })}
                  >
                    {CONDITION_KINDS.map((k) => (
                      <option key={k} value={k}>{t(`rules.cond.${k}` as MessageKey)}</option>
                    ))}
                  </select>
                  <ConditionEditor c={c} onChange={(n) => setRule({ conditions: draft.rule.conditions.map((x, j) => (j === i ? n : x)) })} />
                  <button className="btn btn-sm btn-ghost icon-only" aria-label={t('common.remove')} disabled={draft.rule.conditions.length === 1} onClick={() => setRule({ conditions: draft.rule.conditions.filter((_, j) => j !== i) })}>
                    <X size={ICON.inline} />
                  </button>
                </div>
              ))}
              <button className="btn btn-sm" onClick={() => setRule({ conditions: [...draft.rule.conditions, blankCondition('domain')] })}>
                <Plus size={ICON.inline} aria-hidden="true" /> {t('rules.addCondition')}
              </button>
            </fieldset>
            <fieldset className="rule-parts">
              <legend>{t('rules.then')}</legend>
              {draft.rule.actions.map((a, i) => (
                <div key={i} className="input-row rule-part">
                  <select className="input" aria-label={t('rules.action')} value={a.kind} onChange={(e) => setRule({ actions: draft.rule.actions.map((x, j) => (j === i ? blankAction(e.target.value as Action['kind']) : x)) })}>
                    {ACTION_KINDS.map((k) => (
                      <option key={k} value={k}>{t(`rules.act.${k}` as MessageKey)}</option>
                    ))}
                  </select>
                  <ActionEditor a={a} onChange={(n) => setRule({ actions: draft.rule.actions.map((x, j) => (j === i ? n : x)) })} />
                  <button className="btn btn-sm btn-ghost icon-only" aria-label={t('common.remove')} disabled={draft.rule.actions.length === 1} onClick={() => setRule({ actions: draft.rule.actions.filter((_, j) => j !== i) })}>
                    <X size={ICON.inline} />
                  </button>
                </div>
              ))}
              <button className="btn btn-sm" onClick={() => setRule({ actions: [...draft.rule.actions, blankAction('add_tag')] })}>
                <Plus size={ICON.inline} aria-hidden="true" /> {t('rules.addAction')}
              </button>
            </fieldset>
            <label className="check-row">
              <input type="checkbox" checked={draft.rule.stop} onChange={(e) => setRule({ stop: e.target.checked })} />
              <span>
                {t('rules.stop')}
                <small>{t('rules.stopHelp')}</small>
              </span>
            </label>
            <div className="section-actions">
              <button className="btn" onClick={() => setDraft(null)}>{t('common.cancel')}</button>
              <button className="btn btn-primary" disabled={busy || !draft.rule.name.trim()} onClick={() => void save()}>{t('common.save')}</button>
            </div>
          </div>
        )}
      </Section>
      <Section title={t('rules.tester')} help={t('rules.testerHelp')}>
        <div className="input-row">
          <input className="input" dir="ltr" placeholder="https://" aria-label={t('rules.testUrl')} value={testUrl} onChange={(e) => setTestUrl(e.target.value)} />
          <button className="btn" disabled={!/^\w+:\/\//.test(testUrl.trim())} onClick={() => void platform.testRules(testUrl.trim()).then(setOutcome).catch(() => setOutcome(null))}>{t('rules.test')}</button>
        </div>
        {outcome && (
          <div className="rule-outcome">
            {outcome.trace.length === 0 ? (
              <p className="muted">{t('rules.noneEnabled')}</p>
            ) : (
              <ul className="event-list">
                {outcome.trace.map((tr) => (
                  <li key={tr.rule.id}>
                    <span className={tr.matched ? 'ok' : 'muted'}>{tr.matched ? t('rules.matched') : t('rules.notMatched')}</span>
                    <span className="truncate">{tr.name}</span>
                    {tr.stopped && <span className="muted small">{t('rules.stopped')}</span>}
                  </li>
                ))}
              </ul>
            )}
            <table className="kv-table">
              <tbody>
                {outcome.folder && (
                  <tr>
                    <th scope="row">{t('rules.act.set_folder')}</th>
                    <td dir="ltr">{outcome.folder}</td>
                  </tr>
                )}
                {outcome.category && (
                  <tr>
                    <th scope="row">{t('rules.act.set_category')}</th>
                    <td>{outcome.category}</td>
                  </tr>
                )}
                {outcome.priority && (
                  <tr>
                    <th scope="row">{t('rules.act.set_priority')}</th>
                    <td>{t(`priority.${outcome.priority}` as MessageKey)}</td>
                  </tr>
                )}
                {outcome.tags.length > 0 && (
                  <tr>
                    <th scope="row">{t('nav.tags')}</th>
                    <td>{outcome.tags.join(', ')}</td>
                  </tr>
                )}
                {outcome.dont_start && (
                  <tr>
                    <th scope="row">{t('rules.act.dont_start')}</th>
                    <td>✓</td>
                  </tr>
                )}
              </tbody>
            </table>
            {outcome.conflicts.length > 0 && <p className="opt-help warn">{t('rules.conflicts', { count: outcome.conflicts.length })}</p>}
          </div>
        )}
      </Section>
    </>
  )
}

// ── tags and saved filters ─────────────────────────────────────────────────

export function OrganizationPanel(): JSX.Element {
  const { t } = useI18n()
  const [busy, run] = useRun()
  const [tags, setTags] = useState<TagInfo[]>([])
  const [filters, setFilters] = useState<SavedFilter[]>([])
  const [newTag, setNewTag] = useState('')
  const [draft, setDraft] = useState<{ id: number | null; name: string; text: string; domain: string; tags: string; groupBy: GroupBy | '' } | null>(null)
  const reload = useCallback(async () => {
    const o = await platform.organization().catch(() => ({ tags: [], filters: [] }))
    setTags(o.tags)
    setFilters(o.filters)
  }, [])
  useEffect(() => void reload(), [reload])
  const queryOf = (d: NonNullable<typeof draft>): SearchQuery => ({
    text: d.text.trim() || null,
    domain: d.domain.trim() || null,
    tags: d.tags.split(',').map((s) => s.trim()).filter(Boolean)
  })
  return (
    <>
      <Section title={t('org.tags')} help={t('org.tagsHelp')}>
        <ul className="tag-list">
          {tags.map((tag) => (
            <li key={tag.name} className="input-row">
              <input type="color" aria-label={t('org.color')} value={tag.color ?? '#6b7280'} onChange={(e) => void run(() => platform.setTagInfo({ ...tag, color: e.target.value })).then(reload)} />
              <span className="truncate">{tag.name}</span>
              <button className="btn btn-sm btn-ghost icon-only" aria-label={t('common.remove')} onClick={() => void run(() => platform.removeTagInfo(tag.name)).then(reload)}>
                <Trash2 size={ICON.inline} />
              </button>
            </li>
          ))}
        </ul>
        <div className="input-row">
          <input className="input" maxLength={40} placeholder={t('org.newTag')} aria-label={t('org.newTag')} value={newTag} onChange={(e) => setNewTag(e.target.value)} />
          <button className="btn" disabled={busy || !newTag.trim()} onClick={() => void run(() => platform.setTagInfo({ name: newTag.trim(), color: null, description: '' })).then(() => setNewTag('')).then(reload)}>
            <Plus size={ICON.inline} aria-hidden="true" /> {t('common.add')}
          </button>
        </div>
      </Section>
      <Section title={t('org.filters')} help={t('org.filtersHelp')}>
        <ul className="event-list">
          {filters.length === 0 && <li className="muted">{t('org.noFilters')}</li>}
          {filters.map((f) => (
            <li key={f.id}>
              <span className="truncate">{f.name}</span>
              <span className="spacer" />
              <button className="btn btn-sm btn-ghost icon-only" aria-label={t('common.edit')} onClick={() => setDraft({ id: f.id, name: f.name, text: f.query.text ?? '', domain: f.query.domain ?? '', tags: (f.query.tags ?? []).join(', '), groupBy: f.group_by ?? '' })}>
                <Pencil size={ICON.inline} />
              </button>
              <button className="btn btn-sm btn-ghost icon-only" aria-label={t('common.remove')} onClick={() => void run(() => platform.removeFilter(f.id)).then(reload)}>
                <Trash2 size={ICON.inline} />
              </button>
            </li>
          ))}
        </ul>
        {!draft ? (
          <div className="section-actions">
            <button className="btn" onClick={() => setDraft({ id: null, name: '', text: '', domain: '', tags: '', groupBy: '' })}>
              <Plus size={ICON.inline} aria-hidden="true" /> {t('org.addFilter')}
            </button>
          </div>
        ) : (
          <div className="subform" role="group" aria-label={t('org.addFilter')}>
            <Field label={t('org.filterName')} htmlFor="f-name">
              <input id="f-name" className="input" maxLength={80} value={draft.name} onChange={(e) => setDraft({ ...draft, name: e.target.value })} />
            </Field>
            <div className="field-pair">
              <Field label={t('org.words')} htmlFor="f-text">
                <input id="f-text" className="input" value={draft.text} onChange={(e) => setDraft({ ...draft, text: e.target.value })} />
              </Field>
              <Field label={t('org.domain')} htmlFor="f-domain">
                <input id="f-domain" className="input" dir="ltr" placeholder="example.com" value={draft.domain} onChange={(e) => setDraft({ ...draft, domain: e.target.value })} />
              </Field>
              <Field label={t('nav.tags')} htmlFor="f-tags">
                <input id="f-tags" className="input" placeholder="work, later" value={draft.tags} onChange={(e) => setDraft({ ...draft, tags: e.target.value })} />
              </Field>
            </div>
            <div className="section-actions">
              <button className="btn" onClick={() => setDraft(null)}>{t('common.cancel')}</button>
              <button
                className="btn btn-primary"
                disabled={busy || !draft.name.trim()}
                onClick={() => void run(() => platform.saveFilter(draft.id, draft.name, queryOf(draft), draft.groupBy || null)).then((ok) => ok && setDraft(null)).then(reload)}
              >
                {t('common.save')}
              </button>
            </div>
          </div>
        )}
      </Section>
    </>
  )
}

// ── providers ──────────────────────────────────────────────────────────────

export function ProvidersPanel(): JSX.Element {
  const { t } = useI18n()
  const [busy, run] = useRun()
  const [list, setList] = useState<ProviderDescriptor[] | null>(null)
  const reload = useCallback(async () => setList(await platform.providers().catch(() => [])), [])
  useEffect(() => void reload(), [reload])
  const health = (p: ProviderDescriptor): string => {
    switch (p.health.state) {
      case 'failing':
        return t('providers.failing', { reason: p.health.reason })
      case 'broken':
        return t('providers.broken', { reason: p.health.reason })
      default:
        return t(`providers.health.${p.health.state}` as MessageKey)
    }
  }
  return (
    <Section title={t('providers.title')} help={t('providers.help')}>
      <div className="list-table grid-providers" role="table" aria-label={t('providers.title')} aria-busy={list === null}>
        <div className="lt-row lt-head" role="row">
          <span role="columnheader">{t('providers.on')}</span>
          <span role="columnheader">{t('providers.name')}</span>
          <span role="columnheader">{t('providers.serves')}</span>
          <span role="columnheader">{t('providers.state')}</span>
        </div>
        {(list ?? []).map((p) => (
          <div key={p.id} className="lt-row" role="row">
            <span role="cell">
              {p.builtin ? (
                <span className="muted small">{t('providers.builtin')}</span>
              ) : (
                <input type="checkbox" aria-label={t('providers.on')} checked={p.enabled} disabled={busy || p.health.state === 'broken'} onChange={(e) => void run(() => platform.setProviderEnabled(p.id, e.target.checked)).then(reload)} />
              )}
            </span>
            <span role="cell" className="truncate" title={p.id}>
              {p.name} {p.version && <span className="muted small">{p.version}</span>}
            </span>
            <span role="cell" className="truncate muted" dir="ltr">{p.permissions.hosts.join(', ')}</span>
            <span role="cell" className="truncate" title={health(p)}>{health(p)}</span>
          </div>
        ))}
      </div>
      <p className="opt-help">{t('providers.isolation')}</p>
      <div className="section-actions">
        <button className="btn" onClick={() => void platform.openProvidersFolder()}>
          <FolderOpen size={ICON.inline} aria-hidden="true" /> {t('providers.openFolder')}
        </button>
        <button className="btn btn-ghost" onClick={() => void reload()}>{t('menu.refresh')}</button>
      </div>
    </Section>
  )
}

// ── data: export, import, backup, restore, retention ───────────────────────

/**
 * An IDM list (`.ef2`, IDM's Tasks › Export), shown before anything is added
 * (ENG-076): how many are new, already here, not addresses, over the limit;
 * the first of them with their referers; logins and cookies only when asked.
 * No partial file is adopted: each becomes a new download.
 */
function IdmImport({ plan, busy, onCancel, onImport }: { plan: Ef2Plan; busy: boolean; onCancel: () => void; onImport: (withCredentials: boolean) => void }): JSX.Element {
  const { t, locale } = useI18n()
  const [logins, setLogins] = useState(false)
  return (
    <div className="subform" role="group" aria-label={t('data.idmTitle')}>
      <p>{t('data.idmPlan', { new: integer(plan.total_new, locale), here: integer(plan.already_here, locale), invalid: integer(plan.invalid + plan.over_limit, locale) })}</p>
      {plan.new.length > 0 && (
        <div className="list-table idm-preview" role="table" aria-label={t('data.idmPreview')}>
          {plan.new.slice(0, 200).map((e, i) => (
            <div key={i} className="lt-row" role="row">
              <span role="cell" className="truncate" dir="ltr" title={e.url}>
                {e.file_name ? <strong>{e.file_name} </strong> : null}
                {e.url}
              </span>
              <span role="cell" className="truncate muted" dir="ltr" title={e.referer ?? ''}>
                {e.referer ?? ''}
              </span>
            </div>
          ))}
        </div>
      )}
      {plan.total_new > 200 && <p className="opt-help">{t('data.idmMore', { count: integer(plan.total_new - 200, locale) })}</p>}
      {plan.with_credentials > 0 && (
        <label className="check-row">
          <input type="checkbox" checked={logins} onChange={(e) => setLogins(e.target.checked)} />
          <span>
            {t('data.idmLogins', { count: integer(plan.with_credentials, locale) })}
            <small>{t('data.idmLoginsHelp')}</small>
          </span>
        </label>
      )}
      <div className="section-actions">
        <button className="btn" onClick={onCancel}>
          {t('common.cancel')}
        </button>
        <button className="btn btn-primary" disabled={busy || plan.total_new === 0} onClick={() => onImport(logins)}>
          {t('data.idmImport', { count: integer(plan.total_new, locale) })}
        </button>
      </div>
    </div>
  )
}

export function DataPanel(): JSX.Element {
  const { t, locale } = useI18n()
  const ask = useConfirm()
  const toast = useToastSpec()
  const [busy, run] = useRun()
  const [withCredentials, setWithCredentials] = useState(false)
  const [restore, setRestore] = useState<RestorePlan | null>(null)
  const [idm, setIdm] = useState<Ef2Plan | null>(null)
  const view = useCore()
  const [retention, setRetention] = useState<Retention | null>(null)
  const [journalBytes, setJournalBytes] = useState<number | null>(null)
  // Reset from the saved retention only when it really changes, never on
  // every snapshot a running download sends: an edit survives (GUI-074).
  const savedRetention = (view.settings as unknown as { journal?: Retention }).journal ?? { max_days: 90, max_bytes: 64 * MB }
  const retentionKey = JSON.stringify(savedRetention)
  useEffect(() => {
    setRetention(savedRetention)
    void platform.journalStats().then((s) => setJournalBytes(s.bytes)).catch(() => undefined)
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [retentionKey])
  const say = (text: string): void => toast({ text, kind: 'ok' })
  return (
    <>
      <Section title={t('data.export')} help={t('data.exportHelp')}>
        <div className="section-actions">
          <button className="btn" disabled={busy} onClick={() => void run(async () => (await platform.exportDownloads()) && say(t('data.exported')))}>{t('data.exportButton')}</button>
          <button
            className="btn"
            disabled={busy}
            onClick={() =>
              void run(async () => {
                const plan = await platform.pickImport()
                if (!plan) return
                const i = await ask({
                  title: t('data.importTitle'),
                  body: t('data.importPlan', { new: plan.new.length, here: plan.already_here.length, invalid: plan.invalid.length }),
                  buttons: [{ label: t('common.cancel'), kind: 'secondary' }, { label: t('data.importButton'), kind: 'primary' }],
                  cancelIndex: 0
                })
                if (i !== 1) return
                const report = await platform.importPicked()
                say(t('data.imported', { count: report.created.length, rules: report.rules }))
              })
            }
          >
            {t('data.importButton')}
          </button>
          <button className="btn" disabled={busy} onClick={() => void run(async () => setIdm(await platform.pickImportIdm()))}>
            {t('data.idmButton')}
          </button>
        </div>
        {idm && (
          <IdmImport
            plan={idm}
            busy={busy}
            onCancel={() => setIdm(null)}
            onImport={(logins) =>
              void run(async () => {
                const report = await platform.importIdmPicked(logins)
                setIdm(null)
                say(t('data.idmImported', { count: report.created.length }))
              })
            }
          />
        )}
      </Section>
      <Section title={t('diag.title')} help={t('diag.help')}>
        <div className="section-actions">
          <button className="btn" disabled={busy} onClick={() => void run(async () => (await platform.exportDiagnostics()) && say(t('diag.saved')))}>
            {t('menu.exportDiagnostics')}
          </button>
        </div>
      </Section>
      <Section title={t('data.backup')} help={t('data.backupHelp')}>
        <label className="check-row">
          <input type="checkbox" checked={withCredentials} onChange={(e) => setWithCredentials(e.target.checked)} />
          <span>
            {t('data.withCredentials')}
            <small>{t('data.withCredentialsHelp')}</small>
          </span>
        </label>
        <div className="section-actions">
          <button className="btn" disabled={busy} onClick={() => void run(async () => (await platform.createBackup(withCredentials)) && say(t('data.backedUp')))}>{t('data.backupButton')}</button>
          <button className="btn" disabled={busy} onClick={() => void run(async () => setRestore(await platform.pickRestore()))}>{t('data.restoreButton')}</button>
        </div>
        {restore && (
          <div className="subform" role="group" aria-label={t('data.restoreTitle')}>
            <p>{t('data.restorePlan', { made: dateTime(restore.created_unix * 1000, locale), backup: integer(restore.downloads_in_backup, locale), now: integer(restore.downloads_now, locale) })}</p>
            {restore.unreadable_downloads > 0 && <p className="opt-help warn">{t('data.restoreUnreadable', { count: restore.unreadable_downloads })}</p>}
            {restore.newer && <p className="opt-help warn">{t('data.restoreNewer')}</p>}
            {restore.foreign && <p className="opt-help warn">{t('data.restoreForeign')}</p>}
            <p className="opt-help">{restore.credentials ? t('data.restoreWithCredentials') : t('data.restoreNoCredentials')}</p>
            <p className="opt-help">{t('data.restoreWhen')}</p>
            <div className="section-actions">
              <button className="btn" onClick={() => setRestore(null)}>{t('common.cancel')}</button>
              <button className="btn btn-primary" disabled={busy} onClick={() => void run(async () => { await platform.stagePickedRestore(); setRestore(null); say(t('data.restoreStaged')) })}>{t('data.restoreConfirm')}</button>
            </div>
          </div>
        )}
      </Section>
      <Section title={t('data.journal')} help={t('data.journalHelp')}>
        {retention && (
          <div className="field-pair">
            <Field label={t('data.keepDays')} htmlFor="d-days">
              <input id="d-days" className="input narrow" type="number" min={1} max={3650} value={retention.max_days} onChange={(e) => setRetention({ ...retention, max_days: Math.max(1, Number(e.target.value) || 1) })} />
            </Field>
            <Field label={t('data.keepMb')} htmlFor="d-mb">
              <input id="d-mb" className="input narrow" type="number" min={1} max={4096} value={Math.round(retention.max_bytes / MB)} onChange={(e) => setRetention({ ...retention, max_bytes: Math.max(1, Number(e.target.value) || 1) * MB })} />
            </Field>
            <button className="btn" disabled={busy} onClick={() => void run(() => platform.setJournalRetention(retention))}>{t('common.save')}</button>
          </div>
        )}
        {journalBytes !== null && <p className="opt-help">{t('data.journalSize', { size: bytes(journalBytes, locale) })}</p>}
      </Section>
    </>
  )
}

// ── the local API ──────────────────────────────────────────────────────────

export function LocalApiPanel(): JSX.Element {
  const { t } = useI18n()
  const ask = useConfirm()
  const [busy, run] = useRun()
  const [status, setStatus] = useState<LocalApiStatus | null>(null)
  const reload = useCallback(async () => setStatus(await platform.localApiStatus().catch(() => null)), [])
  useEffect(() => void reload(), [reload])
  // Turning it off stops every script and tool that uses it: asked first (GUI-081).
  const toggle = async (on: boolean): Promise<void> => {
    if (!on) {
      const i = await ask({
        title: t('localApi.offTitle'),
        body: t('localApi.offBody'),
        tone: 'warn',
        buttons: [
          { label: t('common.cancel'), kind: 'secondary' },
          { label: t('localApi.offConfirm'), kind: 'danger' }
        ],
        cancelIndex: 0
      })
      if (i !== 1) return
    }
    await run(() => platform.setLocalApiEnabled(on))
    await reload()
  }
  return (
    <Section title={t('localApi.title')} help={t('localApi.help')}>
      {status && (
        <>
          <label className="check-row">
            <input type="checkbox" checked={status.enabled} disabled={busy} onChange={(e) => void toggle(e.target.checked)} />
            <span>
              {t('localApi.enabled')}
              <small>{status.listening ? t('localApi.listening') : t('localApi.notListening')}</small>
            </span>
          </label>
          <table className="kv-table">
            <tbody>
              <tr>
                <th scope="row">{t('localApi.pipe')}</th>
                <td dir="ltr" className="mono small">{status.pipe}</td>
              </tr>
            </tbody>
          </table>
          <p className="opt-help">{t('localApi.security')}</p>
          <p className="opt-help">{t('localApi.where')}</p>
          <pre className="code-sample" dir="ltr">{'voltget-cli list --state failed\nvoltget-cli add https://example.com/file.iso --tag work\nvoltget-cli stats --days 30 --json'}</pre>
        </>
      )}
    </Section>
  )
}
