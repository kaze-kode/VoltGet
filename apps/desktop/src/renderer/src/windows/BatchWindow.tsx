// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Batch Download: many URLs at once, through the Core's `create_batch`.
 *
 * Before anything is created the list is previewed line by line — valid,
 * repeated in the list, already in VoltGet, not a URL — so the user sees the
 * summary first. The Core then decides each line itself and reports what it
 * did; those outcomes replace the preview.
 *
 * A list can be long — every link on a page, from the browser's "Download all
 * links" (ENG-085): each ready link has its own check box, Select All / None,
 * and a filter by text and by type; only the checked links that the filter
 * shows are added, and nothing is created until Download or Add Later. What
 * the browser sent with each of its links (its cookie, the page, its user
 * agent) goes with it, as with a single link in Add Download.
 *
 * "Expand ranges" (ENG-072) turns `[1-20]`, `[01-99]`, `[a-z]`, `[0-100:5]`
 * into the links they stand for; the preview is then the Core's own
 * (`preview_batch`), so the count shown is the count added.
 *
 * A line that is an HLS or DASH manifest becomes a stream download, exactly
 * as one pasted into Add Download does; the Core is told which lines those
 * are, because it never guesses what a URL is.
 */

import { memo, useCallback, useEffect, useMemo, useState } from 'react'
import { AlertTriangle, FileUp, FolderOpen } from 'lucide-react'
import { useI18n, type MessageKey } from '../i18n'
import { useCore } from '../app/context'
import { commandError } from '../app/errors'
import { categoryLabel, queueLabel } from '../model/downloads'
import { isStreamManifest } from '../model/transfer'
import { chooseFolder, closeThisWindow, currentWindow, importUrlFile, onWindowArgs } from '../tauri/native'
import { MAX_BATCH_ITEMS, powerApi, type BatchBrowserLink, type BatchItem, type BatchPreview, type InvalidReason } from '../tauri/power'
import type { CoreCategory } from '../tauri/power'
import { Field, Frame } from './Frame'
import { useCloseGuard } from '../ui/closeGuard'
import { ICON } from '../ui/icons'
import { PlaylistChooser } from './PlaylistChooser'

export type LineVerdict = 'ok' | 'stream' | 'repeat' | 'existing' | 'invalid' | 'blank'

/** The preview's verdict per line; the Core's own check is authoritative. */
export function previewLines(text: string, existing: ReadonlySet<string>): { line: number; url: string; verdict: LineVerdict }[] {
  const seen = new Set<string>()
  return text.split(/\r?\n/).map((raw, i) => {
    const url = raw.trim()
    if (!url) return { line: i + 1, url, verdict: 'blank' as const }
    let verdict: LineVerdict = 'ok'
    try {
      const u = new URL(url)
      if (!['http:', 'https:', 'ftp:', 'ftps:', 'ftpes:', 'mms:', 'mmsh:', 'mmst:'].includes(u.protocol)) verdict = 'invalid'
    } catch {
      verdict = 'invalid'
    }
    if (verdict === 'ok' && seen.has(url)) verdict = 'repeat'
    else if (verdict === 'ok' && existing.has(url)) verdict = 'existing'
    else if (verdict === 'ok' && isStreamManifest(url)) verdict = 'stream'
    seen.add(url)
    return { line: i + 1, url, verdict }
  })
}

/** Rows the preview lists: every line a batch may hold (ENG-085). */
export const PREVIEW_ROWS = MAX_BATCH_ITEMS

/** The category a link's file name says it is (by extension), or `other`. */
export function typeOfLink(url: string, categories: readonly CoreCategory[]): string {
  let name = ''
  try {
    name = decodeURIComponent(new URL(url).pathname.split('/').pop() ?? '')
  } catch {
    return 'other'
  }
  const dot = name.lastIndexOf('.')
  if (dot < 1) return 'other'
  const ext = name.slice(dot + 1).toLowerCase()
  return categories.find((c) => c.extensions.some((e) => e.toLowerCase() === ext))?.id ?? 'other'
}

const VERDICT: Record<Exclude<LineVerdict, 'blank'>, MessageKey> = {
  ok: 'batch.verdict.ok',
  stream: 'batch.verdict.stream',
  repeat: 'batch.verdict.repeat',
  existing: 'batch.verdict.existing',
  invalid: 'batch.verdict.invalid'
}

const REASON: Record<InvalidReason, MessageKey> = {
  not_a_url: 'batch.reason.notAUrl',
  unsupported_scheme: 'batch.reason.unsupportedScheme',
  contains_credentials: 'batch.reason.containsCredentials',
  too_long: 'batch.reason.tooLong',
  too_many: 'batch.reason.tooMany'
}

interface BatchArgs {
  text?: string
  /** Links from the browser, with what it sent with each. */
  links?: BatchBrowserLink[]
  /** A playlist's or channel's page: choose its videos (ENG-083). */
  playlist?: string
}

const args = (): BatchArgs => (currentWindow().args as BatchArgs | null) ?? {}

const addable = (v: LineVerdict): boolean => v === 'ok' || v === 'stream'

/**
 * One previewed link. Memoised: a page's thousand links stay responsive
 * while the user types a filter or ticks a box, because only the rows that
 * changed render again.
 */
const PreviewRow = memo(function PreviewRow({
  line,
  url,
  verdict,
  checked,
  onToggle,
  label
}: {
  line: number
  url: string
  verdict: Exclude<LineVerdict, 'blank'>
  checked: boolean
  onToggle: (url: string, on: boolean) => void
  label: string
}): JSX.Element {
  return (
    <div className={'lt-row ' + verdict} role="row">
      <span className="num muted" role="cell">
        {addable(verdict) ? <input type="checkbox" aria-label={url} checked={checked} onChange={(e) => onToggle(url, e.target.checked)} /> : line}
      </span>
      <span className="truncate" dir="ltr" role="cell" title={url}>{url}</span>
      <span role="cell" className="lt-verdict">{label}</span>
    </div>
  )
})

/**
 * Add several downloads at once: a list of links (typed, imported, or a
 * page's links from the browser), or the videos of a playlist or channel
 * (ENG-083).
 */
export function BatchWindow(): JSX.Element {
  const [playlist, setPlaylist] = useState<string | null>(() => args().playlist ?? null)
  useEffect(() => {
    let off: (() => void) | undefined
    void onWindowArgs((a) => {
      const next = (a as BatchArgs | null) ?? {}
      if (next.playlist) setPlaylist(next.playlist)
    }).then((u) => (off = u))
    return () => off?.()
  }, [])
  return playlist !== null ? <PlaylistChooser initialUrl={playlist} onLinks={() => setPlaylist(null)} /> : <BatchList onPlaylist={() => setPlaylist('')} />
}

function BatchList({ onPlaylist }: { onPlaylist: () => void }): JSX.Element {
  const { t } = useI18n()
  const view = useCore()
  const [text, setText] = useState(() => args().text ?? '')
  const [links, setLinks] = useState<BatchBrowserLink[]>(() => args().links ?? [])
  const [dir, setDir] = useState('')
  const [queue, setQueue] = useState(1)
  const [category, setCategory] = useState('')
  const [busy, setBusy] = useState(false)
  const [result, setResult] = useState<BatchItem[] | null>(null)
  const [error, setError] = useState<{ text: string; detail: string } | null>(null)
  // Links the user unchecked, by address.
  const [unchecked, setUnchecked] = useState<ReadonlySet<string>>(new Set())
  const [filter, setFilter] = useState('')
  const [type, setType] = useState('')
  const [patterns, setPatterns] = useState(false)
  const [corePreview, setCorePreview] = useState<BatchPreview | null>(null)
  // A list not yet added is a draft: Escape or × asks before losing it (GUI-012).
  useCloseGuard(result === null && !busy && !!text.trim())

  useEffect(() => {
    let off: (() => void) | undefined
    void onWindowArgs((a) => {
      const next = (a as BatchArgs | null) ?? {}
      if (next.text) {
        setText((cur) => (cur.trim() ? `${cur.trimEnd()}\n${next.text}` : (next.text as string)))
        setResult(null)
      }
      if (next.links?.length) setLinks((cur) => [...cur, ...(next.links as BatchBrowserLink[])])
    }).then((u) => (off = u))
    return () => off?.()
  }, [])

  // Ranges expanded: the Core's own preview, asked once typing settles.
  useEffect(() => {
    if (!patterns || !text.trim()) {
      setCorePreview(null)
      return
    }
    let live = true
    const h = window.setTimeout(() => {
      void powerApi
        .previewBatch(text, true)
        .then((p) => live && setCorePreview(p))
        .catch(() => live && setCorePreview(null))
    }, 300)
    return () => {
      live = false
      window.clearTimeout(h)
    }
  }, [patterns, text])

  const existing = useMemo(() => new Set(view.downloads.map((d) => d.url)), [view.downloads])
  const lines = useMemo(() => previewLines(text, existing).filter((l) => l.verdict !== 'blank'), [text, existing])
  const needle = filter.trim().toLowerCase()
  const shown = useMemo(
    () => lines.filter((l) => (!needle || l.url.toLowerCase().includes(needle)) && (!type || typeOfLink(l.url, view.categories) === type)),
    [lines, needle, type, view.categories]
  )
  const chosen = shown.filter((l) => addable(l.verdict) && !unchecked.has(l.url))
  const hidden = lines.filter((l) => addable(l.verdict) && !unchecked.has(l.url)).length - chosen.length
  const count = patterns ? (corePreview?.new ?? 0) : chosen.length
  const tooMany = patterns ? false : lines.length > MAX_BATCH_ITEMS
  const fromBrowser = links.length > 0
  const types = useMemo(() => {
    const ids = new Set(lines.map((l) => typeOfLink(l.url, view.categories)))
    return view.categories.filter((c) => ids.has(c.id))
  }, [lines, view.categories])

  const toggle = useCallback((url: string, on: boolean) => {
    setUnchecked((cur) => {
      const next = new Set(cur)
      if (on) next.delete(url)
      else next.add(url)
      return next
    })
  }, [])

  const setAll = (on: boolean): void => {
    const next = new Set(unchecked)
    for (const l of shown) if (addable(l.verdict)) (on ? next.delete(l.url) : next.add(l.url))
    setUnchecked(next)
  }

  const submit = async (start: boolean): Promise<void> => {
    if (!count || busy || tooMany) return
    setBusy(true)
    setError(null)
    try {
      const base = { destination_dir: dir.trim(), queue, category: category || null, start, browser: links }
      const r = patterns
        ? await powerApi.createBatch({ ...base, text, patterns: true, stream_lines: [] })
        : await powerApi.createBatch({
            ...base,
            // Only what is checked and shown: what the user sees is what is added.
            text: chosen.map((l) => l.url).join('\n'),
            stream_lines: chosen.flatMap((l, i) => (l.verdict === 'stream' ? [i + 1] : []))
          })
      setResult(r.items)
    } catch (e) {
      setError(commandError(e, t))
    } finally {
      setBusy(false)
    }
  }

  const added = result?.filter((r) => r.outcome === 'added').length ?? 0
  return (
    <Frame
      kind="batch"
      className="batch"
      buttons={
        result ? (
          <>
            <button className="btn" onClick={() => { setResult(null); setText(''); setLinks([]); setUnchecked(new Set()) }}>{t('batch.addMore')}</button>
            <span className="spacer" />
            <button className="btn btn-primary" onClick={() => void closeThisWindow()}>{t('common.close')}</button>
          </>
        ) : (
          <>
            <button className="btn" onClick={() => void closeThisWindow()}>{t('common.cancel')}</button>
            <span className="spacer" />
            <button className="btn" disabled={!count || busy || tooMany} onClick={() => void submit(false)}>{t('batch.addLater', { count })}</button>
            <button className="btn btn-primary" disabled={!count || busy || tooMany} onClick={() => void submit(true)}>{t('batch.addNow', { count })}</button>
          </>
        )
      }
    >
      {result ? (
        <>
          <p className="summary">{t('batch.resultSummary', { added, total: result.length })}</p>
          <div className="list-table" role="table" aria-label={t('batch.results')}>
            {result.map((r, i) => (
              <div key={i} className={'lt-row ' + r.outcome} role="row">
                {/* The Core's duplicate verdict carries the earlier line's number; show the position. */}
                <span className="num muted" role="cell">{i + 1}</span>
                <span className="truncate" dir="ltr" role="cell" title={r.url}>{r.url}</span>
                <span role="cell" className="lt-verdict">
                  {r.outcome === 'added'
                    ? t('batch.outcome.added')
                    : r.outcome === 'duplicate_line'
                      ? t('batch.outcome.duplicateLine')
                      : r.outcome === 'already_added'
                        ? t('batch.outcome.alreadyAdded')
                        : r.outcome === 'invalid'
                          ? t(REASON[r.reason])
                          : t('batch.outcome.failed')}
                </span>
              </div>
            ))}
          </div>
        </>
      ) : (
        <>
          {fromBrowser && <p className="small muted" role="note">{t('batch.fromBrowser')}</p>}
          <div className="batch-head">
            <label htmlFor="batch-text" className="field-label">{t('batch.urls')}</label>
            <button className="btn btn-sm" onClick={() => void importUrlFile().then((s) => s && setText((cur) => (cur.trim() ? `${cur.trimEnd()}\n${s}` : s)))}>
              <FileUp size={ICON.inline} aria-hidden="true" /> {t('batch.import')}
            </button>
            <button className="btn btn-sm" onClick={onPlaylist}>
              {t('playlist.open')}
            </button>
          </div>
          <textarea id="batch-text" autoFocus={!fromBrowser} className="input urls" dir="ltr" spellCheck={false} value={text} placeholder={t('batch.placeholder')} onChange={(e) => setText(e.target.value)} />
          <label className="check-row">
            <input type="checkbox" checked={patterns} onChange={(e) => setPatterns(e.target.checked)} />
            <span>{t('batch.patterns')}</span>
          </label>
          {patterns ? (
            corePreview && (
              <>
                <div className="list-table preview" role="table" aria-label={t('batch.preview')}>
                  {corePreview.items.map((r, i) => (
                    <div key={i} className={'lt-row ' + (r.outcome === 'added' ? 'ok' : r.outcome === 'invalid' ? 'invalid' : 'repeat')} role="row">
                      <span className="num muted" role="cell">{r.line}</span>
                      <span className="truncate" dir="ltr" role="cell" title={r.url}>{r.url}</span>
                      <span role="cell" className="lt-verdict">
                        {r.outcome === 'added' ? t('batch.verdict.ok') : r.outcome === 'invalid' ? t(REASON[r.reason]) : t('batch.verdict.repeat')}
                      </span>
                    </div>
                  ))}
                </div>
                <p className="summary muted" aria-live="polite">
                  {t('batch.patternsSummary', { count: corePreview.new, duplicates: corePreview.duplicates, invalid: corePreview.invalid })}
                </p>
              </>
            )
          ) : (
            lines.length > 0 && (
              <>
                <div className="batch-tools">
                  <Field label={t('batch.filter')} htmlFor="batch-filter">
                    <input id="batch-filter" className="input" dir="ltr" value={filter} onChange={(e) => setFilter(e.target.value)} />
                  </Field>
                  <Field label={t('batch.type')} htmlFor="batch-type">
                    <select id="batch-type" className="input" value={type} onChange={(e) => setType(e.target.value)}>
                      <option value="">{t('batch.typeAll')}</option>
                      {types.map((c) => (
                        <option key={c.id} value={c.id}>{categoryLabel(c, t)}</option>
                      ))}
                    </select>
                  </Field>
                  <button className="btn btn-sm" onClick={() => setAll(true)}>{t('batch.selectAll')}</button>
                  <button className="btn btn-sm" onClick={() => setAll(false)}>{t('batch.selectNone')}</button>
                </div>
                {/* Over a batch's limit nothing can be added: the count says so, without the rows. */}
                {!tooMany && (
                  <div className="list-table preview" role="table" aria-label={t('batch.preview')}>
                    {shown.slice(0, PREVIEW_ROWS).map((l) => (
                      <PreviewRow
                        key={l.line}
                        line={l.line}
                        url={l.url}
                        verdict={l.verdict as Exclude<LineVerdict, 'blank'>}
                        checked={!unchecked.has(l.url)}
                        onToggle={toggle}
                        label={t(VERDICT[l.verdict as Exclude<LineVerdict, 'blank'>])}
                      />
                    ))}
                  </div>
                )}
                <p className="summary muted" aria-live="polite">
                  {tooMany ? t('batch.tooMany', { max: MAX_BATCH_ITEMS }) : t('batch.previewSummary', { count, total: lines.length })}
                  {hidden > 0 && <> {t('batch.hidden', { count: hidden })}</>}
                </p>
              </>
            )
          )}
          <Field label={t('add.saveTo')} htmlFor="batch-dir">
            <div className="input-row">
              <input id="batch-dir" className="input" dir="ltr" value={dir} placeholder={view.defaultDir} onChange={(e) => setDir(e.target.value)} />
              <button className="btn" onClick={() => void chooseFolder(dir || view.defaultDir).then((p) => p && setDir(p))}>
                <FolderOpen size={ICON.inline} aria-hidden="true" /> {t('common.browse')}
              </button>
            </div>
          </Field>
          <div className="field-pair">
            <Field label={t('add.category')} htmlFor="batch-cat">
              <select id="batch-cat" className="input" value={category} onChange={(e) => setCategory(e.target.value)}>
                <option value="">{t('add.categoryAuto')}</option>
                {view.categories.map((c) => (
                  <option key={c.id} value={c.id}>{categoryLabel(c, t)}</option>
                ))}
              </select>
            </Field>
            <Field label={t('add.queue')} htmlFor="batch-queue">
              <select id="batch-queue" className="input" value={queue} onChange={(e) => setQueue(Number(e.target.value))}>
                {view.queues.map((q) => (
                  <option key={q.id} value={q.id}>{queueLabel(q, t)}</option>
                ))}
              </select>
            </Field>
          </div>
        </>
      )}
      {error && (
        <div className="notice error" title={error.detail} role="alert">
          <AlertTriangle size={ICON.inline} aria-hidden="true" />
          <span>{error.text}</span>
        </div>
      )}
    </Frame>
  )
}
