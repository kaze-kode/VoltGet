// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Properties' torrent tools added after the first torrent release: health
 * and the piece map, copying and exporting it, its own peer limits and super
 * seeding, renaming a file and moving its data. Each reads or asks the Core;
 * nothing here decides a rule.
 */

import { useCallback, useEffect, useRef, useState, type ReactNode } from 'react'
import { Check, Copy, FileOutput, FolderInput, Pencil, X } from 'lucide-react'
import type { MessageKey, T } from '../i18n'
import { bytes, duration, percent, rate, ratio } from '../i18n/format'
import { openTool } from '../app/windows'
import { commandError } from '../app/errors'
import { isRunning, shareRatio } from '../model/downloads'
import { allows, STATUS, statusOf } from '../model/status'
import { DEFAULT_SEED_POLICY, type SeedMode } from '../tauri/power'
import { torrentApi } from '../tauri/torrent'
import type { CoreView } from '../tauri/store'
import { ACTION_ICON, FIGURE_ICON, Glyph, ICON, STATUS_ICON } from '../ui/icons'
import type { CoreDetails, CoreTorrentFile } from '../tauri/contract'
import { copyText } from '../tauri/clipboard'
import { chooseFolder } from '../tauri/native'
import type { DownloadItem } from '../tauri/store'
import { torrentTools, type PieceCell, type TorrentHealth, type TorrentPieceMap } from '../tauri/torrentTools'
import { useConfirm } from '../ui/ConfirmDialog'
import { useToast } from '../ui/Toasts'
import { pollWhileShown } from '../ui/usePoll'
import { Field } from './Frame'

/** The cells the piece map is drawn in at most. */
export const MAP_CELLS = 256

const live = (d: DownloadItem): boolean => isRunning(d) || statusOf(d) === 'seeding'

/** A cell's look, from what its pieces are: one class, the most telling. */
export function cellClass(c: PieceCell): string {
  const total = c.verified + c.downloading + c.missing + c.unavailable + c.skipped
  if (total === 0) return 'pm-cell'
  if (c.unavailable > 0) return 'pm-cell pm-unavailable'
  if (c.downloading > 0) return 'pm-cell pm-downloading'
  if (c.verified === total) return 'pm-cell pm-verified'
  if (c.skipped === total) return 'pm-cell pm-skipped'
  if (c.verified > 0) return 'pm-cell pm-partial'
  return 'pm-cell pm-missing'
}

/** Health and the piece map, read every two seconds while it runs. */
export function HealthTab({ d, t, locale }: { d: DownloadItem; t: T; locale: string }): JSX.Element {
  const [health, setHealth] = useState<TorrentHealth | null>(null)
  const [map, setMap] = useState<TorrentPieceMap | null>(null)
  const running = live(d)
  useEffect(() => {
    if (!running) {
      setHealth(null)
      setMap(null)
      return
    }
    let open = true
    const read = (): void => {
      void torrentTools.health(d.id).then((h) => open && setHealth(h)).catch(() => open && setHealth(null))
      void torrentTools.pieceMap(d.id, MAP_CELLS).then((m) => open && setMap(m)).catch(() => open && setMap(null))
    }
    const stop = pollWhileShown(read, 2000)
    return () => {
      open = false
      stop()
    }
  }, [running, d.id])
  if (!running) return <p className="opt-help">{t('torrent.health.idle')}</p>
  if (!health || !map) return <p className="opt-help">{t('torrent.health.waiting')}</p>
  const copies = (health.distributed_copies_milli / 1000).toLocaleString(locale, { maximumFractionDigits: 2 })
  const reported =
    health.reported_seeds === null && health.reported_peers === null
      ? t('torrent.health.reportedNone')
      : t('torrent.health.reportedCounts', { seeds: health.reported_seeds ?? 0, peers: health.reported_peers ?? 0 })
  return (
    <>
      <p className={'health-verdict health-' + health.verdict} role="status">{t(`torrent.health.verdict.${health.verdict}`)}</p>
      <table className="kv-table">
        <tbody>
          <tr>
            <th scope="row">{t('torrent.health.connected')}</th>
            <td>{t('torrent.health.connectedCounts', { seeds: health.seeds_connected, peers: health.peers_connected })}</td>
          </tr>
          <tr>
            <th scope="row">{t('torrent.health.copies')}</th>
            <td dir="ltr">{copies}</td>
          </tr>
          <tr>
            <th scope="row">{t('torrent.health.missing')}</th>
            <td>{t('torrent.health.missingCounts', { missing: health.missing_pieces, unavailable: health.unavailable_pieces })}</td>
          </tr>
          <tr>
            <th scope="row">{t('torrent.health.reported')}</th>
            <td>{reported}</td>
          </tr>
        </tbody>
      </table>
      <h3 className="sub-head">{t('torrent.map.title')}</h3>
      <div className="piece-map" role="img" aria-label={t('torrent.map.label', { pieces: map.pieces, verified: map.totals.verified })}>
        {map.cells.map((c, i) => (
          <span key={i} className={cellClass(c)} />
        ))}
      </div>
      <ul className="pm-legend" aria-hidden="true">
        {(['verified', 'partial', 'downloading', 'missing', 'unavailable', 'skipped'] as const).map((k) => (
          <li key={k}>
            <span className={'pm-cell pm-' + k} /> {t(`torrent.map.${k}`)}
          </li>
        ))}
      </ul>
      <p className="opt-help">
        {t('torrent.map.totals', {
          verified: percent(map.pieces ? map.totals.verified / map.pieces : 0, locale),
          pieces: map.pieces
        })}
      </p>
      {health.unavailable_pieces > 0 && <p className="opt-help warn">{t('torrent.health.stuck', { count: health.unavailable_pieces })}</p>}
    </>
  )
}

/** Copy its magnet link or identities, export its .torrent. */
export function ShareActions({ d, t }: { d: DownloadItem; t: T }): JSX.Element {
  const toast = useToast()
  const ask = useConfirm()
  const [busy, setBusy] = useState(false)
  const [ids, setIds] = useState<{ v1: string | null; v2: string | null } | null>(null)
  useEffect(() => {
    void torrentTools.identities(d.id).then(setIds).catch(() => setIds(null))
  }, [d.id])
  const act = async (work: () => Promise<void>): Promise<void> => {
    setBusy(true)
    try {
      await work()
    } catch (e) {
      const x = commandError(e, t)
      toast(x.text, 'warn', undefined, x.detail)
    } finally {
      setBusy(false)
    }
  }
  const copyLink = (withSecrets: boolean): Promise<void> =>
    act(async () => {
      const got = await torrentTools.link(d.id, withSecrets)
      await copyText(got.link)
      toast(got.omitted ? t('torrent.share.copiedWithout', { count: got.omitted }) : t('torrent.share.copied'), 'ok')
    })
  const copyWithSecrets = async (): Promise<void> => {
    const i = await ask({
      title: t('torrent.share.secretsTitle'),
      body: t('torrent.share.secretsBody'),
      tone: 'warn',
      buttons: [{ label: t('common.cancel'), kind: 'secondary' }, { label: t('torrent.share.secretsCopy'), kind: 'danger' }],
      cancelIndex: 0
    })
    if (i === 1) await copyLink(true)
  }
  const exportFile = (): Promise<void> =>
    act(async () => {
      const done = await torrentTools.exportFile(d.id, d.name || 'torrent')
      if (!done) return
      toast(
        done.private ? t('torrent.share.exportedPrivate') : done.omitted ? t('torrent.share.exportedWithout', { count: done.omitted }) : t('torrent.share.exported'),
        'ok',
        undefined,
        done.path
      )
    })
  const copyHash = (hash: string): Promise<void> => act(async () => {
    await copyText(hash)
    toast(t('torrent.share.hashCopied'), 'ok')
  })
  return (
    <div className="section-actions wrap" role="group" aria-label={t('torrent.share.title')}>
      <button className="btn btn-sm" disabled={busy} onClick={() => void copyLink(false)}>
        <Copy size={ICON.inline} aria-hidden="true" /> {t('torrent.share.copyMagnet')}
      </button>
      <button className="btn btn-sm btn-ghost" disabled={busy} onClick={() => void copyWithSecrets()}>
        {t('torrent.share.copyWithSecrets')}
      </button>
      {ids?.v1 && (
        <button className="btn btn-sm btn-ghost" disabled={busy} onClick={() => void copyHash(ids.v1 ?? '')}>
          {t('torrent.share.copyV1')}
        </button>
      )}
      {ids?.v2 && (
        <button className="btn btn-sm btn-ghost" disabled={busy} onClick={() => void copyHash(ids.v2 ?? '')}>
          {t('torrent.share.copyV2')}
        </button>
      )}
      <button className="btn btn-sm" disabled={busy} onClick={() => void exportFile()}>
        <FileOutput size={ICON.inline} aria-hidden="true" /> {t('torrent.share.export')}
      </button>
    </div>
  )
}

/** A whole number at least `min`, or empty (none of its own). */
function parseLimit(text: string, min: number): number | null | 'bad' {
  const s = text.trim()
  if (s === '') return null
  const n = Number(s)
  return Number.isInteger(n) && n >= min && n <= 65535 ? n : 'bad'
}

/** Its own connection limit and upload slots, and super seeding. */
export function PeerLimits({ d, details, t }: { d: DownloadItem; details: CoreDetails | null; t: T }): JSX.Element {
  const toast = useToast()
  const tor = details?.torrent
  const [conns, setConns] = useState(String(tor?.max_connections ?? ''))
  const [slots, setSlots] = useState(String(tor?.max_uploads ?? ''))
  useEffect(() => setConns(String(tor?.max_connections ?? '')), [tor?.max_connections])
  useEffect(() => setSlots(String(tor?.max_uploads ?? '')), [tor?.max_uploads])
  const save = (): void => {
    const c = parseLimit(conns, 2)
    const s = parseLimit(slots, 1)
    if (c === 'bad' || s === 'bad') {
      toast(t('torrent.limits.invalid'), 'warn')
      return
    }
    if (c === (tor?.max_connections ?? null) && s === (tor?.max_uploads ?? null)) return
    void torrentTools.setPeerLimits(d.id, c, s).catch((e) => {
      const x = commandError(e, t)
      toast(x.text, 'warn', undefined, x.detail)
    })
  }
  const finished = d.state === 'completed'
  return (
    <>
      <div className="field-pair">
        <Field label={t('torrent.limits.connections')} htmlFor="tor-conns" help={t('torrent.limits.connectionsHelp')}>
          <input id="tor-conns" className="input narrow" type="number" dir="ltr" min={2} max={65535} placeholder={t('torrent.limits.shared')} value={conns} onChange={(e) => setConns(e.target.value)} onBlur={save} />
        </Field>
        <Field label={t('torrent.limits.slots')} htmlFor="tor-slots" help={t('torrent.limits.slotsHelp')}>
          <input id="tor-slots" className="input narrow" type="number" dir="ltr" min={1} max={65535} placeholder={t('torrent.limits.shared')} value={slots} onChange={(e) => setSlots(e.target.value)} onBlur={save} />
        </Field>
      </div>
      {finished && (
        <label className="check-row">
          <input
            type="checkbox"
            checked={tor?.super_seeding ?? false}
            onChange={(e) =>
              void torrentTools.setSuperSeeding(d.id, e.target.checked).catch((err) => {
                const x = commandError(err, t)
                toast(x.text, 'warn', undefined, x.detail)
              })
            }
          />
          <span>
            {t('torrent.superSeeding')}
            <small>{t('torrent.superSeedingHelp')}</small>
          </span>
        </label>
      )}
    </>
  )
}

/** Rename one file of the torrent: its path below the torrent's folder. */
/**
 * A file's name in the list, with a button to rename it: its path below the
 * torrent's folder. Renamed, the torrent's own name is in the tooltip.
 */
export function RenameFile({ d, file, t, onDone }: { d: DownloadItem; file: CoreTorrentFile & { original_path?: string | null }; t: T; onDone: () => void }): JSX.Element {
  const toast = useToast()
  const [draft, setDraft] = useState<string | null>(null)
  const [busy, setBusy] = useState(false)
  const save = useCallback(async (): Promise<void> => {
    if (draft === null || draft === file.path) {
      setDraft(null)
      return
    }
    setBusy(true)
    try {
      await torrentTools.rename(d.id, file.index, draft)
      setDraft(null)
      onDone()
    } catch (e) {
      const x = commandError(e, t)
      toast(x.text, 'warn', undefined, x.detail)
    } finally {
      setBusy(false)
    }
  }, [d.id, draft, file.index, file.path, onDone, t, toast])
  if (draft === null) {
    const title = file.original_path ? `${file.path}\n${t('torrent.rename.was', { name: file.original_path })}` : file.path
    return (
      <>
        <span className="truncate" dir="ltr" title={title}>{file.path}</span>
        <button
          className="btn btn-sm btn-ghost icon-only rename-btn"
          aria-label={t('torrent.rename.of', { file: file.path })}
          title={t('torrent.rename.title')}
          onClick={(e) => {
            e.preventDefault()
            setDraft(file.path)
          }}
        >
          <Pencil size={ICON.inline} />
        </button>
      </>
    )
  }
  return (
    <span className="input-row rename-row">
      <input
        className="input"
        dir="ltr"
        spellCheck={false}
        autoFocus
        aria-label={t('torrent.rename.newName', { file: file.path })}
        value={draft}
        disabled={busy}
        onChange={(e) => setDraft(e.target.value)}
        onKeyDown={(e) => {
          // The rename's own keys: they end the rename, not the window
          // (Frame's Escape closes Properties; GUI-054).
          if (e.key === 'Enter' || e.key === 'Escape') e.stopPropagation()
          if (e.key === 'Enter') void save()
          if (e.key === 'Escape') setDraft(null)
        }}
      />
      <button className="btn btn-sm icon-only" aria-label={t('common.save')} title={t('common.save')} disabled={busy} onClick={() => void save()}>
        <Check size={ICON.inline} />
      </button>
      <button className="btn btn-sm btn-ghost icon-only" aria-label={t('common.cancel')} title={t('common.cancel')} disabled={busy} onClick={() => setDraft(null)}>
        <X size={ICON.inline} />
      </button>
    </span>
  )
}

/** Move its data (the torrent's folder, or its one file) to another folder. */
export function MoveData({ d, t, reload }: { d: DownloadItem; t: T; reload?: () => void }): JSX.Element {
  const toast = useToast()
  const ask = useConfirm()
  const [busy, setBusy] = useState(false)
  // Cancel asked while the move runs (GUI-059): the Core stops it between
  // files and moves everything back.
  const cancelled = useRef(false)
  const move = async (): Promise<void> => {
    const folder = await chooseFolder()
    if (!folder) return
    const i = await ask({
      title: t('torrent.move.title'),
      body: t('torrent.move.body'),
      detail: folder,
      tone: 'info',
      buttons: [{ label: t('common.cancel'), kind: 'secondary' }, { label: t('torrent.move.confirm'), kind: 'primary' }],
      cancelIndex: 0
    })
    if (i !== 1) return
    setBusy(true)
    cancelled.current = false
    try {
      await torrentTools.moveData(d.id, folder)
      toast(t('torrent.move.done'), 'ok', undefined, folder)
      reload?.()
    } catch (e) {
      // A cancelled move is said by its Cancel, not as a failure.
      if (!cancelled.current) {
        const x = commandError(e, t)
        toast(x.text, 'warn', undefined, x.detail)
      }
    } finally {
      setBusy(false)
    }
  }
  const cancel = async (): Promise<void> => {
    cancelled.current = true
    try {
      await torrentTools.cancelMove(d.id)
      toast(t('torrent.move.cancelled'), 'info')
      reload?.()
    } catch (e) {
      // It finished first: the move stands, and its own toast says so.
      cancelled.current = false
      const x = commandError(e, t)
      toast(x.text, 'warn', undefined, x.detail)
    }
  }
  return (
    <span className="section-actions start">
      <button className="btn btn-sm" disabled={busy} onClick={() => void move()}>
        <FolderInput size={ICON.inline} aria-hidden="true" /> {busy ? t('torrent.move.moving') : t('torrent.move.button')}
      </button>
      {busy && (
        <button className="btn btn-sm btn-ghost" aria-label={`${t('common.cancel')}: ${t('torrent.move.button')}`} onClick={() => void cancel()}>
          {t('common.cancel')}
        </button>
      )}
    </span>
  )
}

/**
 * Piece verification, said as what it is: always on, never a control —
 * the engine checks every piece against the torrent's own hashes before it
 * counts. Beside it, Check Files Again: a full recheck of what is on disk,
 * the Core's own command (`recheck_torrent`), offered where the status
 * allows it (paused, failed, finished) and saying why it waits otherwise.
 */
export function Verification({ d, t }: { d: DownloadItem; t: T }): JSX.Element {
  const toast = useToast()
  const [busy, setBusy] = useState(false)
  const can = allows(d, 'recheck')
  const recheck = async (): Promise<void> => {
    setBusy(true)
    try {
      await torrentApi.recheck(d.id)
    } catch (e) {
      const x = commandError(e, t)
      toast(x.text, 'warn', undefined, x.detail)
    } finally {
      setBusy(false)
    }
  }
  return (
    <div className="props-verify">
      <span className="props-verify-icon" aria-hidden="true">
        <Glyph icon={STATUS_ICON.verified} size={ICON.control} />
      </span>
      <div className="props-verify-text">
        <strong>{t('props.verify.title')}</strong>
        <span className="opt-help">{t('props.verify.help')}</span>
      </div>
      <button type="button" className="btn btn-sm" disabled={!can || busy} aria-busy={busy} title={can ? undefined : t('props.recheck.help')} onClick={() => void recheck()}>
        <Glyph icon={ACTION_ICON.recheck} size={ICON.inline} />
        {t('menu.recheck')}
      </button>
    </div>
  )
}

/** The rule a torrent follows when it finishes, as one line: its category's, or the one for every torrent. */
function seedRule(policy: { mode: SeedMode; ratio: number; minutes: number }, t: T, locale: string): string {
  const mode = t(SEED_MODE_LABEL[policy.mode])
  if (policy.mode === 'ratio') return `${mode} · ${ratio(policy.ratio, locale)}`
  if (policy.mode === 'time') return `${mode} · ${duration(policy.minutes * 60, t, locale)}`
  return mode
}

const SEED_MODE_LABEL: Readonly<Record<SeedMode, MessageKey>> = {
  stop: 'options.torrents.mode.stop',
  ratio: 'options.torrents.mode.ratio',
  time: 'options.torrents.mode.time',
  forever: 'options.torrents.mode.forever'
}

/**
 * Seeding: what the torrent has given back and is giving now, the rule it
 * follows when it finishes (its category's over the one for every torrent;
 * rules are set in Options, not per download, so this says where), and
 * Seed or Stop Seeding where the status allows them. Nothing here is
 * computed beyond the share ratio every surface shows.
 */
export function SeedingTab({ d, view, t, locale }: { d: DownloadItem; view: CoreView; t: T; locale: string }): JSX.Element {
  const toast = useToast()
  const [busy, setBusy] = useState(false)
  const tor = d.torrent
  const category = view.categories.find((c) => c.id === d.categoryId)
  const own = category?.torrent?.seed_mode ? category.torrent : null
  const global = view.settings.seeding ?? DEFAULT_SEED_POLICY
  const policy = own ? { mode: own.seed_mode!, ratio: (own.seed_ratio_x100 ?? Math.round(global.ratio * 100)) / 100, minutes: own.seed_minutes ?? global.minutes } : global
  const running = statusOf(d) === 'seeding'
  const act = async (f: () => Promise<void>): Promise<void> => {
    setBusy(true)
    try {
      await f()
    } catch (e) {
      const x = commandError(e, t)
      toast(x.text, 'warn', undefined, x.detail)
    } finally {
      setBusy(false)
    }
  }
  const rows: [string, ReactNode][] = [
    [t('column.status'), t(STATUS[statusOf(d)].label)],
    [t('progress.upload'), <span key="u" className="num" dir="ltr">{running && tor ? rate(tor.upload_bps, locale) : '—'}</span>],
    [t('torrent.uploaded'), <span key="b" className="num" dir="ltr">{bytes(tor?.uploaded_bytes ?? 0, locale)}</span>],
    [t('torrent.ratio'), <span key="r" className="num" dir="ltr">{ratio(shareRatio(d), locale)}</span>],
    [t('torrent.seeded'), tor?.seeded_secs ? duration(tor.seeded_secs, t, locale) : '—'],
    [t('props.seed.rule'), seedRule(policy, t, locale)],
    ['', <span key="f" className="opt-help">{own && category ? t('props.seed.ruleCategory', { name: category.name }) : t('props.seed.ruleGlobal')}</span>]
  ]
  return (
    <>
      <table className="kv-table">
        <tbody>
          {rows.map(([k, v], i) => (
            <tr key={i}>
              <th scope="row">{k}</th>
              <td>{v}</td>
            </tr>
          ))}
        </tbody>
      </table>
      <div className="section-actions start">
        {allows(d, 'seed') && (
          <button type="button" className="btn" disabled={busy} onClick={() => void act(() => torrentApi.seed(d.id))}>
            <Glyph icon={FIGURE_ICON.upload} size={ICON.inline} />
            {t('menu.seed')}
          </button>
        )}
        {allows(d, 'stopSeeding') && (
          <button type="button" className="btn" disabled={busy} onClick={() => void act(() => torrentApi.stopSeeding(d.id))}>
            <Glyph icon={ACTION_ICON.stop} size={ICON.inline} />
            {t('menu.stopSeeding')}
          </button>
        )}
        <button type="button" className="btn btn-ghost" onClick={() => void openTool('options', t, { args: { focus: 'torrents' } })}>
          {t('props.seed.change')}
        </button>
      </div>
    </>
  )
}
