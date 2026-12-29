// SPDX-License-Identifier: AGPL-3.0-only
/**
 * More Details: what a download's Progress window adds below its compact
 * part when asked — everyday information, not an expert's tables:
 *
 *   FILES        the file, or a torrent's files as their folders; one
 *                checkbox per file where its inclusion can change (a
 *                multi-file torrent of the engine's own), a folder ticking
 *                and unticking as one and showing a mixed state between
 *   DESTINATION  where it is saved, a line that opens the folder
 *   TRANSFER     downloaded and remaining of what was chosen, the upload a
 *                torrent has given, its swarm or an HTTP download's
 *                connections, the download's own speed limit
 *
 * An HTTP download's connection figures (wire against useful, efficiency,
 * the connection level and its last change) and its networks in full follow,
 * as they did. Everything is the Core's; a file's inclusion is changed only
 * through it (`set_torrent_files`), and never to none.
 */

import { useLayoutEffect, useMemo, useRef, useState, type ReactNode } from 'react'
import { ChevronDown, Folder } from 'lucide-react'
import { useI18n } from '../i18n'
import { bytes, integer, percent, rate } from '../i18n/format'
import { commandError } from '../app/errors'
import { isRunning, isSeeding } from '../model/downloads'
import { indicesIn, treeOf, type FileNode } from '../model/fileTree'
import type { CoreDetails, CoreTorrentFile } from '../tauri/contract'
import type { DownloadItem, SourceLink } from '../tauri/store'
import { torrentApi } from '../tauri/torrent'
import { useToast } from '../ui/Toasts'
import { FileKindIcon } from '../ui/FileKindIcon'
import { Glyph, ICON } from '../ui/icons'
import { DetailsPanel, NetworkTable } from './ProgressTelemetry'
import { totalBytes } from '../model/progress'

/** A file's state in a word: not included, whole, or where the download is. */
function fileStatus(d: DownloadItem, f: { selected: boolean; length: number; downloaded_bytes: number }, t: ReturnType<typeof useI18n>['t']): string {
  if (!f.selected) return t('progress.fileExcluded')
  if (f.length > 0 && f.downloaded_bytes >= f.length) return t('status.completed')
  if (isRunning(d)) return t('status.downloading')
  return t(d.state === 'paused' ? 'status.paused' : 'status.queued')
}

/** A small bar of one file's verified share, the same yellow as the window's. */
function FileBar({ fraction, label }: { fraction: number; label: string }): JSX.Element {
  const f = Math.max(0, Math.min(1, fraction))
  return (
    <span className="pw-md-bar" role="progressbar" aria-label={label} aria-valuemin={0} aria-valuemax={100} aria-valuenow={Math.floor(f * 1000) / 10}>
      <i style={{ width: `${(f * 100).toFixed(2)}%` }} />
    </span>
  )
}

/** A checkbox whose third state is drawn by the browser: `indeterminate` is a property, not an attribute. */
function TriBox({ checked, mixed, disabled, label, onChange }: { checked: boolean; mixed: boolean; disabled: boolean; label: string; onChange: (on: boolean) => void }): JSX.Element {
  const ref = useRef<HTMLInputElement>(null)
  useLayoutEffect(() => {
    if (ref.current) ref.current.indeterminate = mixed
  }, [mixed])
  return <input ref={ref} type="checkbox" checked={checked && !mixed} aria-checked={mixed ? 'mixed' : checked} disabled={disabled} aria-label={label} onChange={(e) => onChange(e.target.checked)} />
}

function TorrentFiles({ d, files, editable, reload }: { d: DownloadItem; files: CoreTorrentFile[]; editable: boolean; reload: () => void }): JSX.Element {
  const { t, locale } = useI18n()
  const toast = useToast()
  const [busy, setBusy] = useState(false)
  // Folders are open; the set holds the ones the user has closed.
  const [closed, setClosed] = useState<ReadonlySet<string>>(new Set())
  const tree = useMemo(() => treeOf(files), [files])
  const byIndex = useMemo(() => new Map(files.map((f) => [f.index, f])), [files])
  // One file: nothing to choose, so no checkbox at all.
  const choosable = editable && files.length > 1

  const apply = async (indices: number[], on: boolean): Promise<void> => {
    const set = new Set(indices)
    const next = files.filter((f) => (set.has(f.index) ? on : f.selected)).map((f) => f.index)
    if (!next.length) {
      toast(t('torrent.keepOne'), 'warn')
      return
    }
    setBusy(true)
    try {
      await torrentApi.setFiles(d.id, next)
      reload()
    } catch (e) {
      const x = commandError(e, t)
      toast(x.text, 'warn', undefined, x.detail)
    } finally {
      setBusy(false)
    }
  }

  const rows: ReactNode[] = []
  const walk = (nodes: FileNode[], depth: number, path: string): void => {
    for (const n of nodes) {
      const key = `${path}/${n.name}`
      const all = indicesIn(n).map((i) => byIndex.get(i)!).filter(Boolean)
      const chosen = all.filter((f) => f.selected)
      const done = chosen.reduce((a, f) => a + f.downloaded_bytes, 0)
      const want = chosen.reduce((a, f) => a + f.length, 0)
      const file = n.index !== undefined ? byIndex.get(n.index) : undefined
      const open = !closed.has(key)
      rows.push(
        <div key={key} role="row" className={'pw-md-row' + (file ? '' : ' is-folder') + (chosen.length ? '' : ' is-excluded')} style={{ '--depth': depth } as React.CSSProperties}>
          <span role="cell" className="pw-md-name">
            {choosable && <TriBox checked={chosen.length === all.length} mixed={chosen.length > 0 && chosen.length < all.length} disabled={busy} label={file ? file.path : n.name} onChange={(on) => void apply(all.map((f) => f.index), on)} />}
            {file ? (
              <FileKindIcon name={n.name} category={d.categoryId} size={ICON.inline} />
            ) : (
              <button type="button" className="pw-md-fold" aria-expanded={open} aria-label={n.name} onClick={() => setClosed((c) => (open ? new Set([...c, key]) : new Set([...c].filter((x) => x !== key))))}>
                <Glyph icon={ChevronDown} size={ICON.inline} className={open ? undefined : 'is-closed'} />
                <Glyph icon={Folder} size={ICON.inline} />
              </button>
            )}
            <bdi className="truncate" dir="ltr" title={file ? file.path : n.name}>
              {n.name}
            </bdi>
          </span>
          <span role="cell" className="num" dir="ltr">
            {bytes(n.length, locale)}
          </span>
          <span role="cell" className="pw-md-progress">
            <FileBar fraction={want ? done / want : 0} label={n.name} />
            <span className="num" dir="ltr">
              {chosen.length ? percent(want ? done / want : 0, locale) : '—'}
            </span>
          </span>
          <span role="cell" className="pw-md-status">
            {file ? fileStatus(d, file, t) : chosen.length === 0 ? t('progress.fileExcluded') : null}
          </span>
        </div>
      )
      if (!file && open) walk(n.children, depth + 1, key)
    }
  }
  walk(tree, 0, '')
  return (
    <div className="pw-md-files" role="table" aria-label={t('torrent.files')}>
      <div role="row" className="pw-md-row is-head">
        <span role="columnheader">{t('column.name')}</span>
        <span role="columnheader">{t('column.size')}</span>
        <span role="columnheader">{t('column.progress')}</span>
        <span role="columnheader">{t('column.status')}</span>
      </div>
      {rows}
    </div>
  )
}

/** A download that is one file: that file, its size, its progress and its state, with nothing to tick. */
function SingleFile({ d }: { d: DownloadItem }): JSX.Element {
  const { t, locale } = useI18n()
  const f = { selected: true, length: d.total ?? 0, downloaded_bytes: d.done }
  return (
    <div className="pw-md-files" role="table" aria-label={t('torrent.files')}>
      <div role="row" className="pw-md-row is-head">
        <span role="columnheader">{t('column.name')}</span>
        <span role="columnheader">{t('column.size')}</span>
        <span role="columnheader">{t('column.progress')}</span>
        <span role="columnheader">{t('column.status')}</span>
      </div>
      <div role="row" className="pw-md-row">
        <span role="cell" className="pw-md-name">
          <FileKindIcon name={d.name} category={d.categoryId} size={ICON.inline} />
          <bdi className="truncate" title={d.name}>
            {d.name}
          </bdi>
        </span>
        <span role="cell" className="num" dir="ltr">
          {d.total ? totalBytes(d, locale) : '—'}
        </span>
        <span role="cell" className="pw-md-progress">
          {d.total ? (
            <>
              <FileBar fraction={d.done / d.total} label={d.name} />
              <span className="num" dir="ltr">
                {percent(d.done / d.total, locale)}
              </span>
            </>
          ) : (
            <span className="num" dir="ltr">
              {bytes(d.done, locale)}
            </span>
          )}
        </span>
        <span role="cell" className="pw-md-status">
          {d.state === 'completed' ? t('status.completed') : fileStatus(d, { ...f, length: d.total ?? Infinity }, t)}
        </span>
      </div>
    </div>
  )
}

export function MoreDetails({
  d,
  details,
  nets,
  seeds,
  limitRow,
  folder,
  reload
}: {
  d: DownloadItem
  details: CoreDetails | null
  nets: SourceLink[]
  /** A torrent's connected seeds, as the window read them; null while unknown. */
  seeds: number | null
  /** The download's own speed limit, as a Details row. */
  limitRow: ReactNode
  /** Where it is saved, as one line that opens the folder. */
  folder: ReactNode
  reload: () => void
}): JSX.Element {
  const { t, locale } = useI18n()
  const torrent = d.torrent
  const fromTorrent = details?.torrent?.files ?? []
  const files = fromTorrent.length ? fromTorrent : details?.debrid?.files ?? []
  // A debrid torrent's files were chosen once and fetched by the provider: shown, not edited.
  const editable = fromTorrent.length > 0 && !details?.debrid?.used
  const live = isRunning(d) || isSeeding(d)
  const remaining = d.total !== null ? Math.max(0, d.total - d.done) : null

  const transfer: [string, ReactNode][] = [
    [t('props.downloaded'), bytes(d.done, locale)],
    [t('props.remaining'), remaining === null ? '—' : bytes(remaining, locale)]
  ]
  if (torrent) {
    transfer.push([t('progress.upload'), live ? rate(torrent.upload_bps, locale) : '—'])
    transfer.push([t('torrent.uploaded'), bytes(torrent.uploaded_bytes, locale)])
    transfer.push([t('progress.connectedPeers'), live ? integer(torrent.peers_connected, locale) : '—'])
    transfer.push([t('progress.connectedSeeds'), seeds === null ? '—' : integer(seeds, locale)])
  } else if (d.boost) {
    transfer.push([t('progress.connections'), isRunning(d) ? integer(d.boost.active_connections, locale) : '—'])
  }

  return (
    <div id="pw-details" className={torrent ? 'pw-more-details' : 'pw-more-details is-http'}>
      <section aria-labelledby="pw-md-files-h">
        <h3 id="pw-md-files-h" className="pw-md-h">
          {t('torrent.files')}
          {files.length > 1 && (
            <span className="pw-md-count num" dir="ltr">
              ({integer(files.length, locale)})
            </span>
          )}
        </h3>
        {torrent ? files.length ? <TorrentFiles d={d} files={files} editable={editable} reload={reload} /> : <p className="opt-help">{t('torrent.noFilesYet')}</p> : <SingleFile d={d} />}
      </section>
      <div className="pw-md-cols">
        <section aria-labelledby="pw-md-dest-h">
          <h3 id="pw-md-dest-h" className="pw-md-h">
            {t('column.destination')}
          </h3>
          <div className="pw-md-dest">
            {/* The path itself opens the folder; the footer has Open Folder too. */}
            {folder}
          </div>
        </section>
        <section aria-labelledby="pw-md-transfer-h">
          <h3 id="pw-md-transfer-h" className="pw-md-h">
            {t('progress.detailsTitle')}
          </h3>
          <dl className="pw-md-facts">
            {transfer.map(([k, v]) => (
              <div key={k}>
                <dt>{k}</dt>
                <dd className="num" dir="ltr">
                  {v}
                </dd>
              </div>
            ))}
          </dl>
          <dl className="pw-where">{limitRow}</dl>
        </section>
      </div>
      {!torrent && <DetailsPanel d={d} details={details} t={t} locale={locale} />}
      {/* Every network: an HTTP download's from Volt Boost, a torrent's from
          the Core's verified-byte attribution (`per_interface`); none for a
          seeding torrent, which has no per-network upload. */}
      <NetworkTable nets={nets} t={t} locale={locale} />
    </div>
  )
}
