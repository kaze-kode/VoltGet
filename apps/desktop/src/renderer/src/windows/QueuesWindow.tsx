// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Queue Manager: every queue, its properties, and the order its downloads
 * start in.
 *
 * "Simultaneous downloads" is how many of a queue's downloads run at once.
 * It is never the number of connections one download uses — that is
 * Options › Connections — and the two are labelled so they cannot be mixed up.
 */

import { useEffect, useMemo, useRef, useState } from 'react'
import { ArrowDown, ArrowUp, Play, Plus, Square, Trash2 } from 'lucide-react'
import { useI18n } from '../i18n'
import { dateTime, limitSpeed } from '../i18n/format'
import { useCore } from '../app/context'
import { isRunning, queueLabel, SPEED_PRESETS } from '../model/downloads'
import { nextRule } from '../main/ScopeBar'
import { STATUS, statusOf } from '../model/status'
import { closeThisWindow, currentWindow, onWindowArgs } from '../tauri/native'
import { DEFAULT_QUEUE_MAX_ACTIVE, MAIN_QUEUE, MAX_ACTIVE_LIMIT, MAX_QUEUE_NAME_CHARS, powerApi } from '../tauri/power'
import { useConfirm } from '../ui/ConfirmDialog'
import { Field, Frame } from './Frame'
import { useRun } from './OptionsPanels'
import { ICON } from '../ui/icons'

export function QueuesWindow(): JSX.Element {
  const { t, locale } = useI18n()
  const view = useCore()
  const ask = useConfirm()
  const [busy, run] = useRun()
  const initialArgs = currentWindow().args as { focus?: number; rename?: boolean } | null
  const initial = initialArgs?.focus
  const [sel, setSel] = useState<number>(typeof initial === 'number' ? initial : 1)
  // Rename from the queue's menu: its name field, selected for typing.
  const nameRef = useRef<HTMLInputElement>(null)
  const [renaming, setRenaming] = useState(initialArgs?.rename === true)
  const [name, setName] = useState('')
  const [adding, setAdding] = useState<string | null>(null)
  const [item, setItem] = useState<number | null>(null)

  useEffect(() => {
    let off: (() => void) | undefined
    void onWindowArgs((a) => {
      const args = a as { focus?: number; rename?: boolean } | null
      if (typeof args?.focus === 'number') setSel(args.focus)
      if (args?.rename) setRenaming(true)
    }).then((u) => (off = u))
    return () => off?.()
  }, [])

  const q = view.queues.find((x) => x.id === sel) ?? view.queues[0]
  useEffect(() => setName(q ? queueLabel(q, t) : ''), [q?.id, q?.name, t]) // eslint-disable-line react-hooks/exhaustive-deps
  useEffect(() => {
    if (!renaming || !q) return
    nameRef.current?.focus()
    nameRef.current?.select()
    setRenaming(false)
  }, [renaming, q?.id]) // eslint-disable-line react-hooks/exhaustive-deps

  const rename = (): void => {
    if (!q) return
    const next = name.trim()
    if (next && next !== queueLabel(q, t)) void run(() => powerApi.renameQueue(q.id, next))
  }
  const items = q ? q.order.map((id) => view.byId.get(id)).filter((d): d is NonNullable<typeof d> => !!d) : []
  const limitBps = q?.limit_bps ?? 0
  // What each queue holds, as the sidebar counts it, and what runs now. The
  // start order is only the downloads still waiting to start.
  const held = useMemo(() => {
    const m = new Map<number, { total: number; active: number }>()
    for (const d of view.downloads) {
      const c = m.get(d.queueId) ?? { total: 0, active: 0 }
      c.total++
      if (isRunning(d)) c.active++
      m.set(d.queueId, c)
    }
    return m
  }, [view.structure]) // eslint-disable-line react-hooks/exhaustive-deps
  const rule = q ? nextRule(view.schedule, q.id) : null
  const SCOPE_WHEN = { start_queue: 'scope.startsAt', stop_queue: 'scope.stopsAt', pause_queue: 'scope.pausesAt', resume_queue: 'scope.resumesAt' } as const

  return (
    <Frame
      kind="queues"
      className="queues"
      buttons={
        <>
          <button className="btn" onClick={() => setAdding('')} disabled={adding !== null}>
            <Plus size={ICON.inline} aria-hidden="true" /> {t('queues.new')}
          </button>
          <span className="spacer" />
          <button className="btn btn-primary" onClick={() => void closeThisWindow()}>{t('common.close')}</button>
        </>
      }
    >
      <div className="split">
        <div className="pages" role="listbox" aria-label={t('window.queues')}>
          {view.queues.map((x) => (
            <button key={x.id} role="option" aria-selected={x.id === q?.id} className={'page-tab' + (x.id === q?.id ? ' active' : '')} onClick={() => setSel(x.id)}>
              <span className="truncate">{queueLabel(x, t)}</span>
              <small className="muted">{x.running ? t('queue.running') : t('queue.stopped')} · {t('common.downloadsCount', { count: held.get(x.id)?.total ?? 0 })}</small>
            </button>
          ))}
          {adding !== null && (
            <div className="subform tight">
              <input
                className="input"
                autoFocus
                maxLength={MAX_QUEUE_NAME_CHARS}
                value={adding}
                placeholder={t('queues.newName')}
                aria-label={t('queues.newName')}
                onChange={(e) => setAdding(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === 'Enter' && adding.trim()) {
                    e.stopPropagation()
                    void run(() => powerApi.createQueue(adding.trim(), DEFAULT_QUEUE_MAX_ACTIVE).then((id) => setSel(id))).then((ok) => ok && setAdding(null))
                  } else if (e.key === 'Escape') {
                    e.stopPropagation()
                    setAdding(null)
                  }
                }}
              />
            </div>
          )}
        </div>
        {q && (
          <div className="page">
            <p className="queue-summary" aria-live="polite">
              <span>{t('queues.activeCount', { count: held.get(q.id)?.active ?? 0 })}</span>
              <span>{t('queues.waitingCount', { count: items.length })}</span>
              <span>{t('scope.atATime', { count: q.max_active })}</span>
              <span>{limitBps ? t('statusbar.speedLimited', { limit: limitSpeed(limitBps, locale) }) : t('statusbar.speedUnlimited')}</span>
              <span>{rule ? t(SCOPE_WHEN[rule.action], { when: dateTime(rule.next_run_unix! * 1000, locale) }) : t('scope.notScheduled')}</span>
            </p>
            <section className="opt-section">
              <h2 className="opt-title">{t('queues.properties')}</h2>
              <Field label={t('queues.name')} htmlFor="q-name">
                <input
                  id="q-name"
                  ref={nameRef}
                  className="input"
                  maxLength={MAX_QUEUE_NAME_CHARS}
                  value={name}
                  onChange={(e) => setName(e.target.value)}
                  onBlur={rename}
                  onKeyDown={(e) => e.key === 'Enter' && rename()}
                />
              </Field>
              <Field label={t('queues.simultaneous')} help={t('queues.simultaneousHelp')} htmlFor="q-max">
                <select id="q-max" className="input narrow" value={q.max_active} disabled={busy} onChange={(e) => void run(() => powerApi.setQueueMaxActive(q.id, Number(e.target.value)))}>
                  {Array.from({ length: MAX_ACTIVE_LIMIT }, (_, i) => i + 1).map((n) => (
                    <option key={n} value={n}>{n}</option>
                  ))}
                </select>
              </Field>
              <Field label={t('queues.limit')} help={t('queues.limitHelp')} htmlFor="q-limit">
                <div className="input-row">
                  <select
                    id="q-limit"
                    className="input"
                    value={limitBps}
                    disabled={busy}
                    onChange={(e) => {
                      const n = Number(e.target.value)
                      void run(() => powerApi.setQueueLimit(q.id, n > 0 ? n : null))
                    }}
                  >
                    <option value={0}>{t('speed.unlimited')}</option>
                    {[...new Set([...SPEED_PRESETS, limitBps].filter((n) => n > 0))].sort((a, b) => a - b).map((n) => (
                      <option key={n} value={n}>{limitSpeed(n, locale)}</option>
                    ))}
                  </select>
                </div>
              </Field>
              <div className="section-actions start">
                {q.running ? (
                  <button className="btn" disabled={busy} onClick={() => void run(() => powerApi.stopQueue(q.id))}>
                    <Square size={ICON.inline} aria-hidden="true" /> {t('queue.stop')}
                  </button>
                ) : (
                  <button className="btn" disabled={busy} onClick={() => void run(() => powerApi.startQueue(q.id))}>
                    <Play size={ICON.inline} aria-hidden="true" /> {t('queue.start')}
                  </button>
                )}
                {q.id !== MAIN_QUEUE && (
                  <button
                    className="btn danger"
                    disabled={busy}
                    onClick={() =>
                      void ask({
                        title: t('confirm.deleteQueue.title', { name: queueLabel(q, t) }),
                        body: t('confirm.deleteQueue.body', { count: q.order.length }),
                        tone: 'warn',
                        buttons: [{ label: t('common.cancel'), kind: 'secondary' }, { label: t('confirm.deleteQueue.confirm'), kind: 'danger' }],
                        cancelIndex: 0
                      }).then((i) => (i === 1 ? run(() => powerApi.deleteQueue(q.id)).then((ok) => ok && setSel(MAIN_QUEUE)) : undefined))
                    }
                  >
                    <Trash2 size={ICON.inline} aria-hidden="true" /> {t('queue.delete')}
                  </button>
                )}
              </div>
            </section>
            <section className="opt-section">
              <h2 className="opt-title">{t('queues.order')}</h2>
              <p className="opt-help">{t('queues.orderHelp')}</p>
              {/* Keyboard too (GUI-060): the arrows choose a download, Alt with
                  an arrow moves it, Home and End jump. */}
              <div
                className="list-table order"
                role="listbox"
                aria-label={t('queues.order')}
                tabIndex={items.length ? 0 : -1}
                aria-activedescendant={item !== null && items.some((d) => d.id === item) ? `qo-${item}` : undefined}
                onKeyDown={(e) => {
                  if (!items.length) return
                  const i = Math.max(0, items.findIndex((d) => d.id === item))
                  const to = e.key === 'ArrowUp' ? i - 1 : e.key === 'ArrowDown' ? i + 1 : e.key === 'Home' ? 0 : e.key === 'End' ? items.length - 1 : null
                  if (to === null) return
                  e.preventDefault()
                  const j = Math.max(0, Math.min(items.length - 1, to))
                  if (e.altKey && item !== null && (e.key === 'ArrowUp' || e.key === 'ArrowDown')) {
                    if (j !== i && !busy && !e.repeat) void run(() => powerApi.moveDownload(item, j))
                    return
                  }
                  setItem(items[item === null ? 0 : j].id)
                }}
              >
                {items.length === 0 && <div className="lt-empty muted">{t('queues.empty')}</div>}
                {items.map((d, i) => (
                  <div key={d.id} id={`qo-${d.id}`} role="option" aria-selected={item === d.id} className={'lt-row' + (item === d.id ? ' selected' : '')} onClick={() => setItem(d.id)}>
                    <span className="num muted">{i + 1}</span>
                    <bdi className="truncate">{d.name}</bdi>
                    <span className="muted">{t(STATUS[statusOf(d)].label)}</span>
                  </div>
                ))}
              </div>
              <div className="section-actions start">
                <button
                  className="btn btn-sm"
                  disabled={busy || item === null || items.findIndex((d) => d.id === item) <= 0}
                  onClick={() => item !== null && void run(() => powerApi.moveDownload(item, items.findIndex((d) => d.id === item) - 1))}
                >
                  <ArrowUp size={ICON.inline} aria-hidden="true" /> {t('common.moveUp')}
                </button>
                <button
                  className="btn btn-sm"
                  disabled={busy || item === null || items.findIndex((d) => d.id === item) >= items.length - 1}
                  onClick={() => item !== null && void run(() => powerApi.moveDownload(item, items.findIndex((d) => d.id === item) + 1))}
                >
                  <ArrowDown size={ICON.inline} aria-hidden="true" /> {t('common.moveDown')}
                </button>
              </div>
            </section>
          </div>
        )}
      </div>
    </Frame>
  )
}
