// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The countdown before "when all downloads finish" happens: what, and in how
 * long, with Cancel first (the safe default, and what Escape does) and "Do it
 * now". The timer itself runs in the shell, so a hidden or throttled window
 * cannot stretch it; this only shows it, counting down to the shell's moment.
 */

import { useEffect, useRef, useState } from 'react'
import { useI18n } from '../i18n'
import { clock } from '../i18n/format'
import { completionLabel } from '../windows/SchedulerWindow'
import { onCompletionCountdown, onCompletionOutcome, powerApi, type CompletionCountdown as Countdown } from '../tauri/power'
import { useFocusTrap } from '../ui/focusTrap'
import { useToast } from '../ui/Toasts'
import { commandError } from '../app/errors'

export function CompletionCountdown(): JSX.Element | null {
  const [c, setC] = useState<Countdown | null>(null)
  const [failed, setFailed] = useState<string | null>(null)

  useEffect(() => {
    let gone = false
    const offs: Array<() => void> = []
    // A countdown that began before this window was listening.
    void powerApi
      .completionPending()
      .then((p) => !gone && p && setC(p))
      .catch(() => undefined)
    void onCompletionCountdown((p) => {
      setFailed(null)
      setC(p)
    }).then((u) => (gone ? u() : offs.push(u)))
    void onCompletionOutcome((o) => {
      setC(null)
      if (o.outcome === 'failed') setFailed(o.message)
    }).then((u) => (gone ? u() : offs.push(u)))
    return () => {
      gone = true
      offs.forEach((u) => u())
    }
  }, [])

  if (failed) return <Failed message={failed} onClose={() => setFailed(null)} />
  if (!c) return null
  return <CountdownDialog key={c.generation} c={c} onGone={() => setC(null)} />
}

/** What the dialog knows after a cancel that did not call it off (GUI-050). */
type Ended = 'too_late' | 'nothing_pending'

function CountdownDialog({ c: shown, onGone }: { c: Countdown; onGone: () => void }): JSX.Element {
  const { t } = useI18n()
  const toast = useToast()
  // The shell's deadline as last confirmed; re-read after a failed cancel.
  const [c, setConfirmed] = useState(shown)
  const [unconfirmed, setUnconfirmed] = useState(false)
  const [ended, setEnded] = useState<Ended | null>(null)
  const [now, setNow] = useState(Date.now())
  const box = useRef<HTMLDivElement>(null)
  const cancelRef = useRef<HTMLButtonElement>(null)
  useFocusTrap(box, cancelRef)
  useEffect(() => {
    const id = setInterval(() => setNow(Date.now()), 250)
    return () => clearInterval(id)
  }, [])
  const left = Math.max(0, Math.ceil((c.at_unix_ms - now) / 1000))
  const [pending, setPending] = useState(false)
  const [error, setError] = useState<string | null>(null)
  const [retry, setRetry] = useState(false)
  const action = completionLabel(c.action, t)
  // Closed as cancelled only when the shell says it called it off before the
  // action was taken (GUI-050 v2). Too late or nothing pending is said, never
  // "cancelled". A cancel that failed leaves the countdown running: the dialog
  // stays, says so with the time still left, reads the shell's deadline again
  // (or says it could not), and offers Retry Cancel. One request per press.
  const cancel = (): void => {
    if (pending || ended) return
    setPending(true)
    setError(null)
    powerApi
      .completionCancel(c.generation)
      .then((r) => {
        if (r === 'cancelled') {
          toast(t('completion.cancelled', { action }), 'ok')
          onGone()
        } else {
          setEnded(r === 'too_late' ? 'too_late' : 'nothing_pending')
        }
      })
      .catch((e) => {
        setRetry(true)
        setError(t('completion.cancelFailed', { message: commandError(e, t).text }))
        powerApi
          .completionPending()
          .then((p) => {
            setUnconfirmed(false)
            if (p) setConfirmed(p)
            else setEnded('nothing_pending')
          })
          .catch(() => setUnconfirmed(true))
      })
      .finally(() => setPending(false))
  }
  const doNow = (): void => {
    setError(null)
    powerApi.completionNow().catch((e) => setError(t('completion.failed', { message: commandError(e, t).text })))
  }
  return (
    <div className="backdrop">
      <div
        ref={box}
        className="dialog"
        role="alertdialog"
        aria-modal="true"
        aria-labelledby="done-title"
        aria-describedby="done-body"
        onKeyDown={(e) => e.key === 'Escape' && (ended ? onGone() : cancel())}
      >
        <h2 className="dialog-title" id="done-title">{t('completion.countdownTitle')}</h2>
        {ended ? (
          <p id="done-body" role="status">
            {ended === 'too_late' ? t('completion.tooLate', { action }) : t('completion.nothingPending')}
          </p>
        ) : (
          <p id="done-body">
            {t('completion.countdown', { action, time: clock(left) })}
            {c.action.kind === 'launch_program' && (
              <>
                <br />
                <bdi dir="ltr" className="muted">{c.action.path}</bdi>
              </>
            )}
            {unconfirmed && (
              <>
                <br />
                <span className="muted">{t('completion.unconfirmed')}</span>
              </>
            )}
          </p>
        )}
        {error && !ended && (
          // Said with the time still left: the action is still coming.
          <p className="warn-text" role="alert">
            {error} {t('completion.countdown', { action, time: clock(left) })}
          </p>
        )}
        <div className="dialog-buttons">
          <span className="spacer" />
          {ended ? (
            <button ref={cancelRef} className="btn btn-primary" onClick={onGone}>{t('common.close')}</button>
          ) : (
            <>
              <button className="btn" onClick={doNow}>{t('completion.now')}</button>
              <button ref={cancelRef} className="btn btn-primary" aria-disabled={pending || undefined} onClick={cancel}>
                {retry ? t('completion.retryCancel') : t('common.cancel')}
              </button>
            </>
          )}
        </div>
      </div>
    </div>
  )
}

function Failed({ message, onClose }: { message: string; onClose: () => void }): JSX.Element {
  const { t } = useI18n()
  const box = useRef<HTMLDivElement>(null)
  const close = useRef<HTMLButtonElement>(null)
  useFocusTrap(box, close)
  return (
    <div className="backdrop" onMouseDown={onClose}>
      <div
        ref={box}
        className="dialog"
        role="alertdialog"
        aria-modal="true"
        aria-labelledby="done-failed-title"
        onMouseDown={(e) => e.stopPropagation()}
        onKeyDown={(e) => e.key === 'Escape' && onClose()}
      >
        <h2 className="dialog-title" id="done-failed-title">{t('completion.countdownTitle')}</h2>
        <p>{t('completion.failed', { message })}</p>
        <div className="dialog-buttons">
          <span className="spacer" />
          <button ref={close} className="btn btn-primary" onClick={onClose}>{t('common.close')}</button>
        </div>
      </div>
    </div>
  )
}
