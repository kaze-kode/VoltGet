// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The selected download, under the table, as the approved design lays it
 * out: its kind, its name, where it is, where it comes from — and the three
 * things one does to it from here.
 *
 *   [icon]  ubuntu-26.04-desktop-amd64.iso              │ Pause │ Properties │ Open Folder
 *           42% · 2.31 GB of 5.48 GB · 13.8 MB/s
 *           ◌ MediaFire · ✓ Verified
 *
 * or, for several: "4 downloads selected · 8.6 GB total". With nothing
 * selected it is a thin strip rather than an empty panel: a compact desktop
 * window has no room to reserve for nothing. Shown or hidden from View ›
 * Inspector (remembered). Everything in it is the Core's: the numbers are
 * live measurements, the source is the Core's presentation, and the buttons
 * are the command registry's, enabled exactly when the menus' are and
 * acknowledged the same way (`Commands.pending`).
 */

import { Cloud, CloudUpload, FileStack } from 'lucide-react'
import { useI18n, type MessageKey, type T } from '../i18n'
import { bytes, percent, rate } from '../i18n/format'
import { isRunning } from '../model/downloads'
import { committedFraction } from '../model/progress'
import { STATUS, statusOf } from '../model/status'
import type { DownloadItem } from '../tauri/store'
import type { Commands } from '../app/useCommands'
import { downloadError } from '../app/errors'
import { FileKindIcon } from '../ui/FileKindIcon'
import { SourceLabel } from '../ui/SourceLabel'
import { ACTION_ICON, Glyph, ICON } from '../ui/icons'
import { totalBytes } from '../model/progress'

/** "42% · 2.31 GB of 5.48 GB · 13.8 MB/s", or what the download is doing instead. */
function progressLine(d: DownloadItem, t: T, locale: string): string {
  const parts: string[] = []
  const running = isRunning(d)
  if (!running) parts.push(t(STATUS[statusOf(d)].label))
  if (d.total && d.state !== 'completed') {
    parts.push(percent(committedFraction(d) ?? 0, locale))
    parts.push(t('progress.ofTotal', { done: bytes(d.done, locale), total: totalBytes(d, locale) }))
  } else if (d.total) {
    parts.push(totalBytes(d, locale))
  } else if (d.done) {
    parts.push(bytes(d.done, locale))
  }
  if (running) parts.push(rate(d.speed, locale))
  return parts.join(' · ')
}

export function Inspector({ items, commands, onDetails }: { items: readonly DownloadItem[]; commands: Commands; onDetails: (d: DownloadItem) => void }): JSX.Element {
  const { t, locale } = useI18n()
  const d = items.length === 1 ? items[0] : null
  const pausable = commands.enabled('pause')
  const failed = d && d.error && (d.state === 'failed' || d.state === 'cancelled') ? downloadError(d.error, t) : null

  if (!items.length) {
    return (
      <div className="inspector is-empty" role="region" aria-label={t('inspector.label')} aria-live="off">
        <span className="insp-none muted">{t('inspector.none')}</span>
      </div>
    )
  }

  let icon: JSX.Element
  let body: JSX.Element
  if (!d) {
    // Several: how many, and how large together. A size nobody knows yet is
    // left out of the sum, and the sum says it is a floor.
    const total = items.reduce((a, x) => a + (x.total ?? 0), 0)
    const unknown = items.some((x) => x.total == null)
    icon = <Glyph icon={FileStack} size={28} />
    body = (
      <span className="insp-name">
        {total > 0 ? t(unknown ? 'inspector.manyAtLeast' : 'inspector.manyTotal', { count: items.length, size: bytes(total, locale) }) : t('inspector.manyCount', { count: items.length })}
      </span>
    )
  } else {
    icon = <FileKindIcon name={d.name} category={d.categoryId} size={28} />
    // Its latest export, where to and how it stands (GUI-099): seen without
    // opening Properties.
    const sent = d.exports.length ? d.exports.reduce((a, b) => (b.seq > a.seq ? b : a)) : null
    body = (
      <>
        <bdi className="insp-name truncate" title={d.name}>{d.name}</bdi>
        <span className="insp-line num" dir="auto">
          {failed ? <span className="error-text" title={failed.detail || undefined}>{failed.text}</span> : progressLine(d, t, locale)}
        </span>
        <span className="insp-source">
          <Glyph icon={Cloud} size={ICON.inline} className="insp-source-icon" />
          <SourceLabel source={d.sourceView} />
          {sent && (
            <span className={'insp-export' + (sent.state === 'failed' || sent.state === 'auth_required' || sent.state === 'quota_exceeded' ? ' warn-text' : '')}>
              {' · '}
              <Glyph icon={CloudUpload} size={ICON.inline} />
              <bdi>{sent.label}</bdi>: {t(`export.state.${sent.state}` as MessageKey)}
            </span>
          )}
        </span>
      </>
    )
  }

  const pausing = commands.pending('pause')
  const resuming = commands.pending('resume')
  return (
    <div className={'inspector' + (d ? '' : ' is-many')} role="region" aria-label={t('inspector.label')} aria-live="off">
      <span className="insp-icon" aria-hidden="true">{icon}</span>
      <span className="insp-body">{body}</span>
      <div className="insp-actions" role="group" aria-label={t('inspector.label')}>
        {pausable || pausing || !commands.enabled('resume') ? (
          // aria-disabled, not disabled: a native disabled button drops the
          // keyboard focus to the page while the pause is on its way (GUI-041).
          <button className={'btn insp-btn' + (pausing ? ' is-pending' : '')} aria-busy={pausing || undefined} aria-disabled={!pausable || pausing || undefined} onClick={() => pausable && !pausing && void commands.run('pause')}>
            <Glyph icon={ACTION_ICON.pause} className="insp-accent" />
            {t('menu.pause')}
          </button>
        ) : (
          <button className={'btn insp-btn' + (resuming ? ' is-pending' : '')} aria-busy={resuming || undefined} aria-disabled={resuming || undefined} onClick={() => !resuming && void commands.run('resume')}>
            <Glyph icon={ACTION_ICON.resume} className="insp-accent" />
            {t('menu.resume')}
          </button>
        )}
        <button className="btn insp-btn" disabled={!d} onClick={() => d && onDetails(d)}>
          <Glyph icon={ACTION_ICON.properties} />
          {t('menu.properties')}
        </button>
        <button className="btn insp-btn" disabled={!commands.enabled('openFolder')} onClick={() => void commands.run('openFolder')}>
          <Glyph icon={ACTION_ICON.openFolder} />
          {t('menu.openFolder')}
        </button>
      </div>
    </div>
  )
}
