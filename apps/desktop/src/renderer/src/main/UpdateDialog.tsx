// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The update, in one compact dialog: what is new, the download, the check
 * of its signature, and installing — never a wizard.
 *
 * It follows the Core's status and only asks the Core to act. It offers no
 * way around a rejected package: a failure of trust is closed, or checked
 * again for a release that verifies. Release notes are text, never markup.
 * Versions and sizes stay left-to-right in any language.
 */

import { useEffect, useRef, useState } from 'react'
import { useI18n } from '../i18n'
import { bytes, dateTime, ltr, percent } from '../i18n/format'
import { productVersion } from '../app/version'
import { faultText, progressOf, retryOf } from '../model/updateView'
import { isBusy, updateApi, type ActiveWork, type UpdateStatus } from '../tauri/update'
import { useFocusTrap } from '../ui/focusTrap'
import { useToast } from '../ui/Toasts'
import { commandError } from '../app/errors'

/** Lines of release notes shown before "View release notes". */
const SUMMARY_LINES = 6

export function UpdateDialog({ status, onClose }: { status: UpdateStatus; onClose: () => void }): JSX.Element {
  const { t, locale } = useI18n()
  const box = useRef<HTMLDivElement>(null)
  const primary = useRef<HTMLButtonElement>(null)
  useFocusTrap(box, primary)
  const [allNotes, setAllNotes] = useState(false)
  const [work, setWork] = useState<ActiveWork | null>(null)
  const [pending, setPending] = useState(false)
  const s = status
  const r = s.release

  // What an installation would interrupt, asked when it becomes a question.
  useEffect(() => {
    if (s.state !== 'ready') return
    let gone = false
    void updateApi
      .activeWork()
      .then((w) => !gone && setWork(w))
      .catch(() => undefined)
    return () => {
      gone = true
    }
  }, [s.state, s.seq])

  const toast = useToast()
  // Install, Download, Restart: a refusal is said (GUI-039); the updater's
  // own failures also arrive as its status.
  const act = (f: () => Promise<unknown>): void => {
    setPending(true)
    void f()
      .catch((e) => toast(commandError(e, t).text, 'warn', undefined, commandError(e, t).detail))
      .finally(() => setPending(false))
  }
  const later = (): void => {
    void updateApi.later().catch(() => undefined)
    onClose()
  }

  const v = (text: string): JSX.Element => <bdi dir="ltr">{productVersion(text)}</bdi>
  const notes = r?.notes ?? ''
  const lines = notes.split('\n')
  const shortNotes = lines.length > SUMMARY_LINES ? lines.slice(0, SUMMARY_LINES).join('\n') + '…' : notes
  const hasMore = lines.length > SUMMARY_LINES
  const busy = work ? isBusy(work) : false

  let title = t('update.title')
  let body: JSX.Element | null = null
  let buttons: JSX.Element

  const facts = r && (
    <table className="kv-table update-facts">
      <tbody>
        <tr>
          <th scope="row">{t('options.updates.current')}</th>
          <td>{v(s.current_version)}</td>
        </tr>
        <tr>
          <th scope="row">{t('update.new')}</th>
          <td>{v(r.version)}</td>
        </tr>
        {r.size != null && (
          <tr>
            <th scope="row">{t('update.size')}</th>
            <td>{v(bytes(r.size, locale))}</td>
          </tr>
        )}
        {r.published && !Number.isNaN(Date.parse(r.published)) && (
          <tr>
            <th scope="row">{t('update.published')}</th>
            {/* A date in the reader's own script: isolated, not forced LTR. */}
            <td><bdi>{dateTime(Date.parse(r.published), locale)}</bdi></td>
          </tr>
        )}
      </tbody>
    </table>
  )

  switch (s.state) {
    case 'checking':
      body = <p>{t('update.checking')}</p>
      buttons = <button ref={primary} className="btn" onClick={onClose}>{t('common.close')}</button>
      break
    case 'idle':
      // Only for the moment before a check the user asked for starts.
      body = <p>{t('update.checking')}</p>
      buttons = <button ref={primary} className="btn" onClick={onClose}>{t('common.close')}</button>
      break
    case 'up_to_date':
      body = <p>{t('update.upToDate')}</p>
      buttons = <button ref={primary} className="btn btn-primary" onClick={onClose}>{t('common.close')}</button>
      break
    case 'available':
      title = t('update.available', { version: ltr(productVersion(r?.version ?? '')) })
      body = (
        <>
          {facts}
          {notes && (
            <div className="update-notes">
              <h3>{t('update.notes')}</h3>
              {/* Text, not markup: whatever the release says is shown as characters. */}
              <pre className="update-notes-text">{allNotes ? notes : shortNotes}</pre>
              {hasMore && (
                <button className="link-btn" onClick={() => setAllNotes((x) => !x)}>
                  {t(allNotes ? 'update.hideNotes' : 'update.viewNotes')}
                </button>
              )}
            </div>
          )}
        </>
      )
      buttons = (
        <>
          <button className="btn" onClick={later}>{t('update.later')}</button>
          <button ref={primary} className="btn btn-primary" disabled={pending} onClick={() => act(updateApi.download)}>
            {t('update.download')}
          </button>
        </>
      )
      break
    case 'downloading': {
      const p = progressOf(s)
      title = t('update.available', { version: ltr(productVersion(r?.version ?? '')) })
      body = (
        <>
          <p>{t('update.downloading')}</p>
          <div className="update-progress" role="progressbar" aria-label={t('update.downloading')} aria-valuemin={0} aria-valuemax={100} aria-valuenow={p == null ? undefined : Math.round(p * 100)}>
            <div className={p == null ? 'update-progress-bar indeterminate' : 'update-progress-bar'} style={p == null ? undefined : { width: `${p * 100}%` }} />
          </div>
          <p className="muted small">
            {v(s.total ? t('update.progress', { received: bytes(s.received, locale), total: bytes(s.total, locale) }) : bytes(s.received, locale))}
            {p != null && <> · {v(percent(p, locale))}</>}
          </p>
        </>
      )
      buttons = (
        <>
          <button className="btn" onClick={() => act(updateApi.cancel)}>{t('update.cancelDownload')}</button>
          <button ref={primary} className="btn btn-primary" onClick={onClose}>{t('update.hide')}</button>
        </>
      )
      break
    }
    case 'verifying':
      body = <p>{t('update.verifying')}</p>
      buttons = <button ref={primary} className="btn" onClick={onClose}>{t('update.hide')}</button>
      break
    case 'ready':
      title = t('update.ready', { version: ltr(productVersion(r?.version ?? '')) })
      if (s.waiting_for_idle) {
        body = <p>{t('update.waiting')}</p>
        buttons = (
          <>
            <button className="btn" onClick={later}>{t('update.later')}</button>
            <button ref={primary} className="btn btn-primary" disabled={pending} onClick={() => act(() => updateApi.install('now'))}>
              {t('update.installNow')}
            </button>
          </>
        )
        break
      }
      body = (
        <>
          {s.fault === 'install_failed' && <p className="update-error" role="alert">{t('update.fault.install')}</p>}
          <p>{t('update.readyBody')}</p>
          {busy && <p className="update-busy">{t('update.busy')}</p>}
        </>
      )
      buttons = (
        <>
          <button className="btn" onClick={later}>{t('update.later')}</button>
          {busy && (
            <button className="btn" disabled={pending} onClick={() => act(() => updateApi.install('when_idle'))}>
              {t('update.installWhenIdle')}
            </button>
          )}
          <button ref={primary} className="btn btn-primary" disabled={pending || work == null} onClick={() => act(() => updateApi.install('now'))}>
            {t('update.installNow')}
          </button>
        </>
      )
      break
    case 'installing':
      body = <p>{t('update.installing')}</p>
      buttons = <span />
      break
    case 'failed': {
      const retry = retryOf(s)
      title = s.security ? t('update.rejected.title') : t(s.release ? 'update.failedDownload' : 'update.unableToCheck')
      body = (
        <p className={s.security ? 'update-error' : undefined} role={s.security ? 'alert' : undefined}>
          {t(s.fault ? faultText(s.fault) : 'update.fault.generic')}
        </p>
      )
      // A rejected package is never offered again: only a new check.
      buttons = (
        <>
          <button ref={retry ? undefined : primary} className={retry ? 'btn' : 'btn btn-primary'} onClick={s.security ? later : onClose}>
            {t('common.close')}
          </button>
          {retry && (
            <button ref={primary} className="btn btn-primary" disabled={pending} onClick={() => act(retry === 'download' ? updateApi.download : updateApi.check)}>
              {t(retry === 'download' ? 'update.tryAgain' : 'update.checkAgain')}
            </button>
          )}
        </>
      )
      break
    }
  }

  return (
    <div className="backdrop" onMouseDown={onClose}>
      <div
        ref={box}
        className="dialog update-dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby="update-title"
        onMouseDown={(e) => e.stopPropagation()}
        onKeyDown={(e) => e.key === 'Escape' && onClose()}
      >
        <h2 className="dialog-title" id="update-title">{title}</h2>
        {body}
        <div className="dialog-buttons">
          <span className="spacer" />
          {buttons}
        </div>
      </div>
    </div>
  )
}
