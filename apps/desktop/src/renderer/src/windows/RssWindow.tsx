// SPDX-License-Identifier: AGPL-3.0-only
/**
 * RSS and Atom feeds: what each lists, the rules that pick torrents from it,
 * and what a look at it found. The Core reads the feeds on its schedule (and
 * when asked), adds what the rules match, never the same item twice, and
 * keeps an address with a passkey sealed: this window never sees one.
 */

import { useCallback, useState } from 'react'
import { usePoll } from '../ui/usePoll'
import { FolderOpen, Pencil, Plus, RefreshCw, Trash2 } from 'lucide-react'
import { useI18n, type T } from '../i18n'
import { dateTime } from '../i18n/format'
import { useCore } from '../app/context'
import { categoryLabel } from '../model/downloads'
import { chooseFolder, closeThisWindow } from '../tauri/native'
import { RSS_MAX_MINUTES, RSS_MIN_MINUTES, torrentTools, type RssFeedInput, type RssFeedView, type RssItemView, type RssRule } from '../tauri/torrentTools'
import { useConfirm } from '../ui/ConfirmDialog'
import { useToast } from '../ui/Toasts'
import { Field, Frame } from './Frame'
import { useRun } from './OptionsPanels'
import { ICON } from '../ui/icons'

interface Draft {
  id: number | null
  name: string
  /** Empty on an edit: the address it has is kept. */
  url: string
  shownUrl: string
  minutes: number
  enabled: boolean
  auto: boolean
  rules: RuleDraft[]
  category: string
  folder: string
}

interface RuleDraft {
  name: string
  contains: string
  excludes: string
  enabled: boolean
}

const words = (s: string): string[] => s.split(/[\s,]+/).map((w) => w.trim()).filter(Boolean)
const ruleOf = (r: RuleDraft, i: number, t: T): RssRule => ({
  name: r.name.trim() || t('rss.ruleN', { n: i + 1 }),
  contains: words(r.contains),
  excludes: words(r.excludes),
  enabled: r.enabled
})
const draftRule = (r: RssRule): RuleDraft => ({ name: r.name, contains: r.contains.join(' '), excludes: r.excludes.join(' '), enabled: r.enabled })

export function feedState(f: RssFeedView, t: T, locale: string): string {
  if (f.lost) return t('rss.state.lost')
  if (f.failures > 0) return t('rss.state.failing', { count: f.failures })
  if (f.last_checked_unix) return t('rss.state.lastLook', { when: dateTime(f.last_checked_unix * 1000, locale) })
  return t('rss.state.notYet')
}

export function RssWindow(): JSX.Element {
  const { t, locale } = useI18n()
  const view = useCore()
  const ask = useConfirm()
  const toast = useToast()
  const [busy, run] = useRun()
  const [feeds, setFeeds] = useState<RssFeedView[] | null>(null)
  const [draft, setDraft] = useState<Draft | null>(null)
  const [preview, setPreview] = useState<{ id: number; items: RssItemView[] } | null>(null)

  const reload = useCallback(async () => setFeeds(await torrentTools.rssFeeds().catch(() => [])), [])
  usePoll(() => void reload(), 5000)

  const blank = (): Draft => ({ id: null, name: '', url: '', shownUrl: '', minutes: 30, enabled: true, auto: true, rules: [{ name: '', contains: '', excludes: '', enabled: true }], category: '', folder: '' })
  const edit = (f: RssFeedView): void =>
    setDraft({ id: f.id, name: f.name, url: '', shownUrl: f.display_url, minutes: f.every_minutes, enabled: f.enabled, auto: f.auto_download, rules: f.rules.map(draftRule), category: f.category ?? '', folder: f.destination_dir })
  const inputOf = (d: Draft): RssFeedInput => ({
    name: d.name.trim() || hostOf(d.url || d.shownUrl),
    url: d.url.trim(),
    every_minutes: d.minutes,
    enabled: d.enabled,
    auto_download: d.auto,
    rules: d.rules.filter((r) => words(r.contains).length || words(r.excludes).length).map((r, i) => ruleOf(r, i, t)),
    category: d.category || null,
    destination_dir: d.folder.trim()
  })
  const ready = !!draft && (draft.id !== null || /^https?:\/\//i.test(draft.url.trim())) && draft.minutes >= RSS_MIN_MINUTES && draft.minutes <= RSS_MAX_MINUTES
  const save = async (): Promise<void> => {
    if (!draft || !ready) return
    const ok = await run(() => (draft.id === null ? torrentTools.addRssFeed(inputOf(draft)) : torrentTools.updateRssFeed(draft.id, inputOf(draft))))
    if (ok) {
      setDraft(null)
      await reload()
    }
  }
  const check = async (f: RssFeedView): Promise<void> => {
    await run(async () => {
      const c = await torrentTools.checkRssFeed(f.id)
      toast(c.not_modified ? t('rss.checked.same') : t('rss.checked.result', { items: c.items, added: c.added.length }), 'ok')
      setPreview({ id: f.id, items: await torrentTools.rssPreview(f.id) })
    })
    await reload()
  }
  const show = async (f: RssFeedView): Promise<void> => {
    await run(async () => setPreview({ id: f.id, items: await torrentTools.rssPreview(f.id) }))
  }

  return (
    <Frame
      kind="rss"
      className="rss"
      onEnter={draft ? () => void save() : undefined}
      buttons={
        <>
          <button className="btn" onClick={() => setDraft(blank())} disabled={!!draft}>
            <Plus size={ICON.inline} aria-hidden="true" /> {t('rss.add')}
          </button>
          <span className="spacer" />
          <button className="btn btn-primary" onClick={() => void closeThisWindow()}>{t('common.close')}</button>
        </>
      }
    >
      <p className="opt-help">{t('rss.help')}</p>
      <div className="list-table grid-rss" role="table" aria-label={t('window.rss')} aria-busy={feeds === null}>
        <div className="lt-row lt-head" role="row">
          <span role="columnheader">{t('rss.enabled')}</span>
          <span role="columnheader">{t('rss.feed')}</span>
          <span role="columnheader">{t('rss.state')}</span>
          <span role="columnheader" />
        </div>
        {feeds !== null && feeds.length === 0 && <div className="lt-empty muted">{t('rss.none')}</div>}
        {(feeds ?? []).map((f) => (
          <div key={f.id} className={'lt-row' + (f.enabled ? '' : ' disabled')} role="row">
            <span role="cell">
              <input type="checkbox" aria-label={t('rss.enabled')} checked={f.enabled} disabled={busy} onChange={(e) => void run(() => torrentTools.updateRssFeed(f.id, { ...inputOfView(f), enabled: e.target.checked })).then(() => reload())} />
            </span>
            <span role="cell" className="truncate" title={f.display_url}>
              <button className="link-button" onClick={() => void show(f)}>{f.name}</button>
              <span className="muted small" dir="ltr"> · {f.display_url}</span>
            </span>
            <span role="cell" className={'truncate' + (f.failures || f.lost ? ' warn' : '')} title={f.last_error ?? undefined}>{feedState(f, t, locale)}</span>
            <span role="cell" className="lt-actions">
              <button className="btn btn-sm btn-ghost icon-only" aria-label={t('rss.checkNow')} title={t('rss.checkNow')} disabled={busy || f.lost} onClick={() => void check(f)}>
                <RefreshCw size={ICON.inline} />
              </button>
              <button className="btn btn-sm btn-ghost icon-only" aria-label={t('common.edit')} title={t('common.edit')} onClick={() => edit(f)}>
                <Pencil size={ICON.inline} />
              </button>
              <button
                className="btn btn-sm btn-ghost icon-only"
                aria-label={t('common.remove')}
                title={t('common.remove')}
                disabled={busy}
                onClick={() =>
                  void ask({
                    title: t('rss.removeTitle'),
                    body: t('rss.removeBody'),
                    tone: 'warn',
                    buttons: [{ label: t('common.cancel'), kind: 'secondary' }, { label: t('common.remove'), kind: 'danger' }],
                    cancelIndex: 0
                  }).then((i) => (i === 1 ? run(() => torrentTools.removeRssFeed(f.id)).then(() => reload()) : undefined))
                }
              >
                <Trash2 size={ICON.inline} />
              </button>
            </span>
          </div>
        ))}
      </div>

      {preview && (
        <div className="subform" role="group" aria-label={t('rss.items')}>
          <h3 className="sub-head">{t('rss.items')}</h3>
          {preview.items.length === 0 ? (
            <p className="opt-help">{t('rss.noItems')}</p>
          ) : (
            <div className="list-table grid-rss-items" role="table" aria-label={t('rss.items')}>
              {preview.items.map((it, i) => (
                <div key={i} className={'lt-row' + (it.seen ? ' muted' : '')} role="row">
                  <span role="cell" className="truncate" title={it.display_link}>{it.title || it.display_link}</span>
                  <span role="cell" className="muted small">{it.kind === 'page' ? t('rss.item.page') : it.matched_rule ? t('rss.item.matches', { rule: it.matched_rule }) : t('rss.item.noRule')}</span>
                  <span role="cell" className="lt-actions">
                    {it.kind !== 'page' && (
                      <button className="btn btn-sm" disabled={busy} onClick={() => void run(async () => {
                        await torrentTools.addRssItem(preview.id, i)
                        toast(t('rss.item.added'), 'ok')
                        setPreview({ id: preview.id, items: await torrentTools.rssPreview(preview.id) })
                      })}>
                        {it.seen ? t('rss.item.addAgain') : t('common.add')}
                      </button>
                    )}
                  </span>
                </div>
              ))}
            </div>
          )}
        </div>
      )}

      {draft && (
        <div className="subform" role="group" aria-label={draft.id === null ? t('rss.add') : t('common.edit')}>
          <div className="field-pair">
            <Field label={t('rss.name')} htmlFor="rss-name">
              <input id="rss-name" className="input" value={draft.name} onChange={(e) => setDraft({ ...draft, name: e.target.value })} />
            </Field>
            <Field label={t('rss.url')} htmlFor="rss-url" help={draft.id !== null ? t('rss.urlKeep') : t('rss.urlHelp')}>
              <input id="rss-url" className="input" dir="ltr" spellCheck={false} placeholder={draft.id !== null ? draft.shownUrl : 'https://'} value={draft.url} onChange={(e) => setDraft({ ...draft, url: e.target.value })} />
            </Field>
          </div>
          <div className="field-pair">
            <Field label={t('rss.every')} htmlFor="rss-every">
              <input id="rss-every" className="input narrow" type="number" min={RSS_MIN_MINUTES} max={RSS_MAX_MINUTES} value={draft.minutes} onChange={(e) => setDraft({ ...draft, minutes: Math.round(Number(e.target.value) || RSS_MIN_MINUTES) })} />
            </Field>
            <Field label={t('add.category')} htmlFor="rss-cat">
              <select id="rss-cat" className="input" value={draft.category} onChange={(e) => setDraft({ ...draft, category: e.target.value })}>
                <option value="">{t('add.categoryAuto')}</option>
                {view.categories.map((c) => (
                  <option key={c.id} value={c.id}>{categoryLabel(c, t)}</option>
                ))}
              </select>
            </Field>
            <Field label={t('rss.folder')} htmlFor="rss-folder">
              <div className="input-row">
                <input id="rss-folder" className="input" dir="ltr" placeholder={t('rss.folderDefault')} value={draft.folder} onChange={(e) => setDraft({ ...draft, folder: e.target.value })} />
                <button className="btn btn-sm icon-only" aria-label={t('common.browse')} title={t('common.browse')} onClick={() => void chooseFolder(draft.folder).then((f) => f && setDraft((d) => (d ? { ...d, folder: f } : d)))}>
                  <FolderOpen size={ICON.inline} />
                </button>
              </div>
            </Field>
          </div>
          <label className="check-row">
            <input type="checkbox" checked={draft.auto} onChange={(e) => setDraft({ ...draft, auto: e.target.checked })} />
            <span>
              {t('rss.auto')}
              <small>{t('rss.autoHelp')}</small>
            </span>
          </label>
          <h3 className="sub-head">{t('rss.rules')}</h3>
          <p className="opt-help">{t('rss.rulesHelp')}</p>
          {draft.rules.map((r, i) => (
            <div key={i} className="rule-row">
              <input type="checkbox" aria-label={t('rss.enabled')} checked={r.enabled} onChange={(e) => setDraft({ ...draft, rules: draft.rules.map((x, j) => (j === i ? { ...x, enabled: e.target.checked } : x)) })} />
              <input className="input" aria-label={t('rss.ruleName')} placeholder={t('rss.ruleN', { n: i + 1 })} value={r.name} onChange={(e) => setDraft({ ...draft, rules: draft.rules.map((x, j) => (j === i ? { ...x, name: e.target.value } : x)) })} />
              <input className="input" aria-label={t('rss.contains')} placeholder={t('rss.contains')} value={r.contains} onChange={(e) => setDraft({ ...draft, rules: draft.rules.map((x, j) => (j === i ? { ...x, contains: e.target.value } : x)) })} />
              <input className="input" aria-label={t('rss.excludes')} placeholder={t('rss.excludes')} value={r.excludes} onChange={(e) => setDraft({ ...draft, rules: draft.rules.map((x, j) => (j === i ? { ...x, excludes: e.target.value } : x)) })} />
              <button className="btn btn-sm btn-ghost icon-only" aria-label={t('common.remove')} title={t('common.remove')} onClick={() => setDraft({ ...draft, rules: draft.rules.filter((_, j) => j !== i) })}>
                <Trash2 size={ICON.inline} />
              </button>
            </div>
          ))}
          <button className="btn btn-sm" disabled={draft.rules.length >= 50} onClick={() => setDraft({ ...draft, rules: [...draft.rules, { name: '', contains: '', excludes: '', enabled: true }] })}>
            <Plus size={ICON.inline} aria-hidden="true" /> {t('rss.addRule')}
          </button>
          {(draft.minutes < RSS_MIN_MINUTES || draft.minutes > RSS_MAX_MINUTES) && <p className="opt-help warn">{t('rss.everyRange')}</p>}
          <div className="section-actions">
            <button className="btn" onClick={() => setDraft(null)}>{t('common.cancel')}</button>
            <button className="btn btn-primary" disabled={busy || !ready} onClick={() => void save()}>{t('common.save')}</button>
          </div>
        </div>
      )}
    </Frame>
  )
}

const hostOf = (url: string): string => {
  try {
    return new URL(url).host
  } catch {
    return url
  }
}

/** A feed as it is, for an update that changes one thing (its address kept). */
const inputOfView = (f: RssFeedView): RssFeedInput => ({
  name: f.name,
  url: '',
  every_minutes: f.every_minutes,
  enabled: f.enabled,
  auto_download: f.auto_download,
  rules: f.rules,
  category: f.category,
  destination_dir: f.destination_dir
})
