// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Refresh Download Address (GUI-120, ENG-045): a download whose link expired
 * — a signed link past its time, a page that hands out a new address each
 * visit, a session that ended — continues from a new link for the same file,
 * keeping what is already downloaded.
 *
 * The new link comes two ways: pasted, or taken from the browser again ("Get
 * It from the Browser": VoltGet opens the page the file came from, and the
 * next link the browser sends from that site comes here, with what the
 * browser sends with it — its cookie, the page, its user agent — instead of
 * becoming a new download).
 *
 * The Core decides, never this dialog (`refresh_check`): it asks the new link
 * as the download would and judges it as it judges a mirror — the same file
 * by a trusted checksum, the same strong version tag, or samples of the bytes
 * on disk fetched again and compared; another size is another file. Only a
 * link shown to be the same file continues (`refresh_apply`); one that cannot
 * be shown to be can only start over, and only when the user says so; one
 * that is a different file changes nothing. Automatic recovery (the universal
 * resolver, ahead-of-expiry refresh, ENG-044) is untouched: this is the
 * user's own way in when it could not help.
 *
 *   ┌ Refresh Download Address ─────────────────────┐
 *   │ video.mkv · 1.2 GB of 3.4 GB downloaded       │
 *   │ New link [ https://…                       ]  │
 *   │ [Get It from the Browser]                     │
 *   │ It is the same file (by its version tag).     │
 *   │                   [Cancel] [Continue]         │
 *   └───────────────────────────────────────────────┘
 */
import { useEffect, useId, useRef, useState } from 'react'
import { Globe, Link2, Loader2 } from 'lucide-react'
import { listen } from '@tauri-apps/api/event'
import { useI18n, type MessageKey } from '../i18n'
import { bytes, ltr } from '../i18n/format'
import { commandError } from '../app/errors'
import { openTool } from '../app/windows'
import { platform, type Compatibility, type RefreshContext } from '../tauri/platform'
import { takeRecentLink } from '../tauri/clipboard'
import type { DownloadItem } from '../tauri/store'
import { useFocusTrap } from '../ui/focusTrap'
import { ICON } from '../ui/icons'

const ADDRESS = /^(https?|ftps?|ftpes):\/\/\S+$/i

/** What each verdict lets the user do, and how it is said. */
const VERDICT: Record<Compatibility, { key: MessageKey; next: 'continue' | 'startOver' | 'none' }> = {
  same_by_checksum: { key: 'refresh.same.checksum', next: 'continue' },
  same_by_validator: { key: 'refresh.same.validator', next: 'continue' },
  same_by_fingerprint: { key: 'refresh.same.fingerprint', next: 'continue' },
  same_by_size_and_date_confirmed: { key: 'refresh.same.confirmed', next: 'continue' },
  unproven: { key: 'refresh.unproven', next: 'startOver' },
  unknown: { key: 'refresh.unknown', next: 'startOver' },
  different: { key: 'refresh.different', next: 'none' }
}

/** The link the browser sent for this download (`voltget://browser_refresh_captured`). */
interface Captured extends RefreshContext {
  download_id: number
  url: string
}

type Step =
  | { kind: 'enter' }
  | { kind: 'waiting'; opened: boolean }
  | { kind: 'checking' }
  | { kind: 'verdict'; compat: Compatibility; reason: string | null }
  | { kind: 'using' }

export function RefreshAddressDialog({ d, onClose, onDone }: { d: DownloadItem; onClose: () => void; onDone: (resumed: boolean) => void }): JSX.Element {
  const { t, locale } = useI18n()
  const [url, setUrl] = useState(() => {
    const copied = takeRecentLink()
    return copied && copied !== d.url ? copied : ''
  })
  // What the browser sent with the link, when it came from there.
  const [context, setContext] = useState<RefreshContext | null>(null)
  const [step, setStep] = useState<Step>({ kind: 'enter' })
  const [error, setError] = useState('')
  // The last verdict, still shown while it is acted on.
  const last = useRef<Compatibility | null>(null)
  const box = useRef<HTMLDivElement>(null)
  const input = useRef<HTMLInputElement>(null)
  useFocusTrap(box, input)
  const titleId = useId()
  const inputId = useId()
  const errorId = useId()

  const valid = ADDRESS.test(url.trim()) && url.trim() !== d.url
  const why = !url.trim() ? null : url.trim() === d.url ? t('refresh.sameAddress') : !ADDRESS.test(url.trim()) ? t('refresh.notAddress') : null

  // Whatever way it closes: the Core forgets the checked link (and the
  // browser's cookie with it), and the browser's links are new downloads again.
  const done = useRef(false)
  const close = (): void => {
    if (!done.current) {
      done.current = true
      void platform.refreshCancel(d.id).catch(() => undefined)
      void platform.refreshDisarm(d.id).catch(() => undefined)
    }
    onClose()
  }
  useEffect(
    () => () => {
      if (!done.current) {
        void platform.refreshCancel(d.id).catch(() => undefined)
        void platform.refreshDisarm(d.id).catch(() => undefined)
      }
    },
    [d.id]
  )

  const check = async (link: string, ctx: RefreshContext | null): Promise<void> => {
    setError('')
    setStep({ kind: 'checking' })
    try {
      const r = await platform.refreshCheck(d.id, link.trim(), ctx)
      last.current = r.compatibility
      setStep({ kind: 'verdict', compat: r.compatibility, reason: r.reason ?? null })
    } catch (e) {
      setError(commandError(e, t).text)
      setStep({ kind: 'enter' })
    }
  }

  // The browser's link for this download: filled in and checked at once.
  const checkRef = useRef(check)
  checkRef.current = check
  useEffect(() => {
    let off: (() => void) | undefined
    let live = true
    void listen<Captured>('voltget://browser_refresh_captured', (e) => {
      const c = e.payload
      if (!c || c.download_id !== d.id) return
      const ctx: RefreshContext = { referrer: c.referrer ?? null, cookie: c.cookie ?? null, user_agent: c.user_agent ?? null }
      setUrl(c.url)
      setContext(ctx)
      void checkRef.current(c.url, ctx)
    }).then((u) => (live ? (off = u) : u()))
    return () => {
      live = false
      off?.()
    }
  }, [d.id])

  const fromBrowser = async (): Promise<void> => {
    setError('')
    try {
      const opened = await platform.refreshArm(d.id)
      setStep({ kind: 'waiting', opened })
    } catch (e) {
      setError(commandError(e, t).text)
    }
  }

  const use = async (restart: boolean): Promise<void> => {
    if (step.kind !== 'verdict') return
    const at = step
    setStep({ kind: 'using' })
    try {
      await platform.refreshApply(d.id, restart)
      done.current = true
      void platform.refreshDisarm(d.id).catch(() => undefined)
      onDone(!restart)
      onClose()
    } catch (e) {
      setError(commandError(e, t).text)
      setStep(at)
    }
  }

  // A link the browser sent that is another file: it was meant as a
  // download, so it can still be one, with what the browser sent with it.
  const addNew = async (): Promise<void> => {
    await openTool('add', t, { args: { url: url.trim(), referrer: context?.referrer ?? null, cookie: context?.cookie ?? null, user_agent: context?.user_agent ?? null } }).catch(() => undefined)
    close()
  }

  const verdict = step.kind === 'verdict' ? VERDICT[step.compat] : step.kind === 'using' && last.current ? VERDICT[last.current] : null
  const busy = step.kind === 'checking' || step.kind === 'using'
  const progress = d.total ? t('refresh.progress', { done: bytes(d.done, locale), total: bytes(d.total, locale) }) : t('refresh.progressUnknown', { done: bytes(d.done, locale) })

  return (
    <div className="backdrop" onMouseDown={() => !busy && close()}>
      <div
        ref={box}
        className="dialog refresh-dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        onMouseDown={(e) => e.stopPropagation()}
        onKeyDown={(e) => {
          if (e.key === 'Escape') {
            e.stopPropagation()
            if (!busy) close()
          }
        }}
      >
        <div className="c-head">
          <span className="c-icon" aria-hidden="true"><Link2 size={18} /></span>
          <h2 id={titleId}>{t('refresh.title')}</h2>
        </div>
        <p className="refresh-file">
          <bdi>{d.name}</bdi> · {progress}
        </p>
        <p className="opt-help">{t('refresh.help')}</p>
        <form
          onSubmit={(e) => {
            e.preventDefault()
            if ((step.kind === 'enter' || step.kind === 'waiting') && valid) void check(url, context)
          }}
        >
          <label className="field-label" htmlFor={inputId}>{t('refresh.newLink')}</label>
          <input
            ref={input}
            id={inputId}
            className="input"
            dir="ltr"
            spellCheck={false}
            placeholder="https://"
            value={url}
            disabled={busy || step.kind === 'verdict'}
            aria-invalid={why || error ? true : undefined}
            aria-describedby={why || error ? errorId : undefined}
            onChange={(e) => {
              setError('')
              // A link typed here is the user's own: nothing the browser sent goes with it.
              setContext(null)
              setUrl(e.target.value)
            }}
          />
          <p className="small muted refresh-old" title={d.url}>
            {t('refresh.oldLink')} <bdi dir="ltr">{ltr(d.url)}</bdi>
          </p>
          {(step.kind === 'enter' || step.kind === 'waiting') && (
            <button type="button" className="btn btn-sm refresh-browser" disabled={busy} onClick={() => void fromBrowser()}>
              <Globe size={ICON.inline} aria-hidden="true" /> {t('refresh.fromBrowser')}
            </button>
          )}
          {step.kind === 'waiting' && (
            <p className="refresh-status" role="status">
              <Loader2 size={ICON.inline} className="spin" aria-hidden="true" /> {step.opened ? t('refresh.waitingBrowser') : t('refresh.waitingNoPage')}
            </p>
          )}
          {context && step.kind !== 'enter' && step.kind !== 'waiting' && <p className="small muted">{t('refresh.captured')}</p>}
          {(why || error) && (
            <p id={errorId} className="field-error" role="alert">
              {error || why}
            </p>
          )}
          {step.kind === 'checking' && (
            <p className="refresh-status" role="status">
              <Loader2 size={ICON.inline} className="spin" aria-hidden="true" /> {t('refresh.checking')}
            </p>
          )}
          {verdict && (
            <p className={'refresh-verdict ' + verdict.next} role="status">
              {t(verdict.key)}
            </p>
          )}
          {step.kind === 'verdict' && step.reason && (
            <p className="small muted" dir="ltr">
              {step.reason}
            </p>
          )}
          <div className="dialog-buttons">
            <button type="button" className="btn" disabled={busy} onClick={close}>
              {step.kind === 'verdict' && verdict?.next === 'none' ? t('common.close') : t('common.cancel')}
            </button>
            {step.kind === 'enter' || step.kind === 'waiting' || step.kind === 'checking' ? (
              <button type="submit" className="btn btn-primary" disabled={busy || !valid}>
                {t('refresh.check')}
              </button>
            ) : verdict?.next === 'continue' ? (
              <button type="button" className="btn btn-primary" disabled={busy} onClick={() => void use(false)}>
                {t('refresh.continue')}
              </button>
            ) : verdict?.next === 'startOver' ? (
              <button type="button" className="btn btn-danger" disabled={busy} onClick={() => void use(true)}>
                {t('refresh.startOver')}
              </button>
            ) : context ? (
              <button type="button" className="btn btn-primary" disabled={busy} onClick={() => void addNew()}>
                {t('refresh.addNew')}
              </button>
            ) : null}
          </div>
        </form>
      </div>
    </div>
  )
}
