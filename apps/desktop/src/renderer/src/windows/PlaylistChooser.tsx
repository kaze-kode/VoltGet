// SPDX-License-Identifier: AGPL-3.0-only
/**
 * A playlist's or a channel's videos, listed for the user to choose from
 * (ENG-083): the Core lists them (yt-dlp `--flat-playlist`, bounded, nothing
 * downloaded), the user ticks the ones wanted and a quality, and each becomes
 * its own page download. DRM and the single-video rules are unchanged: each
 * video is downloaded exactly as if its page had been added alone.
 */

import { useMemo, useState } from 'react'
import { AlertTriangle, ListVideo } from 'lucide-react'
import { invoke } from '@tauri-apps/api/core'
import { useI18n } from '../i18n'
import { clock, integer } from '../i18n/format'
import { commandError } from '../app/errors'
import { closeThisWindow } from '../tauri/native'
import { Field, Frame } from './Frame'
import { ICON } from '../ui/icons'

export interface PlaylistEntry {
  url: string
  id?: string | null
  title?: string | null
  duration_secs?: number | null
}

/** `voltget_helpers::ytdlp::Playlist`. */
export interface MediaPlaylist {
  title?: string | null
  entries: PlaylistEntry[]
  /** More entries than were listed. */
  truncated: boolean
  /** Entries left out (another playlist, not a web page). */
  skipped: number
}

interface PlaylistResult {
  url: string
  id?: number | null
  error?: string | null
}

type Quality = 'best' | 'audio' | 'mp3'

export const playlistApi = {
  list: (pageUrl: string, most?: number) => invoke<MediaPlaylist>('list_media_playlist', { pageUrl, most: most ?? null }),
  add: (entries: string[], quality: Quality, start: boolean) =>
    invoke<PlaylistResult[]>('create_playlist_downloads', { request: { entries, quality, destination_dir: '', queue: null, start } })
}

/** Whether a download failed because its page is a playlist (the Core's own words). */
export const isPlaylistFailure = (message: string | null | undefined): boolean => !!message && /\bplaylist\b/i.test(message) && /one video at a time/i.test(message)

export function PlaylistChooser({ initialUrl, onLinks }: { initialUrl: string; onLinks?: () => void }): JSX.Element {
  const { t, locale } = useI18n()
  const [url, setUrl] = useState(initialUrl)
  const [listing, setListing] = useState<MediaPlaylist | null>(null)
  const [busy, setBusy] = useState(false)
  const [error, setError] = useState<{ text: string; detail: string } | null>(null)
  const [unchecked, setUnchecked] = useState<ReadonlySet<string>>(new Set())
  const [quality, setQuality] = useState<Quality>('best')
  const [results, setResults] = useState<PlaylistResult[] | null>(null)
  const chosen = useMemo(() => (listing?.entries ?? []).filter((e) => !unchecked.has(e.url)).map((e) => e.url), [listing, unchecked])

  const list = async (): Promise<void> => {
    setBusy(true)
    setError(null)
    setListing(null)
    setUnchecked(new Set())
    try {
      setListing(await playlistApi.list(url.trim()))
    } catch (e) {
      setError(commandError(e, t))
    } finally {
      setBusy(false)
    }
  }
  const add = async (start: boolean): Promise<void> => {
    setBusy(true)
    setError(null)
    try {
      setResults(await playlistApi.add(chosen, quality, start))
    } catch (e) {
      setError(commandError(e, t))
    } finally {
      setBusy(false)
    }
  }
  const toggle = (u: string, on: boolean): void =>
    setUnchecked((cur) => {
      const next = new Set(cur)
      if (on) next.delete(u)
      else next.add(u)
      return next
    })
  const added = results?.filter((r) => r.id != null).length ?? 0

  return (
    <Frame
      kind="batch"
      className="batch playlist"
      buttons={
        results ? (
          <>
            <span className="spacer" />
            <button className="btn btn-primary" onClick={() => void closeThisWindow()}>
              {t('common.close')}
            </button>
          </>
        ) : (
          <>
            <button className="btn" onClick={() => void closeThisWindow()}>
              {t('common.cancel')}
            </button>
            <span className="spacer" />
            <button className="btn" disabled={!chosen.length || busy} onClick={() => void add(false)}>
              {t('batch.addLater', { count: chosen.length })}
            </button>
            <button className="btn btn-primary" disabled={!chosen.length || busy} onClick={() => void add(true)}>
              {t('batch.addNow', { count: chosen.length })}
            </button>
          </>
        )
      }
    >
      {onLinks && (
        <p className="muted">
          <button className="link-btn" onClick={onLinks}>
            {t('playlist.backToLinks')}
          </button>
        </p>
      )}
      {results ? (
        <>
          <p className="summary" role="status">
            {t('playlist.added', { added: integer(added, locale), total: integer(results.length, locale) })}
          </p>
          <div className="list-table" role="table" aria-label={t('batch.results')}>
            {results.map((r, i) => (
              <div key={i} className={'lt-row ' + (r.id != null ? 'added' : 'failed')} role="row">
                <span className="truncate" dir="ltr" role="cell" title={r.url}>
                  {r.url}
                </span>
                <span role="cell" className="lt-verdict">
                  {r.id != null ? t('batch.outcome.added') : r.error ?? ''}
                </span>
              </div>
            ))}
          </div>
        </>
      ) : (
        <>
          <Field label={t('playlist.page')} help={t('playlist.pageHelp')} htmlFor="pl-url">
            <span className="input-row">
              <input id="pl-url" className="input" dir="ltr" placeholder="https://" value={url} onChange={(e) => setUrl(e.target.value)} onKeyDown={(e) => e.key === 'Enter' && url.trim() && void list()} />
              <button className="btn" disabled={busy || !/^https?:\/\//i.test(url.trim())} aria-busy={busy || undefined} onClick={() => void list()}>
                <ListVideo size={ICON.inline} aria-hidden="true" /> {t('playlist.list')}
              </button>
            </span>
          </Field>
          {error && (
            <div className="notice error" role="alert">
              <AlertTriangle size={ICON.inline} aria-hidden="true" />
              <span>
                {error.text}
                {error.detail && (
                  <small className="mono block" dir="ltr">
                    {error.detail}
                  </small>
                )}
              </span>
            </div>
          )}
          {listing && (
            <>
              <p className="summary" role="status">
                {t('playlist.found', { title: listing.title ?? '', count: integer(listing.entries.length, locale) })}
                {listing.truncated ? ' ' + t('playlist.truncated') : ''}
                {listing.skipped ? ' ' + t('playlist.skipped', { count: integer(listing.skipped, locale) }) : ''}
              </p>
              <div className="section-actions start">
                <button className="btn btn-sm" onClick={() => setUnchecked(new Set())}>
                  {t('batch.selectAll')}
                </button>
                <button className="btn btn-sm" onClick={() => setUnchecked(new Set(listing.entries.map((e) => e.url)))}>
                  {t('batch.selectNone')}
                </button>
                <Field label={t('playlist.quality')} htmlFor="pl-quality">
                  <select id="pl-quality" className="input narrow" value={quality} onChange={(e) => setQuality(e.target.value as Quality)}>
                    <option value="best">{t('playlist.quality.best')}</option>
                    <option value="audio">{t('playlist.quality.audio')}</option>
                    <option value="mp3">{t('playlist.quality.mp3')}</option>
                  </select>
                </Field>
              </div>
              <div className="list-table preview" role="table" aria-label={t('playlist.videos')}>
                {listing.entries.map((e, i) => (
                  <div key={e.url} className="lt-row ok" role="row">
                    <span className="num muted" role="cell">
                      <input type="checkbox" aria-label={e.title || e.url} checked={!unchecked.has(e.url)} onChange={(x) => toggle(e.url, x.target.checked)} />
                    </span>
                    <span className="truncate" role="cell" title={e.url}>
                      <span className="muted">{i + 1}. </span>
                      <bdi>{e.title || e.url}</bdi>
                    </span>
                    <span role="cell" className="lt-verdict muted">
                      {e.duration_secs ? clock(Math.round(e.duration_secs)) : ''}
                    </span>
                  </div>
                ))}
              </div>
            </>
          )}
        </>
      )}
    </Frame>
  )
}
