// SPDX-License-Identifier: AGPL-3.0-only
/**
 * About's Check for Updates (owner directive, V1.0 final polish): the button
 * beside Tell a Friend, and under them one answer, said plainly.
 *
 * Every answer comes from the updater (`updater.rs`, `voltget-update`), which
 * reads the release manifest from the build's configured source over HTTPS
 * and compares versions numerically against the installed one. Nothing here
 * decides a version or invents a result:
 *
 * - "You're up to date!" only after a check that succeeded and found nothing
 *   newer;
 * - "A new version … is available!" with both versions, and View Update,
 *   which opens the update dialog — nothing is downloaded or installed until
 *   the user says so there;
 * - "Couldn't check for updates right now." when the check failed (offline,
 *   timeout, the server, a malformed answer), with Retry — never "up to date";
 * - a build with no update source says exactly that.
 *
 * One check at a time: the button is disabled from the click until the
 * answer, and the Core merges a second request into the one running.
 * Automatic checks are the updater's own schedule; About adds none.
 */

import { useState, type ReactNode } from 'react'
import { AlertTriangle, ArrowUpCircle, CheckCircle2, Info, Loader2, RefreshCw } from 'lucide-react'
import { useI18n } from '../i18n'
import { ltr } from '../i18n/format'
import { productVersion } from '../app/version'
import { useUpdateStatus } from '../app/useUpdate'
import { faultText, updateLine } from '../model/updateView'
import { showMainWindow } from '../tauri/native'
import { openUpdateDialog, updateApi, type UpdateStatus } from '../tauri/update'
import { Glyph, ICON } from '../ui/icons'

/** What About shows under its buttons. */
export type AboutUpdateView =
  | { kind: 'checking' }
  | { kind: 'current'; version: string }
  | { kind: 'available'; current: string; latest: string }
  | { kind: 'failed'; offline: boolean; fault: UpdateStatus['fault'] }
  | { kind: 'unconfigured' }
  /** Downloading, ready, a rejected package…: the updater's own line, and View. */
  | { kind: 'progress'; status: UpdateStatus }

/** States in which another check makes no sense: the updater is busy with a release. */
const BUSY = new Set(['checking', 'downloading', 'verifying', 'installing'])

/**
 * The view for an updater status. `asked`: the user clicked Check in this
 * window; an earlier automatic result is not presented as an answer to it.
 * `sending`: the click is on its way. `errored`: the command itself failed.
 */
export function aboutUpdateView(s: UpdateStatus | null, asked: boolean, sending: boolean, errored: boolean): AboutUpdateView | null {
  // A build with no update source says so at once, as Options does, rather
  // than offering a check that can only fail (GUI-068).
  if (s && !s.configured) return { kind: 'unconfigured' }
  if (sending || s?.state === 'checking') return { kind: 'checking' }
  if (s?.state === 'available' && s.release) return { kind: 'available', current: s.current_version, latest: s.release.version }
  if (s && (s.state === 'downloading' || s.state === 'verifying' || s.state === 'ready' || s.state === 'installing')) return { kind: 'progress', status: s }
  if (s?.state === 'failed' && (s.security || s.release)) return { kind: 'progress', status: s }
  if (!asked) return null
  if (errored || !s) return { kind: 'failed', offline: true, fault: null }
  if (s.state === 'up_to_date') return { kind: 'current', version: s.current_version }
  if (s.state === 'failed' && s.fault === 'not_configured') return { kind: 'unconfigured' }
  if (s.state === 'failed') return { kind: 'failed', offline: s.fault === 'offline' || s.fault === 'timeout' || s.fault === null, fault: s.fault }
  return null
}

const v = (version: string): string => ltr(`V${productVersion(version)}`)

/** The action row (Tell a Friend comes in as `children`, first) and the answer under it. */
export function AboutUpdate({ children }: { children?: ReactNode }): JSX.Element {
  const { t } = useI18n()
  const live = useUpdateStatus()
  const [answer, setAnswer] = useState<UpdateStatus | null>(null)
  const [asked, setAsked] = useState(false)
  const [sending, setSending] = useState(false)
  const [errored, setErrored] = useState(false)
  // The newer of what the event said and what the command answered.
  const s = live && answer ? (answer.seq > live.seq ? answer : live) : (live ?? answer)
  const view = aboutUpdateView(s, asked, sending, errored)
  const busy = sending || (!!s && BUSY.has(s.state)) || view?.kind === 'unconfigured'

  const check = async (): Promise<void> => {
    if (busy) return
    setAsked(true)
    setErrored(false)
    setSending(true)
    try {
      setAnswer(await updateApi.check())
    } catch {
      setErrored(true)
    } finally {
      setSending(false)
    }
  }
  const viewUpdate = (): void => {
    void showMainWindow()
      .then(() => openUpdateDialog())
      .catch(() => undefined)
  }

  return (
    <>
      <div className="about-actions">
        {children}
        <button type="button" className="btn btn-invite" disabled={busy} aria-busy={view?.kind === 'checking'} onClick={() => void check()}>
          <Glyph icon={RefreshCw} size={ICON.control} />
          {t('about.checkUpdates')}
        </button>
      </div>
      <div className="about-update-slot" role="status" aria-live="polite">
        {view && <AboutUpdateCard view={view} onRetry={() => void check()} onView={viewUpdate} />}
      </div>
    </>
  )
}

function AboutUpdateCard({ view, onRetry, onView }: { view: AboutUpdateView; onRetry: () => void; onView: () => void }): JSX.Element {
  const { t } = useI18n()
  switch (view.kind) {
    case 'checking':
      return (
        <div className="about-update" data-tone="active">
          <Loader2 size={ICON.inline} className="spin" aria-hidden="true" />
          <div className="about-update-text">
            <strong>{t('about.update.checking')}</strong>
          </div>
        </div>
      )
    case 'current':
      return (
        <div className="about-update" data-tone="ok">
          <CheckCircle2 size={ICON.inline} aria-hidden="true" />
          <div className="about-update-text">
            <strong>{t('about.update.upToDate')}</strong>
            <span>{t('about.update.upToDateBody', { version: v(view.version) })}</span>
          </div>
        </div>
      )
    case 'available':
      return (
        <div className="about-update" data-tone="new">
          <ArrowUpCircle size={ICON.inline} aria-hidden="true" />
          <div className="about-update-text">
            <strong>{t('about.update.available')}</strong>
            <span className="num">{t('about.update.current', { version: v(view.current) })}</span>
            <span className="num">{t('about.update.latest', { version: v(view.latest) })}</span>
            <span className="about-update-actions">
              <button type="button" className="btn btn-sm btn-primary" onClick={onView}>
                {t('about.update.view')}
              </button>
            </span>
          </div>
        </div>
      )
    case 'failed':
      return (
        <div className="about-update" data-tone="warn">
          <AlertTriangle size={ICON.inline} aria-hidden="true" />
          <div className="about-update-text">
            <strong>{t('about.update.failed')}</strong>
            <span>{view.offline || !view.fault ? t('about.update.failedBody') : t(faultText(view.fault))}</span>
            <span className="about-update-actions">
              <button type="button" className="btn btn-sm" onClick={onRetry}>
                {t('about.update.retry')}
              </button>
            </span>
          </div>
        </div>
      )
    case 'unconfigured':
      return (
        <div className="about-update" data-tone="neutral">
          <Info size={ICON.inline} aria-hidden="true" />
          <div className="about-update-text">
            <strong>{t('about.update.unavailable')}</strong>
            {/* The same sentence Options says (GUI-068). */}
            <span>{t('update.notConfigured')}</span>
          </div>
        </div>
      )
    case 'progress': {
      const line = updateLine(view.status)
      const s = view.status
      return (
        <div className="about-update" data-tone={line?.tone === 'error' ? 'warn' : 'new'}>
          {line?.tone === 'error' ? <AlertTriangle size={ICON.inline} aria-hidden="true" /> : <ArrowUpCircle size={ICON.inline} aria-hidden="true" />}
          <div className="about-update-text">
            <strong>{line ? t(line.key, { version: v(s.release?.version ?? '') }) : ''}</strong>
            {line?.view && (
              <span className="about-update-actions">
                <button type="button" className="btn btn-sm" onClick={onView}>
                  {/* A refused release is not an update to view: the dialog says why. */}
                  {t(line.tone === 'error' ? 'update.view' : 'about.update.view')}
                </button>
              </span>
            )}
          </div>
        </div>
      )
    }
  }
}
