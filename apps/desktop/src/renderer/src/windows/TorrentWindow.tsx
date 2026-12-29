// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Add a torrent: what is in it, and which of it to take.
 *
 * A torrent is the one download the user can be shown *before* it starts —
 * its name, its size and every file in it — so it gets a window rather than a
 * line in Add Download. Everything else about it is the same as any other
 * download, and uses the same controls: the folder, the queue, the category.
 *
 * A magnet link usually arrives with none of that. Rather than make the user
 * wait in a modal while the swarm is asked, the download is created at once
 * and its file list appears in Properties when it arrives; the window says so
 * instead of pretending to know.
 *
 * Torrents Windows hands over — a magnet link clicked in a browser, `.torrent`
 * files opened from Explorer — wait in the shell, in order, and this window
 * takes them one at a time: the next when it opens, and the next again after
 * each is added or cancelled. None replaces the one the user is looking at.
 */

import { useEffect, useMemo, useRef, useState } from 'react'
import { AlertTriangle, ChevronDown, ChevronRight, FolderOpen, Loader2, Magnet } from 'lucide-react'
import { useI18n } from '../i18n'
import { bytes } from '../i18n/format'
import { useCore } from '../app/context'
import { commandError } from '../app/errors'
import { categoryLabel, queueLabel } from '../model/downloads'
import { isMagnet } from '../model/transfer'
import { chooseFolder, closeThisWindow, currentWindow, onWindowArgs, watchProgress } from '../tauri/native'
import { torrentApi, type TorrentFileView } from '../tauri/torrent'
import { launchWaiting, nextLaunchIntent, onLaunchIntent, type LaunchIntent } from '../tauri/launch'
import type { DownloadRoute } from '../tauri/contract'
import { Field, Frame } from './Frame'
import { indicesIn, treeOf, type FileNode as Node } from '../model/fileTree'
import { RouteSelect } from './RouteSelect'
import { ICON } from '../ui/icons'

/** What the window was opened with: a file to read, or a link. */
interface Args {
  path?: string
  magnet?: string
}

const args = (): Args => (currentWindow().args as Args | null) ?? {}

/** One file-tree row's height: the tree draws only the rows in view (GUI-057). */
const ROW_H = 28
/** Rows drawn beyond the visible ones, each side, so scrolling never shows a gap. */
const OVERSCAN = 12

interface FlatRow {
  node: Node
  id: string
  depth: number
}

export { indicesIn, treeOf } from '../model/fileTree'

export function TorrentWindow(): JSX.Element {
  const { t, locale } = useI18n()
  const view = useCore()
  const [source, setSource] = useState<Args>(args)
  const [file, setFile] = useState<TorrentFileView | null>(null)
  const [chosen, setChosen] = useState<ReadonlySet<number>>(new Set())
  // Folders are open; the set holds the ones the user has closed.
  const [closed, setClosed] = useState<ReadonlySet<string>>(new Set())
  const [dir, setDir] = useState('')
  const [queue, setQueue] = useState(1)
  const [category, setCategory] = useState('')
  const [route, setRoute] = useState<DownloadRoute | null>(null)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<{ text: string; detail: string } | null>(null)
  // Torrents from Windows waiting behind this one.
  const [waiting, setWaiting] = useState(0)
  // Whether a torrent is on screen. Set by `take` itself, not by the next
  // render: a launch arriving in between must see the window as taken, or it
  // would replace the torrent that just arrived.
  const showing = useRef(!!(source.path || source.magnet))
  // Set once this window has decided to close: from then on a torrent that
  // arrives stays in the shell's queue, for the window that comes next.
  const closing = useRef(false)
  // One request for the next torrent at a time.
  const asking = useRef(false)

  const take = (next: LaunchIntent): void => {
    showing.current = true
    setSource(next.path ? { path: next.path } : { magnet: next.magnet ?? undefined })
    setFile(null)
    setChosen(new Set())
    setError(null)
    setBusy(false)
    setWaiting(next.waiting)
  }

  // A torrent from Windows: taken now if the window is empty, counted if not.
  useEffect(() => {
    let off: (() => void) | undefined
    const pull = (): void => {
      if (closing.current) return
      if (showing.current || asking.current) {
        void launchWaiting().then(setWaiting, () => undefined)
        return
      }
      asking.current = true
      void nextLaunchIntent()
        .then((n) => n && take(n), () => undefined)
        .finally(() => {
          asking.current = false
          // One may have arrived while this request was out.
          if (!showing.current && !closing.current) void launchWaiting().then((w) => w > 0 && pull(), () => undefined)
        })
    }
    pull()
    void onLaunchIntent(pull).then((u) => (off = u))
    return () => off?.()
  }, [])

  // Torrents this window was given while it showed another (Add Torrent,
  // a magnet from Add Download): they wait here, in order, behind the one
  // on screen, as the shell's own queue does (GUI-056).
  const given = useRef<Args[]>([])
  const [givenCount, setGivenCount] = useState(0)

  // Done with this one: the next waiting torrent, or the window closes.
  const finish = async (): Promise<void> => {
    const mine = given.current.shift()
    if (mine) {
      setGivenCount(given.current.length)
      showing.current = true
      setSource(mine)
      setFile(null)
      setChosen(new Set())
      setError(null)
      setBusy(false)
      return
    }
    const next = await nextLaunchIntent().catch(() => null)
    if (next) {
      take(next)
      return
    }
    closing.current = true
    await closeThisWindow()
  }

  // Opened again with another torrent: shown now if the window is empty,
  // else it waits its turn — never replacing the one the user is reviewing.
  useEffect(() => {
    let off: (() => void) | undefined
    void onWindowArgs((a) => {
      const next = a as Args | null
      if (!next?.path && !next?.magnet) return
      if (showing.current) {
        given.current.push(next)
        setGivenCount(given.current.length)
        return
      }
      showing.current = true
      setSource(next)
      setFile(null)
      setError(null)
    }).then((u) => (off = u))
    return () => off?.()
  }, [])

  // Read the file the window was given. A magnet has nothing to read.
  useEffect(() => {
    if (!source.path) return
    let gone = false
    setBusy(true)
    torrentApi
      .read(source.path)
      .then((f) => {
        if (gone) return
        setFile(f)
        setChosen(new Set(f.files.map((x) => x.index)))
      })
      .catch((e) => !gone && setError(commandError(e, t)))
      .finally(() => !gone && setBusy(false))
    return () => {
      gone = true
    }
  }, [source.path, t])

  const tree = useMemo(() => (file ? treeOf(file.files) : []), [file])
  // Each folder's files, worked out once per torrent: a 10,000-file torrent
  // does not walk its tree again for every row on every tick (GUI-057).
  const indexOf = useMemo(() => {
    const m = new Map<Node, number[]>()
    const walk = (n: Node): number[] => {
      const ids = n.index === undefined ? n.children.flatMap(walk) : [n.index]
      m.set(n, ids)
      return ids
    }
    tree.forEach(walk)
    return m
  }, [tree])
  const idsOf = (n: Node): number[] => indexOf.get(n) ?? indicesIn(n)
  // The rows as they are shown (closed folders hide theirs).
  const flat = useMemo(() => {
    const out: FlatRow[] = []
    const add = (n: Node, path: string, depth: number): void => {
      const id = `${path}/${n.name}`
      out.push({ node: n, id, depth })
      if (n.index === undefined && !closed.has(id)) n.children.forEach((c) => add(c, id, depth + 1))
    }
    tree.forEach((n) => add(n, '', 0))
    return out
  }, [tree, closed])
  const [scrollTop, setScrollTop] = useState(0)
  const [viewH, setViewH] = useState(320)
  const listRef = useRef<HTMLDivElement | null>(null)
  useEffect(() => {
    const el = listRef.current
    if (el) setViewH(el.clientHeight || 320)
  }, [file])
  const first = Math.max(0, Math.floor(scrollTop / ROW_H) - OVERSCAN)
  const last = Math.min(flat.length, Math.ceil((scrollTop + viewH) / ROW_H) + OVERSCAN)
  const chosenBytes = useMemo(
    () => (file ? file.files.filter((f) => chosen.has(f.index)).reduce((a, f) => a + f.length, 0) : 0),
    [file, chosen]
  )
  const magnet = source.magnet ?? null
  const ready = (file !== null && chosen.size > 0) || magnet !== null

  const pick = async (): Promise<void> => {
    setError(null)
    try {
      const f = await torrentApi.choose()
      if (f) {
        showing.current = true
        setSource({ path: f.path })
        setFile(f)
        setChosen(new Set(f.files.map((x) => x.index)))
      }
    } catch (e) {
      setError(commandError(e, t))
    }
  }

  // Select all, none, or the opposite of what is chosen now (GUI-057).
  const selectAll = (): void => setChosen(new Set(file?.files.map((f) => f.index) ?? []))
  const selectNone = (): void => setChosen(new Set())
  const invert = (): void => setChosen(new Set((file?.files ?? []).map((f) => f.index).filter((i) => !chosen.has(i))))
  // A magnet link typed or pasted here, when the window has nothing yet.
  const [pasted, setPasted] = useState('')
  const takeMagnet = (): void => {
    const link = pasted.trim()
    if (!isMagnet(link)) return
    showing.current = true
    setSource({ magnet: link })
    setFile(null)
    setChosen(new Set())
    setError(null)
    setPasted('')
  }

  const toggle = (node: Node): void => {
    const ids = idsOf(node)
    const allOn = ids.every((i) => chosen.has(i))
    const next = new Set(chosen)
    for (const i of ids) {
      if (allOn) next.delete(i)
      else next.add(i)
    }
    setChosen(next)
  }

  const submit = async (start: boolean): Promise<void> => {
    if (!ready || busy) return
    setBusy(true)
    setError(null)
    try {
      const all = file !== null && chosen.size === file.files.length
      const id = await torrentApi.create({
        source: source.path ? { path: source.path } : { magnet: magnet ?? '' },
        files: file && !all ? [...chosen].sort((a, b) => a - b) : null,
        destination_dir: dir.trim(),
        queue,
        category: category || null,
        route,
        start
      })
      if (start) await watchProgress(id).catch(() => undefined)
      await finish()
    } catch (e) {
      setError(commandError(e, t))
      setBusy(false)
    }
  }

  const row = ({ node, id, depth }: FlatRow): JSX.Element => {
    const ids = idsOf(node)
    const on = ids.every((i) => chosen.has(i))
    const some = !on && ids.some((i) => chosen.has(i))
    const folder = node.index === undefined
    const expanded = !folder || !closed.has(id)
    return (
      <div key={id} className={'lt-row' + (folder ? ' folder' : '')} role="row" style={{ paddingInlineStart: `${depth * 18}px`, height: ROW_H }}>
        <label className="tor-file" role="cell">
          <input
            type="checkbox"
            checked={on}
            ref={(el) => el && (el.indeterminate = some)}
            onChange={() => toggle(node)}
            aria-label={node.name}
          />
          {folder ? (
            <button
              className="tor-twisty"
              aria-expanded={expanded}
              aria-label={t(expanded ? 'torrent.collapse' : 'torrent.expand')}
              onClick={(e) => {
                e.preventDefault()
                const next = new Set(closed)
                if (expanded) next.add(id)
                else next.delete(id)
                setClosed(next)
              }}
            >
              {expanded ? <ChevronDown size={ICON.inline} aria-hidden="true" /> : <ChevronRight size={ICON.inline} className="flip-rtl" aria-hidden="true" />}
            </button>
          ) : (
            <span className="tor-twisty" aria-hidden="true" />
          )}
          <span className="truncate" title={node.name}>{node.name}</span>
        </label>
        <span className="num muted" role="cell">{bytes(node.length, locale)}</span>
      </div>
    )
  }

  return (
    <Frame
      kind="torrent"
      className="torrent"
      buttons={
        <>
          <button className="btn" onClick={() => void finish()}>{t('common.cancel')}</button>
          <span className="spacer" />
          <button className="btn" disabled={!ready || busy} onClick={() => void submit(false)}>{t('add.later')}</button>
          <button className="btn btn-primary" disabled={!ready || busy} onClick={() => void submit(true)}>{t('add.now')}</button>
        </>
      }
    >
      {magnet ? (
        <div className="notice" role="status">
          <Magnet size={ICON.inline} aria-hidden="true" />
          <span>{t('torrent.magnetNote')}</span>
        </div>
      ) : file ? (
        <>
          <div className="tor-head">
            <span className="tor-name truncate" title={file.name}>{file.name}</span>
            <span className="muted">{t('torrent.chosen', { chosen: bytes(chosenBytes, locale), total: bytes(file.total_bytes, locale) })}</span>
          </div>
          <div className="section-actions start" role="group" aria-label={t('torrent.files')}>
            <button className="btn btn-sm" onClick={selectAll}>{t('batch.selectAll')}</button>
            <button className="btn btn-sm" onClick={selectNone}>{t('batch.selectNone')}</button>
            <button className="btn btn-sm" onClick={invert}>{t('torrent.invert')}</button>
          </div>
          {/* Only the rows in view are drawn: a 10,000-file torrent scrolls as a small one does. */}
          <div
            ref={listRef}
            className="list-table files"
            role="table"
            aria-label={t('torrent.files')}
            aria-rowcount={flat.length}
            onScroll={(e) => setScrollTop((e.target as HTMLDivElement).scrollTop)}
          >
            <div style={{ height: first * ROW_H }} aria-hidden="true" />
            {flat.slice(first, last).map(row)}
            <div style={{ height: (flat.length - last) * ROW_H }} aria-hidden="true" />
          </div>
        </>
      ) : busy && source.path ? (
        <div className="tor-empty" role="status">
          <p className="muted tor-loading">
            <Loader2 size={ICON.inline} aria-hidden="true" /> {t('torrent.reading')}
          </p>
        </div>
      ) : (
        <div className="tor-empty">
          <p className="muted">{t('torrent.pickPrompt')}</p>
          <button className="btn" onClick={() => void pick()}>{t('torrent.pick')}</button>
          <Field label={t('torrent.pasteMagnet')} htmlFor="tor-paste">
            <div className="input-row">
              <input id="tor-paste" className="input" dir="ltr" placeholder="magnet:?xt=urn:btih:" value={pasted} onChange={(e) => setPasted(e.target.value)} onKeyDown={(e) => e.key === 'Enter' && takeMagnet()} />
              <button className="btn" disabled={!isMagnet(pasted.trim())} onClick={takeMagnet}>
                <Magnet size={ICON.inline} aria-hidden="true" /> {t('torrent.useMagnet')}
              </button>
            </div>
          </Field>
        </div>
      )}

      {magnet && (
        <Field label={t('torrent.link')} htmlFor="tor-magnet">
          <input id="tor-magnet" className="input" dir="ltr" readOnly value={magnet} />
        </Field>
      )}

      <Field label={t('add.saveTo')} htmlFor="tor-dir">
        <div className="input-row">
          <input id="tor-dir" className="input" dir="ltr" value={dir} placeholder={view.defaultDir} onChange={(e) => setDir(e.target.value)} />
          <button className="btn" onClick={() => void chooseFolder(dir || view.defaultDir).then((p) => p && setDir(p))}>
            <FolderOpen size={ICON.inline} aria-hidden="true" /> {t('common.browse')}
          </button>
        </div>
      </Field>
      <RouteSelect id="tor-route" value={route} onChange={setRoute} />
      {route === 'debrid' && magnet && (
        <p className="small muted">{t('torrent.debridMagnetNote')}</p>
      )}
      <div className="field-pair">
        <Field label={t('add.category')} htmlFor="tor-cat">
          <select id="tor-cat" className="input" value={category} onChange={(e) => setCategory(e.target.value)}>
            <option value="">{t('add.categoryAuto')}</option>
            {view.categories.map((c) => (
              <option key={c.id} value={c.id}>{categoryLabel(c, t)}</option>
            ))}
          </select>
        </Field>
        <Field label={t('add.queue')} htmlFor="tor-queue">
          <select id="tor-queue" className="input" value={queue} onChange={(e) => setQueue(Number(e.target.value))}>
            {view.queues.map((q) => (
              <option key={q.id} value={q.id}>{queueLabel(q, t)}</option>
            ))}
          </select>
        </Field>
      </div>

      {waiting + givenCount > 0 && <p className="small muted" role="status">{t('torrent.waiting', { count: waiting + givenCount })}</p>}

      {error && (
        <div className="notice error" title={error.detail} role="alert">
          <AlertTriangle size={ICON.inline} aria-hidden="true" />
          <span>{error.text}</span>
        </div>
      )}
    </Frame>
  )
}

/** Whether text the user pasted somewhere else should open this window. */
export const opensTorrentWindow = (text: string): boolean => isMagnet(text)
