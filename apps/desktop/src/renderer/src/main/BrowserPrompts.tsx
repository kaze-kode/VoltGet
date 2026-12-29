// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Questions only the user at this computer may answer: a browser asking to
 * connect, a plain-HTTP download waiting for "Download anyway", and a link the
 * user chose "Download with VoltGet" on in the browser (the Add Download
 * window, filled in, to confirm — see [`reviewLinks`]). One at a
 * time, oldest first; anything still waiting when VoltGet opens is asked
 * again. When a question arrives while VoltGet is in the notification area,
 * the window comes forward — this is input the user has to give.
 */

import { useCallback, useEffect, useRef, useState } from 'react'
import { usePrefs } from '../app/context'
import { core } from '../tauri/native'
import { newRequest } from '../tauri/contract'
import { isQuickSite, isWebPage, quickSite } from '../model/quickDownload'
import { useToastSpec } from '../ui/Toasts'
import { Link2, ShieldAlert } from 'lucide-react'
import { useT, type T } from '../i18n'
import { useFocusTrap } from '../ui/focusTrap'
import { browserApi, browserEvents, browserName, isTauri, type HeldDownload, type PendingPairing, type ReviewLink } from '../tauri/browser'
import { showMainWindow } from '../tauri/native'
import { openTool } from '../app/windows'
import { commandError } from '../app/errors'
import { useToast } from '../ui/Toasts'

type Prompt = { kind: 'pairing'; p: PendingPairing; deadline: number } | { kind: 'insecure'; h: HeldDownload }

const key = (x: Prompt): string => (x.kind === 'pairing' ? 'p:' + x.p.pairing_id : 'h:' + x.h.download_id)

/**
 * "Download with VoltGet" in the browser: VoltGet's own Add Download window
 * with the link filled in — and what the browser would have sent for it —
 * for the user to see what it is (a file, or a web page) and confirm; Add
 * Batch for several. Nothing is created until they do.
 */
export function reviewLinks(links: ReviewLink[], t: T): Promise<void> {
  if (links.length === 1) {
    const l = links[0]
    return openTool('add', t, { args: { url: l.url, referrer: l.referrer, cookie: l.cookie, user_agent: l.user_agent, name: l.file_name, from_browser: true } })
  }
  // Several ("Download all links", ENG-085): Add Batch, to choose which; what
  // the browser sent with each link goes with it.
  return openTool('batch', t, {
    args: { text: links.map((l) => l.url).join('\n'), links: links.map((l) => ({ url: l.url, referrer: l.referrer, cookie: l.cookie, user_agent: l.user_agent })) }
  })
}

export function BrowserPrompts(): JSX.Element | null {
  const t = useT()
  const { prefs } = usePrefs()
  const sites = useRef(prefs.quickDownloadSites)
  sites.current = prefs.quickDownloadSites
  const toastSpec = useToastSpec()
  // What the browser asked for and could not be shown is said (GUI-039).
  const toast = useToast()
  const failed = useRef<(e: unknown) => void>(() => undefined)
  failed.current = (e: unknown): void => toast(commandError(e, t).text, 'warn', undefined, commandError(e, t).detail)
  const [queue, setQueue] = useState<Prompt[]>([])
  const add = useCallback((x: Prompt) => {
    setQueue((q) => (q.some((y) => key(y) === key(x)) ? q : [...q, x]))
    void showMainWindow().catch(() => undefined)
  }, [])
  const drop = useCallback((k: string) => setQueue((q) => q.filter((y) => key(y) !== k)), [])

  useEffect(() => {
    if (!isTauri()) return
    const unlisten: Array<() => void> = []
    const unlistenReady: Promise<unknown>[] = []
    let live = true
    const track = (p: Promise<() => void>): void => {
      unlistenReady.push(p)
      void p.then((u) => (live ? unlisten.push(u) : u()))
    }
    const pairing = (p: PendingPairing): Prompt => ({ kind: 'pairing', p, deadline: Date.now() + p.expires_in_secs * 1000 })
    track(browserEvents.onPairingRequested((p) => add(pairing(p))))
    track(browserEvents.onPairingResolved((id) => drop('p:' + id)))
    track(browserEvents.onInsecureHeld((h) => add({ kind: 'insecure', h })))
    track(browserEvents.onInsecureResolved((id) => drop('h:' + id)))
    // The Add window is owned by the main window: from the tray, the main
    // window comes back first, so Add opens in front and takes the keyboard
    // (GUI-008), as a video choice does.
    // A site the user trusts for quick download (GUI-019): the file starts
    // now, with the current defaults, and an Undo; a web page, a plain-HTTP
    // link or a link that cannot be checked is asked as before.
    const quick = async (l: ReviewLink): Promise<boolean> => {
      const context = { referrer: l.referrer ?? null, cookie: l.cookie ?? null, user_agent: l.user_agent ?? null }
      const info = await core.probe(l.url, context).catch(() => null)
      // The file itself must be https too: a redirect to plain http is asked.
      if (!info || isWebPage(info) || !quickSite(info.final_url)) return false
      const id = await core.create(newRequest(l.url, { referer: context.referrer, cookie: context.cookie, user_agent: context.user_agent, file_name: l.file_name || null, start_immediately: true }))
      toastSpec({
        text: t('quick.started', { name: info.file_name, site: quickSite(l.url) ?? '' }),
        kind: 'ok',
        duration: 10000,
        actions: [{ label: t('common.undo'), onClick: () => void core.remove(id, true).catch((e) => failed.current(e)) }]
      })
      return true
    }
    track(
      browserEvents.onReview((links) => {
        if (links.length === 1 && isQuickSite(links[0].url, sites.current)) {
          void quick(links[0])
            .then((done) => (done ? undefined : showMainWindow().catch(() => undefined).then(() => reviewLinks(links, t))))
            .catch((e) => failed.current(e))
          return
        }
        void showMainWindow()
          .catch(() => undefined)
          .then(() => reviewLinks(links, t))
          .catch((e) => failed.current(e))
      })
    )
    // A video choice from the browser: Add Download, in its confirmation
    // view, with what was chosen. Nothing is created until the user starts it.
    track(
      browserEvents.onConfirmDownload((view) => {
        void showMainWindow().catch(() => undefined)
        void openTool('add', t, { args: { confirm_id: view.confirm_id } }).catch((e) => failed.current(e))
      })
    )
    // Listening: what the browser sent while this page was still loading (a
    // cold start from the browser) is handed over now (GUI-009).
    void Promise.all(unlistenReady).then(() => browserApi.promptsReady().catch(() => undefined))
    void browserApi.pendingPairings().then((list) => list.forEach((p) => add(pairing(p))))
    void browserApi.heldDownloads().then((list) => list.forEach((h) => add({ kind: 'insecure', h })))
    return () => {
      live = false
      unlisten.forEach((u) => u())
    }
  }, [add, drop, t])

  const current = queue[0]
  if (!current) return null
  return current.kind === 'pairing' ? (
    <PairingDialog key={key(current)} prompt={current} done={() => drop(key(current))} />
  ) : (
    <InsecureDialog key={key(current)} held={current.h} done={() => drop(key(current))} />
  )
}

function useSecondsLeft(deadline: number): number {
  const [now, setNow] = useState(Date.now())
  useEffect(() => {
    const h = setInterval(() => setNow(Date.now()), 500)
    return () => clearInterval(h)
  }, [])
  return Math.max(0, Math.ceil((deadline - now) / 1000))
}

function PairingDialog({ prompt, done }: { prompt: Extract<Prompt, { kind: 'pairing' }>; done: () => void }): JSX.Element {
  const t = useT()
  const left = useSecondsLeft(prompt.deadline)
  const [error, setError] = useState('')
  const [busy, setBusy] = useState(false)
  const box = useRef<HTMLDivElement>(null)
  // Deny first: Enter must never approve a connection by accident.
  const deny = useRef<HTMLButtonElement>(null)
  useFocusTrap(box, deny)
  useEffect(() => {
    if (left === 0) done()
  }, [left, done])
  const answer = async (approve: boolean): Promise<void> => {
    setBusy(true)
    try {
      await browserApi.resolvePairing(prompt.p.pairing_id, approve)
      done()
    } catch (e) {
      setError(commandError(e, t).text)
      setBusy(false)
    }
  }
  const name = browserName(prompt.p.browser)
  return (
    <div className="backdrop">
      <div ref={box} className="dialog confirm info" role="alertdialog" aria-modal="true" aria-labelledby="pair-title" aria-describedby="pair-body" onKeyDown={(e) => e.key === 'Escape' && void answer(false)}>
        <div className="c-head">
          <span className="c-icon"><Link2 size={18} /></span>
          <h2 id="pair-title">{t('pairing.title', { browser: name })}</h2>
        </div>
        <p className="c-body" id="pair-body">{t('pairing.body')}</p>
        <div className="pair-code">
          <small>{t('pairing.code')}</small>
          <span dir="ltr">{prompt.p.code}</span>
        </div>
        <p className="p-meta">
          <span dir="ltr">{name} {prompt.p.browser_version.split('.')[0]}</span>
          <span aria-live="off">{t('pairing.expires', { seconds: left })}</span>
        </p>
        {error && <p className="c-body prompt-error">{error}</p>}
        <div className="dialog-buttons">
          <button ref={deny} className="btn" disabled={busy} onClick={() => void answer(false)}>{t('pairing.deny')}</button>
          <button className="btn btn-primary" disabled={busy} onClick={() => void answer(true)}>{t('pairing.allow')}</button>
        </div>
      </div>
    </div>
  )
}

function InsecureDialog({ held, done }: { held: HeldDownload; done: () => void }): JSX.Element {
  const t = useT()
  const [trust, setTrust] = useState(false)
  const [error, setError] = useState('')
  const [busy, setBusy] = useState(false)
  const box = useRef<HTMLDivElement>(null)
  const cancelBtn = useRef<HTMLButtonElement>(null)
  // Focus starts on Cancel: the safe choice is the default one.
  useFocusTrap(box, cancelBtn)
  const decide = async (download: boolean): Promise<void> => {
    setBusy(true)
    try {
      await browserApi.decideInsecure(held.download_id, download ? { action: 'download', trust_site: trust } : { action: 'cancel' })
      done()
    } catch (e) {
      setError(commandError(e, t).text)
      setBusy(false)
    }
  }
  return (
    <div className="backdrop">
      <div ref={box} className="dialog confirm warn" role="alertdialog" aria-modal="true" aria-labelledby="insecure-title" aria-describedby="insecure-body" onKeyDown={(e) => e.key === 'Escape' && void decide(false)}>
        <div className="c-head">
          <span className="c-icon"><ShieldAlert size={18} /></span>
          <h2 id="insecure-title">{t('insecure.title')}</h2>
        </div>
        <p className="c-body" id="insecure-body">{t('insecure.body')}</p>
        <div className="c-detail" dir="ltr">
          {held.file_name ? `${held.file_name} · ` : ''}
          {held.host}
        </div>
        {held.private && <p className="c-body muted">{t('insecure.private')}</p>}
        {held.host && (
          <label className="check-row">
            <input type="checkbox" checked={trust} onChange={(e) => setTrust(e.target.checked)} />
            <span>{t('insecure.trust', { host: held.host })}</span>
          </label>
        )}
        {error && <p className="c-body prompt-error">{error}</p>}
        <div className="dialog-buttons">
          <button ref={cancelBtn} className="btn" disabled={busy} onClick={() => void decide(false)}>{t('common.cancel')}</button>
          <button className="btn btn-primary" disabled={busy} onClick={() => void decide(true)}>{t('insecure.anyway')}</button>
        </div>
      </div>
    </div>
  )
}
