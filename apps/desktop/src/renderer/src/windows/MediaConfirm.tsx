// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Add Download, confirming a video choice from the browser (Video
 * Intelligence): the VoltGet tab's Download, a choice from its menu, or the
 * context menu on a video.
 *
 * The bridge holds the prepared request; this window shows what was chosen —
 * the title, the quality or output in words, its size (exact, or marked
 * "≈" when estimated), the site — and lets the user pick the folder and the
 * name. Nothing is created until Download Now or Download Later; closing the
 * window downloads nothing.
 */

import { useEffect, useRef, useState } from 'react'
import { Film, FolderOpen, Loader2 } from 'lucide-react'
import { useI18n } from '../i18n'
import { bytes } from '../i18n/format'
import { commandError } from '../app/errors'
import { browserApi, type ConfirmView } from '../tauri/browser'
import { chooseFolder } from '../tauri/native'
import { Field, Frame } from './Frame'
import { useAddFlow, WaitingNote } from './addFlow'
import { ICON } from '../ui/icons'

export function MediaConfirm({ confirmId }: { confirmId: string }): JSX.Element {
  const { t, locale } = useI18n()
  // Done with this one: the next one waiting, or close (GUI-010).
  const { finish: closeThisWindow } = useAddFlow()
  const [view, setView] = useState<ConfirmView | null | 'loading'>('loading')
  const [dir, setDir] = useState('')
  const [name, setName] = useState('')
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<{ text: string; detail: string } | null>(null)
  const done = useRef(false)

  useEffect(() => {
    let live = true
    void browserApi
      .pendingConfirmation(confirmId)
      .then((v) => live && setView(v))
      .catch(() => live && setView(null))
    return () => {
      live = false
      // Closed without starting: the held request is let go.
      if (!done.current) void browserApi.dismissDownload(confirmId).catch(() => undefined)
    }
  }, [confirmId])

  const start = async (now: boolean): Promise<void> => {
    if (busy || !view || view === 'loading') return
    setBusy(true)
    setError(null)
    try {
      await browserApi.confirmDownload(confirmId, dir.trim() || null, name.trim() || null, now)
      done.current = true
      await closeThisWindow()
    } catch (e) {
      setError(commandError(e, t))
      setBusy(false)
    }
  }

  const item = view && view !== 'loading' ? view.items[0] : null
  const size = item?.size_bytes != null ? (item.size_exact ? '' : '≈ ') + bytes(item.size_bytes, locale) : null

  return (
    <Frame
      kind="add"
      fit
      onEnter={() => void start(true)}
      cancellable={!busy}
      buttons={
        <>
          <button className="btn" disabled={busy} onClick={() => void closeThisWindow()}>{t('common.cancel')}</button>
          <span className="spacer" />
          <button className="btn" disabled={!item || busy} onClick={() => void start(false)} title={t('add.laterTip')}>
            {t('add.later')}
          </button>
          <button className="btn btn-primary" disabled={!item || busy} onClick={() => void start(true)}>
            {busy ? <Loader2 size={ICON.inline} className="spin" aria-hidden /> : null}
            {t('add.now')}
          </button>
        </>
      }
    >
      <WaitingNote />
      {view === 'loading' ? (
        <div className="add-probe" role="status">
          <Loader2 size={ICON.inline} className="spin" aria-hidden /> {t('add.probing')}
        </div>
      ) : !item ? (
        <div className="add-error" role="alert">{t('add.media.expired')}</div>
      ) : (
        <>
          <div className="media-confirm-head">
            <Film size={ICON.emphasis} aria-hidden />
            <div className="media-confirm-title" dir="auto">{item.title || item.file_name || item.host}</div>
          </div>
          {item.choice && (
            <Field label={t('add.media.choice')}>
              <div className="field-value" dir="auto">{item.choice}</div>
            </Field>
          )}
          {size && (
            <Field label={t('add.size')}>
              <div className="field-value">{size}</div>
            </Field>
          )}
          {item.disk_bytes != null && item.disk_bytes > (item.size_bytes ?? 0) && (
            <p className="field-help">{t('add.media.diskNeeded', { size: bytes(item.disk_bytes, locale) })}</p>
          )}
          <Field label={t('add.host')}>
            <div className="field-value">{item.host}</div>
          </Field>
          <Field label={t('add.saveAs')} htmlFor="media-name">
            <input id="media-name" className="input" value={name} placeholder={t('add.media.nameFromTitle')} onChange={(e) => setName(e.target.value)} dir="auto" />
          </Field>
          <Field label={t('add.saveTo')} htmlFor="media-dir">
            <div className="input-row">
              <input id="media-dir" className="input" value={dir} placeholder={t('add.media.defaultFolder')} onChange={(e) => setDir(e.target.value)} />
              <button
                className="btn"
                onClick={() => void chooseFolder(dir || undefined).then((d) => d && setDir(d)).catch(() => undefined)}
                aria-label={t('common.browse')}
              >
                <FolderOpen size={ICON.inline} aria-hidden />
              </button>
            </div>
          </Field>
          {error && (
            <div className="add-error" role="alert" title={error.detail}>
              {error.text}
            </div>
          )}
        </>
      )}
    </Frame>
  )
}
