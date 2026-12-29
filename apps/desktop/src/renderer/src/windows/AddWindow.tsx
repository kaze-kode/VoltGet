// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Add Download.
 *
 * Paste a URL and press Download Now — that is the whole ordinary path.
 * While the user looks at the form, the Core probes the URL once (through
 * the proxy, if one is set) and the window fills in what the origin said:
 * name, size, type, whether it can be accelerated and resumed. Nothing is
 * shown as known before the probe says so.
 *
 * * Download Now: created and started as its queue allows.
 * * Download Later: created in its queue without being started; starting
 *   the queue, or the schedule, picks it up. The Core's own Queued state —
 *   no second scheduler here.
 * * A URL already in VoltGet asks first: show or resume the existing one,
 *   choose another name, or download a second copy. A second copy is always
 *   saved under a new name (`file (1).zip`) by the Core; nothing is
 *   overwritten.
 * * Anything that is not an http(s) link says so. A magnet link is named as
 *   such: the request model carries any source string, and the torrent phase
 *   accepts them here rather than a new window.
 */

import { useCallback, useEffect, useRef, useState } from 'react'
import { AlertTriangle, ChevronDown, ChevronRight, CopyPlus, Film, FolderOpen, ListOrdered, Loader2, Magnet, Sparkles } from 'lucide-react'
import { useI18n } from '../i18n'
import { bytes } from '../i18n/format'
import { useCore, usePrefs, useStore } from '../app/context'
import { commandError, downloadError } from '../app/errors'
import { openTool, preloadView } from '../app/windows'
import { canResume } from '../model/commands'
import { categoryLabel, host, PRIORITIES, PRIORITY_LABEL, queueLabel } from '../model/downloads'
import { CHECKSUM_HEX, MEDIA_CONTAINERS, newRequest, type ChecksumAlgorithm, type DownloadRoute, type MediaContainer, type Priority, type StreamProbe } from '../tauri/contract'
import { SpeedLimitSelect } from '../ui/SpeedLimitSelect'
import { isStreamManifest } from '../model/transfer'
import { quickSite } from '../model/quickDownload'
import { becomeProgress, chooseFolder, closeThisWindow, core, currentWindow, onWindowArgs, progressHandover, watchProgress, type DestinationPreview, type ProbeInfo } from '../tauri/native'
import { invoke } from '@tauri-apps/api/core'

/** Whether download `id`'s Progress window is open: the shell's yes or no, or null when it gives neither. */
const progressShown = (id: number): Promise<boolean | null> =>
  invoke<boolean | null>('download_window_open', { id }).then(
    (v) => (typeof v === 'boolean' ? v : null),
    () => null
  )
import type { DownloadItem } from '../tauri/store'
import { useConfirm } from '../ui/ConfirmDialog'
import { useCloseGuard, useCloser, useHoldClose } from '../ui/closeGuard'
import { AddFlowContext, useAddFlow, WaitingNote } from './addFlow'
import { debridApi } from '../tauri/debrid'
import { powerApi } from '../tauri/power'
import { Field, Frame } from './Frame'
import { RouteSelect } from './RouteSelect'
import { MediaConfirm } from './MediaConfirm'
import { ICON } from '../ui/icons'

// Web, FTP and Windows Media addresses: http, https, ftp, ftps (implicit
// TLS), ftpes (explicit TLS), and mms, mmsh, mmst (recorded by FFmpeg).
const URL_RE = /^(https?|ftps?|ftpes|mms[ht]?):\/\/\S+$/i
/** Windows path separator, for showing a folder and a file name together. */
const WIN_SEP = String.fromCharCode(92)
/** How long "Added to Main…" stays before the window closes (Escape closes it sooner). */
export const QUEUED_ACK_MS = 1800

/**
 * The longest Add waits, showing "Starting…", for the download's Progress
 * window to appear in its place before it closes anyway. Only when this
 * window cannot become that Progress window itself (GUI-018): more links wait
 * in it, or the shell declined.
 */
export const HANDOVER_WAIT_MS = 3000
const HANDOVER_POLL_MS = 100

export function parseUrls(text: string): string[] {
  return [...new Set(text.split(/\s+/).map((s) => s.trim()).filter((s) => URL_RE.test(s)))]
}

type Probe = { state: 'idle' } | { state: 'probing' } | { state: 'ok'; info: ProbeInfo } | { state: 'error'; text: string; detail: string }

/**
 * What opens this window: a link (the clipboard, a drop, the command line),
 * text, or a link from the browser's "Download with VoltGet" (Owner Override
 * 05), which also carries what the browser would have sent for it — its
 * page, the site's cookie, the browser's user agent — so a download behind
 * a sign-in still works once the user confirms it here.
 */
interface AddArgs {
  url?: string
  text?: string
  referrer?: string | null
  cookie?: string | null
  user_agent?: string | null
  name?: string | null
  /** A video choice from the browser, held by the bridge (Video Intelligence). */
  confirm_id?: string | null
  /** Handed over by the browser: its site can be trusted for quick download (GUI-019). */
  from_browser?: boolean
}

const windowArgs = (): AddArgs => (currentWindow().args as AddArgs | null) ?? {}

function initialUrl(): string {
  const a = windowArgs()
  return a.url ?? a.text ?? ''
}

/** A page, not a file: what a server sends for a web page. */
export const isWebPage = (contentType: string | null | undefined): boolean => /^\s*(text\/html|application\/xhtml\+xml)\b/i.test(contentType ?? '')

/**
 * "Name: value" lines into header pairs. Blank lines and lines without a
 * colon are ignored; what a header may be is the Core's decision, which
 * refuses the ones it will not send (Host, Cookie, Authorization …).
 */
export function parseHeaders(text: string): [string, string][] {
  return text
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter((l) => l.includes(':'))
    .map((l) => {
      const i = l.indexOf(':')
      return [l.slice(0, i).trim(), l.slice(i + 1).trim()] as [string, string]
    })
    .filter(([k]) => k.length > 0)
}

/**
 * Add Download: the form, or — when the browser sent a video choice — its
 * confirmation (`MediaConfirm`). A choice or a link that arrives while the
 * window is open waits its turn behind the one shown, which says how many
 * more there are; none is dropped or cancelled because another came
 * (GUI-010).
 */
export function AddWindow(): JSX.Element {
  const seq = useRef(0)
  const [queue, setQueue] = useState<{ key: number; args: AddArgs }[]>(() => [{ key: 0, args: windowArgs() }])
  const queueRef = useRef(queue)
  queueRef.current = queue
  useEffect(() => {
    let off: (() => void) | undefined
    void onWindowArgs((a) => {
      const args = (a as AddArgs | null) ?? {}
      if (!args.confirm_id && !args.url && !args.text) return
      setQueue((q) => [...q, { key: ++seq.current, args }])
    }).then((u) => (off = u))
    return () => off?.()
  }, [])
  const finish = useCallback(async (): Promise<void> => {
    const q = queueRef.current
    if (q.length < 2) return closeThisWindow()
    // The form reads its link from the window's arguments.
    window.__VOLTGET_WINDOW__ = { ...currentWindow(), args: q[1].args as Record<string, unknown> }
    setQueue((cur) => cur.slice(1))
  }, [])
  useCloser(finish)
  // Alt+F4 with more waiting shows the next, as the title bar's × does.
  useHoldClose(queue.length > 1)
  // Download Now turns this window into the download's Progress window
  // (GUI-018): its code is fetched while the form is used, so the switch
  // has nothing to wait for.
  useEffect(() => {
    const h = window.setTimeout(() => void preloadView('progress'), 0)
    return () => window.clearTimeout(h)
  }, [])
  const head = queue[0]
  return (
    <AddFlowContext.Provider value={{ finish, waiting: queue.length - 1 }}>
      {head.args.confirm_id ? <MediaConfirm key={head.key} confirmId={head.args.confirm_id} /> : <AddDownloadForm key={head.key} />}
    </AddFlowContext.Provider>
  )
}


function AddDownloadForm(): JSX.Element {
  const { t, locale } = useI18n()
  const { finish, waiting: more } = useAddFlow()
  const closeThisWindow = finish
  // Set as this window becomes the download's Progress window (GUI-018):
  // what its probe kept is the download's then, not this form's to let go.
  const handingOver = useRef(false)
  const view = useCore()
  const store = useStore()
  const ask = useConfirm()
  const [url, setUrl] = useState(initialUrl)
  const [name, setName] = useState(() => windowArgs().name ?? '')
  const [dir, setDir] = useState('')
  const [category, setCategory] = useState('')
  // Unchosen until the user picks one, so a rule may choose it (B3).
  const [queue, setQueue] = useState<number | null>(null)
  const [priority, setPriority] = useState<Priority>('normal')
  const [limit, setLimit] = useState<number | null>(null)
  const [advanced, setAdvanced] = useState(false)
  // Smart Quick Add (GUI-018, owner decision 2026-10-17): the link and
  // Download Now are the whole ordinary path; the full form is one click
  // away (Show Details) and keeps everything it had.
  const [details, setDetails] = useState(false)
  const [single, setSingle] = useState(false)
  const [metered, setMetered] = useState(false)
  const [sha, setSha] = useState('')
  const [shaAlgo, setShaAlgo] = useState<ChecksumAlgorithm | null>(null)
  // The request itself: what a browser would have sent. Sealed by the Core,
  // scoped to this site, and never shown again once saved.
  const [referer, setReferer] = useState(() => windowArgs().referrer ?? '')
  const [cookie, setCookie] = useState(() => windowArgs().cookie ?? '')
  const [userAgent, setUserAgent] = useState(() => windowArgs().user_agent ?? '')
  const [headerText, setHeaderText] = useState('')
  const [loginUser, setLoginUser] = useState('')
  const [loginPass, setLoginPass] = useState('')
  const [strict, setStrict] = useState(true)
  const [route, setRoute] = useState<DownloadRoute | null>(null)
  const [debridHost, setDebridHost] = useState(false)
  const [container, setContainer] = useState<MediaContainer>('auto')
  // Whether FFmpeg is ready, asked once a stream is seen: MP4 and MKV need it.
  const [ffmpegReady, setFfmpegReady] = useState<boolean | null>(null)
  const [probe, setProbe] = useState<Probe>({ state: 'idle' })
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<{ text: string; detail: string } | null>(null)
  const [preview, setPreview] = useState<DestinationPreview | null>(null)
  const urlRef = useRef<HTMLInputElement>(null)
  const nameRef = useRef<HTMLInputElement>(null)
  // What the window opened with (or the browser sent since): leaving that
  // as it was loses nothing; anything the user changed is a draft (GUI-012).
  const baseline = useRef(windowArgs())
  const b = baseline.current
  const dirty =
    !busy &&
    (url !== (b.url ?? b.text ?? '') || name !== (b.name ?? '') || referer !== (b.referrer ?? '') || cookie !== (b.cookie ?? '') || userAgent !== (b.user_agent ?? '') ||
      !!dir.trim() || !!sha.trim() || !!headerText.trim() || !!loginUser.trim())
  useCloseGuard(dirty)

  useEffect(() => {
    urlRef.current?.focus()
    urlRef.current?.select()
    let off: (() => void) | undefined
    void onWindowArgs((a) => {
      const next = (a as AddArgs | null) ?? {}
      if (!next.url) return
      baseline.current = { ...baseline.current, ...next }
      setUrl(next.url)
      // Another link from the browser: its own request, not the last one's.
      if ('referrer' in next || 'cookie' in next || 'user_agent' in next) {
        setReferer(next.referrer ?? '')
        setCookie(next.cookie ?? '')
        setUserAgent(next.user_agent ?? '')
        setName(next.name ?? '')
      }
    }).then((u) => (off = u))
    return () => off?.()
  }, [])

  const urls = parseUrls(url)
  const single1 = urls.length === 1 && URL_RE.test(url.trim()) ? urls[0] : null
  // Typed something, but no link this build can download: say why.
  const unsupported = url.trim() && !urls.length ? (/^magnet:/i.test(url.trim()) ? 'magnet' : 'other') : null

  // One probe per URL, after typing settles. A probe of an address typed
  // over is called off: stopped if still running, and the connection it kept
  // for a download let go. (Closing the window lets go of them all.)
  useEffect(() => {
    if (!single1) {
      setProbe({ state: 'idle' })
      return
    }
    setProbe({ state: 'probing' })
    let live = true
    let asked = false
    const h = window.setTimeout(() => {
      asked = true
      // As the download will ask: with what the browser sent (GUI-006).
      core
        .probe(single1, { referrer: referer.trim() || null, cookie: cookie.trim() || null, user_agent: userAgent.trim() || null })
        // An answer with nothing in it is no answer: never facts read from null.
        .then((info) => live && setProbe(info ? { state: 'ok', info } : { state: 'idle' }))
        .catch((e) => live && setProbe({ state: 'error', ...commandError(e, t) }))
    }, 450)
    return () => {
      live = false
      window.clearTimeout(h)
      if (asked && !handingOver.current) void core.releaseProbe(single1).catch(() => undefined)
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [single1])

  // Whether the account serves this link's host. Answered from the Core's
  // cache, so it costs nothing and never touches the account.
  useEffect(() => {
    if (!single1) {
      setDebridHost(false)
      return
    }
    let live = true
    void debridApi
      .supports(single1)
      .then((yes) => live && setDebridHost(yes))
      .catch(() => live && setDebridHost(false))
    return () => {
      live = false
    }
  }, [single1])

  const detected = probe.state === 'ok' ? view.categories.find((c) => c.id === probe.info.category) : undefined
  // The name to save as: what the user typed, else what the server said.
  const probedName = probe.state === 'ok' ? probe.info.file_name : null
  const effectiveName = name.trim() || probedName
  // What the origin said the file is. The Core, not this window, turns it
  // into an automatic category — for the preview and for creation alike, so
  // what the preview shows is what is created.
  const probedType = probe.state === 'ok' ? probe.info.content_type : null
  // A playlist or manifest is downloaded as the video it describes, not as a text file.
  const stream = single1 ? isStreamManifest(single1, probedType) : false
  useEffect(() => {
    if (!stream || ffmpegReady !== null) return
    let live = true
    powerApi
      .mediaHelpers()
      .then((h) => live && setFfmpegReady(h.ffmpeg.status === 'ready'))
      .catch(() => live && setFfmpegReady(false))
    return () => {
      live = false
    }
  }, [stream, ffmpegReady])
  const needsFfmpeg = (c: MediaContainer): boolean => c === 'mp4' || c === 'mkv'

  // What the stream is (MP3 Phase J): live or not, protected or not, its
  // qualities and audio languages. Shown, never asked: the download still
  // takes the best. A signed or expiring address is not fetched just for
  // this (`null`), and a failure here changes nothing about the download.
  const [streamInfo, setStreamInfo] = useState<{ state: 'idle' | 'error' } | { state: 'ok'; info: StreamProbe | null }>({ state: 'idle' })
  useEffect(() => {
    setStreamInfo({ state: 'idle' })
    if (!stream || !single1) return
    let live = true
    const h = window.setTimeout(() => {
      core
        .probeStream(single1)
        .then((info) => live && setStreamInfo({ state: 'ok', info }))
        .catch(() => live && setStreamInfo({ state: 'error' }))
    }, 450)
    return () => {
      live = false
      window.clearTimeout(h)
    }
  }, [stream, single1])
  const streamFacts = ((): string[] => {
    if (streamInfo.state !== 'ok') return []
    const s = streamInfo.info
    if (!s) return [t('add.stream.signed')]
    const out: string[] = []
    if (s.presentation !== 'unknown') out.push(t(`add.stream.${s.presentation}`))
    if (s.protection === 'drm') out.push(t('add.stream.drm'))
    if (s.heights?.length) out.push(t('add.stream.qualities', { list: s.heights.map((h) => `${h}p`).join(', ') }))
    if (s.audio_languages?.length) out.push(t('add.stream.audio', { list: s.audio_languages.map((l) => languageName(l, locale)).join(', ') }))
    return out
  })()
  const streamRefused = streamInfo.state === 'ok' && streamInfo.info && !streamInfo.info.downloadable && streamInfo.info.refused ? downloadError(streamInfo.info.refused, t).text : null

  // Where it would go, as the Core resolves it — category folder applied,
  // numbered if the name is taken. The same rule creation uses.
  useEffect(() => {
    if (!single1) {
      setPreview(null)
      return
    }
    let live = true
    const h = window.setTimeout(() => {
      core
        .preview(newRequest(single1, { destination_dir: dir.trim(), file_name: effectiveName, category: category || null, mime_hint: probedType }))
        .then((p) => live && setPreview(p))
        .catch(() => live && setPreview(null))
    }, 200)
    return () => {
      live = false
      window.clearTimeout(h)
    }
  }, [single1, dir, effectiveName, category, probe]) // eslint-disable-line react-hooks/exhaustive-deps
  // "Already in VoltGet" is the Core's answer, asked at the moment of
  // adding, by the rule a batch uses: host case and default ports,
  // fragments and logins do not make a URL new.
  const finalUrl = probe.state === 'ok' ? probe.info.final_url : ''
  const findExisting = async (): Promise<DownloadItem | undefined> => {
    if (!single1) return undefined
    const urls = finalUrl && finalUrl !== single1 ? [single1, finalUrl] : [single1]
    const ids: (number | null)[] = await Promise.all(urls.map((u) => core.findExisting(u))).catch(() => [])
    for (const id of ids) if (typeof id === 'number') return view.byId.get(id)
    return undefined
  }
  // The algorithm the user chose, or the one a pasted digest's length says
  // (64 hex: SHA-256, 128: SHA-512, 32: MD5) (ENG-063).
  const shaGuess: ChecksumAlgorithm = sha.trim().length === 128 ? 'sha512' : sha.trim().length === 32 ? 'md5' : 'sha256'
  const algo: ChecksumAlgorithm = shaAlgo ?? shaGuess
  const shaValid = !sha.trim() || new RegExp(`^[0-9a-f]{${CHECKSUM_HEX[algo]}}$`, 'i').test(sha.trim())

  /**
   * The queue a just-created download waits in, or null once it runs (or if
   * the Core has not reported it within 400 ms, when nothing is said).
   */
  const queuedIn = (id: number): Promise<string | null> =>
    new Promise((resolve) => {
      if (!store) return resolve(null)
      let off = (): void => undefined
      const done = (v: string | null): void => {
        off()
        window.clearTimeout(timer)
        resolve(v)
      }
      const look = (): boolean => {
        const snap = store.getSnapshot()
        const d = snap.byId.get(id)
        if (!d) return false
        const q = d.state === 'queued' ? snap.queues.find((x) => x.id === d.queueId) : undefined
        done(d.state === 'queued' ? (q ? queueLabel(q, t) : t('add.queue')) : null)
        return true
      }
      // The Core reports a new download within a frame or two; a window that
      // has not heard by then closes as before rather than hang on.
      const timer = window.setTimeout(() => done(null), 400)
      if (look()) return
      off = store.subscribe(() => void look())
    })
  const [queuedAck, setQueuedAck] = useState<string | null>(null)
  // Download Now pressed: the Progress window is on its way to this place.
  const [starting, setStarting] = useState(false)
  const { prefs, setPref } = usePrefs()
  // "Always download from this site without asking" (GUI-019): offered for a
  // browser download over https, saved once the download is created.
  const [trustSite, setTrustSite] = useState(false)

  // Set before the first await: Enter and a click, or a double-click, land
  // in the same moment, and the second one must not find the window idle
  // while the first is still asking whether the link is already here.
  const creating = useRef(false)
  const create = async (start: boolean): Promise<void> => {
    if (!single1 || busy || !shaValid || creating.current) return
    creating.current = true
    setBusy(true)
    setError(null)
    const dup = await findExisting()
    if (dup && !(await confirmDuplicate(dup))) {
      creating.current = false
      setBusy(false)
      return
    }
    try {
      const id = await core.create(
        newRequest(single1, {
          destination_dir: dir.trim(),
          // The server's own name, once known, so what the preview showed is
          // what is created; the user's name wins when typed.
          file_name: effectiveName,
          expected_sha256: sha.trim() && algo === 'sha256' ? sha.trim().toLowerCase() : null,
          checksum: sha.trim() && algo !== 'sha256' ? { algorithm: algo, value: sha.trim().toLowerCase(), trust: 'user' } : null,
          referer: referer.trim() || null,
          cookie: cookie.trim() || null,
          user_agent: userAgent.trim() || null,
          headers: parseHeaders(headerText),
          login: loginUser.trim() ? { username: loginUser.trim(), password: loginPass } : null,
          start_immediately: start,
          queue,
          priority,
          category: category || null,
          mime_hint: probedType,
          media: stream ? { kind: 'stream', quality: 'best', container } : null,
          policy: {
            limit_bps: limit,
            interfaces: { allowed: [], exclude_metered: false },
            strict_resume: strict ? null : false,
            acceleration: single ? 'single_connection' : null,
            use_metered: metered ? true : null,
            route
          }
        })
      )
      // The site the user now trusts for quick download (GUI-019).
      if (trustSite) {
        const site = quickSite(single1)
        if (site && !(prefs.quickDownloadSites ?? []).includes(site)) setPref('quickDownloadSites', [...(prefs.quickDownloadSites ?? []), site])
      }
      // Download Now: its Progress window takes over once it transfers.
      // Download Later gets none until the user starts it.
      if (start) {
        // A full queue keeps it waiting, and no Progress window opens until
        // it runs: say where it went before the window goes, so Download Now
        // never looks like it did nothing (GUI-007).
        const waiting = await queuedIn(id)
        if (waiting) {
          await watchProgress(id).catch(() => undefined)
          setQueuedAck(waiting)
          await new Promise((r) => window.setTimeout(r, QUEUED_ACK_MS))
        } else {
          if (prefs.showProgressWindow && more === 0) {
            // The Unified Smart Download Window (GUI-018): this window
            // becomes the download's Progress window, and later its
            // completion window. Same window, same place; what the probe
            // kept (the warm connection, the first bytes) goes to the
            // download.
            setStarting(true)
            handingOver.current = true
            if (await becomeProgress(id)) return
            handingOver.current = false
          }
          // More links wait here, or the shell kept this window Add
          // Download: the download's Progress window opens where this one
          // is, and this one says "Starting…" until it has.
          await progressHandover(id).catch(() => undefined)
          await watchProgress(id).catch(() => undefined)
          if (prefs.showProgressWindow) {
            setStarting(true)
            const until = Date.now() + HANDOVER_WAIT_MS
            // true: it is up; false: not yet; null: no answer to wait on.
            while (Date.now() < until && (await progressShown(id)) === false) {
              await new Promise((r) => window.setTimeout(r, HANDOVER_POLL_MS))
            }
          }
        }
      }
      await closeThisWindow()
    } catch (e) {
      setError(commandError(e, t))
      creating.current = false
      setBusy(false)
    }
  }

  /** Returns true to go ahead and add a second copy. */
  const confirmDuplicate = async (d: DownloadItem): Promise<boolean> => {
    type Choice = 'cancel' | 'show' | 'resume' | 'rename' | 'again'
    const choices: { id: Choice; label: string }[] = [
      { id: 'cancel', label: t('common.cancel') },
      { id: 'show', label: t('duplicate.showExisting') },
      ...(canResume(d) ? [{ id: 'resume' as const, label: t('duplicate.resumeExisting') }] : []),
      { id: 'rename', label: t('duplicate.changeName') },
      { id: 'again', label: t('duplicate.downloadAgain') }
    ]
    const i = await ask({
      title: t('duplicate.title'),
      body: d.state === 'completed' ? t('duplicate.bodyCompleted') : t('duplicate.bodyInProgress'),
      detail: d.name,
      tone: 'info',
      buttons: choices.map((c) => ({ label: c.label, kind: 'secondary' as const })),
      cancelIndex: 0
    })
    switch (choices[i]?.id) {
      case 'show':
        await openTool('properties', t, { download: d.id, name: d.name })
        await closeThisWindow()
        return false
      case 'resume':
        try {
          await core.resumeItem(d)
        } catch (e) {
          // Said here, and the window stays: the user asked for something
          // that did not happen.
          setError(commandError(e, t))
          return false
        }
        await watchProgress(d.id).catch(() => undefined)
        await closeThisWindow()
        return false
      case 'rename':
        // Back to the form: a different name or folder, then Download again.
        // The name is in the details, which open for it.
        setDetails(true)
        requestAnimationFrame(() => {
          nameRef.current?.focus()
          nameRef.current?.select()
        })
        return false
      case 'again':
        return true
      default:
        return false
    }
  }

  const toBatch = async (): Promise<void> => {
    await openTool('batch', t, { args: { text: urls.join('\n') } })
    await closeThisWindow()
  }

  const info = probe.state === 'ok' ? probe.info : null
  return (
    <Frame
      kind="add"
      fit
      onEnter={() => void create(true)}
      // While the download is being created, Cancel cannot take it back:
      // it waits rather than closing on a download that is about to exist
      // (GUI-004).
      cancellable={!busy}
      buttons={
        <>
          <button className="btn" disabled={busy} onClick={() => void closeThisWindow()}>{t('common.cancel')}</button>
          <span className="spacer" />
          <button className="btn" disabled={!single1 || busy || !shaValid} onClick={() => void create(false)} title={t('add.laterTip')}>
            {t('add.later')}
          </button>
          <button className="btn btn-primary" disabled={!single1 || busy || !shaValid} onClick={() => void create(true)}>
            {t('add.now')}
          </button>
        </>
      }
    >
      <WaitingNote />
      <Field label={t('add.url')} htmlFor="add-url">
        <input
          id="add-url"
          ref={urlRef}
          className="input"
          dir="ltr"
          value={url}
          spellCheck={false}
          placeholder="https://"
          onChange={(e) => setUrl(e.target.value)}
        />
      </Field>

      {unsupported === 'magnet' ? (
        // A magnet link belongs in the torrent window, which can show what is
        // in it. Offering it here is better than refusing a link that works.
        <div className="notice" role="status">
          <Magnet size={ICON.inline} aria-hidden="true" />
          <span>{t('add.magnetOpens')}</span>
          <button className="btn btn-sm" onClick={() => void openTool('torrent', t, { args: { magnet: url.trim() } }).then(closeThisWindow)}>
            {t('menu.addTorrent')}
          </button>
        </div>
      ) : (
        unsupported && (
          <div className="notice" role="status">
            <AlertTriangle size={ICON.inline} aria-hidden="true" />
            <span>{t('add.notALink')}</span>
          </div>
        )
      )}

      {stream && (
        <div className="notice" role="status">
          <Film size={ICON.inline} aria-hidden="true" />
          <span>{t('add.streamNote')}</span>
        </div>
      )}
      {stream && streamFacts.length > 0 && (
        <p className="stream-facts small muted" aria-live="polite">{streamFacts.join(' · ')}</p>
      )}
      {stream && streamRefused && (
        <p className="stream-refused small warn-text" role="status">
          <AlertTriangle size={ICON.inline} aria-hidden="true" /> {streamRefused}
        </p>
      )}
      {stream && details && (
        <Field label={t('add.fileType')} htmlFor="add-container">
          <select id="add-container" className="input" value={container} onChange={(e) => setContainer(e.target.value as MediaContainer)} aria-describedby={ffmpegReady === false ? 'add-container-hint' : undefined}>
            {MEDIA_CONTAINERS.map((c) => (
              <option key={c} value={c} disabled={needsFfmpeg(c) && ffmpegReady === false}>
                {t(`add.fileType.${c}`)}
              </option>
            ))}
          </select>
          {ffmpegReady === false && (
            <span id="add-container-hint" className="muted small">{t('add.fileTypeNeedsFfmpeg')}</span>
          )}
        </Field>
      )}

      {debridHost && route !== 'native' && (
        <div className="notice" role="status">
          <Sparkles size={ICON.inline} aria-hidden="true" />
          <span>{t('add.debridSupported')}</span>
        </div>
      )}

      {urls.length > 1 && (
        <div className="notice">
          <CopyPlus size={ICON.inline} aria-hidden="true" />
          <span>{t('add.manyUrls', { count: urls.length })}</span>
          <button className="btn btn-sm" onClick={() => void toBatch()}>{t('add.openInBatch')}</button>
        </div>
      )}

      {windowArgs().from_browser && single1 && quickSite(single1) && !(prefs.quickDownloadSites ?? []).includes(quickSite(single1) as string) && (
        <label className="check-row">
          <input type="checkbox" checked={trustSite} onChange={(e) => setTrustSite(e.target.checked)} />
          <span>
            {t('quick.trust', { site: quickSite(single1) as string })}
            <small>{t('quick.trustHelp')}</small>
          </span>
        </label>
      )}
      {/* data-probe: the probe's state, for the layout-stability checks (GUI-114); dev builds only. */}
      <div className="probe" aria-live="polite" aria-busy={probe.state === 'probing'} data-probe={import.meta.env.DEV ? probe.state : undefined}>
        {/* One link: its facts' box is there from the first frame and keeps
            its height through checking, the answer and a failure (they share
            one grid cell), so Download Now does not move when the answer
            arrives (GUI-001). */}
        {/* Quick Add: what the probe found, in one line that keeps its
            height from the first frame (checking, the answer, a failure). */}
        {single1 && !details && (
          <p className="add-summary">
            {info ? (
              <>
                <bdi className="add-summary-name">{info.file_name}</bdi>
                <span className="muted" aria-hidden="true">{' · '}</span>
                <span className="muted num" dir="ltr">{info.size !== null ? bytes(info.size, locale) : t('add.sizeUnknown')}</span>
              </>
            ) : probe.state === 'error' ? (
              <span className="warn-text">
                <AlertTriangle size={ICON.inline} aria-hidden="true" /> {t('add.probeFailed')}
              </span>
            ) : (
              <span className="muted">
                <Loader2 size={ICON.inline} className="spin" aria-hidden="true" /> {t('add.probing')}
              </span>
            )}
          </p>
        )}
        {single1 && details && (
          <div className="probe-slot">
            <dl className={'probe-facts' + (info ? '' : ' pending')} aria-hidden={probe.state === 'error' || undefined}>
              <dt>{t('add.fileName')}</dt>
              <dd>
                {info ? (
                  <bdi>{info.file_name}</bdi>
                ) : (
                  <span className="muted">
                    {probe.state !== 'error' && <Loader2 size={ICON.inline} className="spin" aria-hidden="true" />} {t('add.probing')}
                  </span>
                )}
              </dd>
              <dt>{t('add.size')}</dt>
              <dd className="num" dir="ltr">{info ? (info.size !== null ? bytes(info.size, locale) : t('add.sizeUnknown')) : '…'}</dd>
              <dt>{t('add.host')}</dt>
              <dd dir="ltr">{info ? host(info.final_url) : host(single1)}</dd>
              <dt>{t('add.type')}</dt>
              <dd>{info ? (detected ? categoryLabel(detected, t) : '—') : '…'}{info?.content_type ? <span className="muted" dir="ltr"> · {info.content_type}</span> : null}</dd>
              <dt>{t('add.resume')}</dt>
              <dd>{info ? (info.range_capable ? t('add.resumeYes') : t('add.resumeNo')) : '…'}</dd>
            </dl>
            {probe.state === 'error' && (
              <div className="probe-failed">
                <span className="warn-text">
                  <AlertTriangle size={ICON.inline} aria-hidden="true" /> {t('add.probeFailed')}
                </span>
                <details>
                  <summary>{t('add.probeDetails')}</summary>
                  <span className="muted small">{probe.text}</span>
                  <code className="mono small" dir="ltr">{probe.detail}</code>
                </details>
              </div>
            )}
          </div>
        )}
        {info && isWebPage(info.content_type) && (
          // Not a file: say so before anything is created, rather than save
          // the page's HTML as if it were the download.
          <p className="add-page-note warn-text" role="status">
            <AlertTriangle size={ICON.inline} aria-hidden="true" /> {t('add.webPage')}
          </p>
        )}
      </div>

      {/* A name already taken is never hidden behind the details: the Core
          numbers it, and the user sees that before Download Now (GUI-018). */}
      {!details && preview?.renamed && (
        <p className="resolved small muted" aria-live="polite" title={preview.folder + WIN_SEP + preview.file_name}>
          {t('add.willRename')} <bdi dir="ltr" className="path">{preview.file_name}</bdi>
        </p>
      )}
      <button className="disclosure add-details" aria-expanded={details} aria-controls="add-details" onClick={() => setDetails((d) => !d)}>
        {details ? <ChevronDown size={ICON.inline} aria-hidden="true" /> : <ChevronRight size={ICON.inline} className="flip-rtl" aria-hidden="true" />}
        {details ? t('add.hideDetails') : t('add.showDetails')}
      </button>
      {details && (
      <div id="add-details" className="add-details-body">
      <Field label={t('add.saveAs')} htmlFor="add-name">
        <input id="add-name" ref={nameRef} className="input" value={name} placeholder={info?.file_name ?? t('add.saveAsAuto')} onChange={(e) => setName(e.target.value)} />
      </Field>
      <Field label={t('add.saveTo')} htmlFor="add-dir">
        <div className="input-row">
          <input id="add-dir" className="input" dir="ltr" value={dir} placeholder={preview?.folder ?? view.defaultDir} onChange={(e) => setDir(e.target.value)} />
          <button className="btn" onClick={() => void chooseFolder(dir || view.defaultDir).then((p) => p && setDir(p))}>
            <FolderOpen size={ICON.inline} aria-hidden="true" /> {t('common.browse')}
          </button>
        </div>
      </Field>
      {preview ? (
        <p className="resolved small muted" aria-live="polite" title={preview.folder + WIN_SEP + preview.file_name}>
          {/* The folder is already in Save to (its placeholder); the name,
              with any number the Core added, is what matters here. */}
          {preview.renamed ? t('add.willRename') : t('add.willSave')}{' '}
          <bdi dir="ltr" className="path">{preview.file_name}</bdi>
        </p>
      ) : (
        // Its line kept while the Core works it out, so nothing below moves.
        single1 && <p className="resolved small muted" aria-hidden="true">{' '}</p>
      )}
      <div className="field-pair">
        <Field label={t('add.category')} htmlFor="add-cat">
          <select id="add-cat" className="input" value={category} onChange={(e) => setCategory(e.target.value)}>
            <option value="">{detected ? t('add.categoryAutoDetected', { category: categoryLabel(detected, t) }) : t('add.categoryAuto')}</option>
            {view.categories.map((c) => (
              <option key={c.id} value={c.id}>{categoryLabel(c, t)}</option>
            ))}
          </select>
        </Field>
        <Field label={t('add.queue')} htmlFor="add-queue">
          {/* Unchosen is its own choice: a rule may pick the queue (B3), so
              showing Main here would say something the request does not. */}
          <select id="add-queue" className="input" value={queue ?? ''} onChange={(e) => setQueue(e.target.value === '' ? null : Number(e.target.value))}>
            <option value="">{t('add.queueAuto')}</option>
            {view.queues.map((q) => (
              <option key={q.id} value={q.id}>{queueLabel(q, t)}</option>
            ))}
          </select>
        </Field>
      </div>

      <button className="disclosure" aria-expanded={advanced} onClick={() => setAdvanced((a) => !a)}>
        {advanced ? <ChevronDown size={ICON.inline} aria-hidden="true" /> : <ChevronRight size={ICON.inline} className="flip-rtl" aria-hidden="true" />}
        {t('add.advanced')}
      </button>
      {advanced && (
        <div className="advanced">
          <fieldset className="radio-group">
          <legend>{t('add.transferGroup')}</legend>
          <RouteSelect id="add-route" value={route} onChange={setRoute} />
          <Field label={t('priority.label')} htmlFor="add-priority">
            <select id="add-priority" className="input narrow" value={priority} onChange={(e) => setPriority(e.target.value as Priority)}>
              {PRIORITIES.map((p) => (
                <option key={p} value={p}>
                  {t(PRIORITY_LABEL[p])}
                </option>
              ))}
            </select>
          </Field>
          <Field label={t('props.speedLimit')} htmlFor="add-limit">
            <SpeedLimitSelect id="add-limit" value={limit} onChange={setLimit} />
          </Field>
          <label className="check-row">
            <input type="checkbox" checked={single} onChange={(e) => setSingle(e.target.checked)} />
            <span>
              {t('add.singleConnection')}
              <small>{t('add.singleConnectionHelp')}</small>
            </span>
          </label>
          {view.settings.metered_networks === 'ask' && (
            <label className="check-row">
              <input type="checkbox" checked={metered} onChange={(e) => setMetered(e.target.checked)} />
              <span>
                {t('add.allowMetered')}
                <small>{t('add.allowMeteredHelp')}</small>
              </span>
            </label>
          )}
          </fieldset>
          <Field label={t('add.checksum')} help={t('add.checksumHelp')} htmlFor="add-sha">
            <span className="input-row">
              <select className="input narrow" aria-label={t('add.checksumAlgorithm')} value={algo} onChange={(e) => setShaAlgo(e.target.value as ChecksumAlgorithm)}>
                <option value="sha256">SHA-256</option>
                <option value="sha512">SHA-512</option>
                <option value="md5">MD5</option>
              </select>
              <input id="add-sha" className={'input mono' + (shaValid ? '' : ' invalid')} dir="ltr" value={sha} spellCheck={false} placeholder={t('add.sha256Placeholder')} onChange={(e) => setSha(e.target.value)} aria-invalid={!shaValid} />
            </span>
          </Field>
          <fieldset className="radio-group">
            <legend>{t('add.request')}</legend>
            <p className="field-help">{t('add.requestHelp')}</p>
            <Field label={t('add.referer')} htmlFor="add-referer">
              <input id="add-referer" className="input" dir="ltr" value={referer} spellCheck={false} placeholder="https://" onChange={(e) => setReferer(e.target.value)} />
            </Field>
            <Field label={t('add.cookie')} htmlFor="add-cookie">
              <input id="add-cookie" className="input mono" dir="ltr" type="password" autoComplete="off" value={cookie} spellCheck={false} onChange={(e) => setCookie(e.target.value)} />
            </Field>
            <Field label={t('add.userAgent')} htmlFor="add-ua">
              <input id="add-ua" className="input" dir="ltr" value={userAgent} spellCheck={false} onChange={(e) => setUserAgent(e.target.value)} />
            </Field>
            <Field label={t('add.headers')} help={t('add.headersHelp')} htmlFor="add-headers">
              <textarea id="add-headers" className="input mono" dir="ltr" rows={2} value={headerText} spellCheck={false} placeholder="X-Token: …" onChange={(e) => setHeaderText(e.target.value)} />
            </Field>
            <Field label={t('options.connections.loginUser')} htmlFor="add-login-user">
              <input id="add-login-user" className="input" dir="ltr" autoComplete="off" value={loginUser} onChange={(e) => setLoginUser(e.target.value)} />
            </Field>
            {loginUser.trim() && (
              <Field label={t('options.connections.loginPassword')} htmlFor="add-login-pass">
                <input id="add-login-pass" className="input" dir="ltr" type="password" autoComplete="new-password" value={loginPass} onChange={(e) => setLoginPass(e.target.value)} />
              </Field>
            )}
            <label className="check-row">
              <input type="checkbox" checked={strict} onChange={(e) => setStrict(e.target.checked)} />
              <span>
                {t('add.strictResume')}
                <small>{t('add.strictResumeHelp')}</small>
              </span>
            </label>
          </fieldset>
        </div>
      )}
      </div>
      )}

      {queuedAck && (
        <div className="notice" role="status">
          <ListOrdered size={ICON.inline} aria-hidden="true" />
          <span>{t('add.queuedAck', { queue: queuedAck })}</span>
        </div>
      )}
      {starting && !queuedAck && (
        <div className="notice add-starting" role="status">
          <Loader2 size={ICON.inline} className="spin" aria-hidden="true" />
          <span>{t('add.starting')}</span>
        </div>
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

/** A language tag as the user's language names it (`de` → "German"), else the tag. */
function languageName(tag: string, locale: string): string {
  try {
    return new Intl.DisplayNames([locale], { type: 'language' }).of(tag) ?? tag
  } catch {
    return tag
  }
}
