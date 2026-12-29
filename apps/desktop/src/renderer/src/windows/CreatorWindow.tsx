// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The Torrent Creator: a file or folder of the user's own, made into a
 * `.torrent`, and shared at once when asked. The Core hashes it, refuses an
 * address that may carry a secret, never replaces a file, and notices a file
 * that changed while it was read.
 */

import { useCallback, useEffect, useState } from 'react'
import { File, FolderOpen } from 'lucide-react'
import { useI18n } from '../i18n'
import { bytes, percent } from '../i18n/format'
import { chooseFolder, closeThisWindow } from '../tauri/native'
import { torrentTools, type CreateTorrentRequest, type TorrentCreation, type TorrentFormat } from '../tauri/torrentTools'
import { Field, Frame } from './Frame'
import { useRun } from './OptionsPanels'
import { ICON } from '../ui/icons'

/** 16 KiB to 16 MiB; `null` lets the Core choose from the size. */
const PIECE_SIZES: (number | null)[] = [null, ...Array.from({ length: 11 }, (_, i) => 16 * 1024 * 2 ** i)]
const FORMATS: TorrentFormat[] = ['hybrid', 'v1', 'v2']

const lines = (s: string): string[] => s.split(/\r?\n/).map((l) => l.trim())
const baseName = (p: string): string => p.replace(/[\\/]+$/, '').split(/[\\/]/).pop() ?? ''

export function CreatorWindow(): JSX.Element {
  const { t, locale } = useI18n()
  const [busy, run] = useRun()
  const [source, setSource] = useState('')
  const [output, setOutput] = useState('')
  const [format, setFormat] = useState<TorrentFormat>('hybrid')
  const [piece, setPiece] = useState<number | null>(null)
  const [priv, setPriv] = useState(false)
  const [trackers, setTrackers] = useState('')
  const [seeds, setSeeds] = useState('')
  const [comment, setComment] = useState('')
  const [share, setShare] = useState(true)
  const [job, setJob] = useState<TorrentCreation | null>(null)

  const poll = useCallback(async (id: number) => {
    const all = await torrentTools.creations().catch(() => [])
    setJob(all.find((c) => c.id === id) ?? null)
  }, [])
  useEffect(() => {
    if (!job || job.state !== 'hashing') return
    const timer = window.setInterval(() => void poll(job.id), 500)
    return () => window.clearInterval(timer)
  }, [job, poll])

  const pickOutput = async (): Promise<void> => {
    const chosen = await torrentTools.chooseOutput(baseName(source) || 'shared')
    if (chosen) setOutput(chosen)
  }
  const ready = source.trim() !== '' && output.trim() !== '' && !busy && job?.state !== 'hashing'
  const create = async (): Promise<void> => {
    const req: CreateTorrentRequest = {
      source: source.trim(),
      output: output.trim(),
      format,
      piece_size: piece,
      private: priv,
      trackers: lines(trackers),
      web_seeds: lines(seeds).filter(Boolean),
      comment: comment.trim() || null,
      start_seeding: share
    }
    await run(async () => {
      const id = await torrentTools.create(req)
      await poll(id)
    })
  }

  const progress = job && job.total_pieces ? job.hashed_pieces / job.total_pieces : 0
  return (
    <Frame
      kind="creator"
      className="creator"
      onEnter={ready ? () => void create() : undefined}
      buttons={
        <>
          {job?.state === 'hashing' && (
            <button className="btn" onClick={() => void run(() => torrentTools.cancelCreation(job.id)).then(() => poll(job.id))}>
              {t('common.cancel')}
            </button>
          )}
          <span className="spacer" />
          <button className="btn" onClick={() => void closeThisWindow()}>{t('common.close')}</button>
          <button className="btn btn-primary" disabled={!ready} onClick={() => void create()}>{t('creator.create')}</button>
        </>
      }
    >
      <p className="opt-help">{t('creator.help')}</p>
      <Field label={t('creator.source')} htmlFor="cr-src" help={t('creator.sourceHelp')}>
        <div className="input-row">
          <input id="cr-src" className="input" dir="ltr" value={source} onChange={(e) => setSource(e.target.value)} />
          <button className="btn btn-sm icon-only" aria-label={t('creator.pickFile')} title={t('creator.pickFile')} onClick={() => void torrentTools.chooseShareFile().then((f) => f && setSource(f))}>
            <File size={ICON.inline} />
          </button>
          <button className="btn btn-sm icon-only" aria-label={t('creator.pickFolder')} title={t('creator.pickFolder')} onClick={() => void chooseFolder(source).then((f) => f && setSource(f))}>
            <FolderOpen size={ICON.inline} />
          </button>
        </div>
      </Field>
      <Field label={t('creator.output')} htmlFor="cr-out" help={t('creator.outputHelp')}>
        <div className="input-row">
          <input id="cr-out" className="input" dir="ltr" value={output} onChange={(e) => setOutput(e.target.value)} />
          <button className="btn btn-sm" onClick={() => void pickOutput()}>{t('common.browse')}</button>
        </div>
      </Field>
      <Field label={t('creator.format')} htmlFor="cr-fmt" help={t(`creator.formatHelp.${format}`)}>
        <select id="cr-fmt" className="input" value={format} onChange={(e) => setFormat(e.target.value as TorrentFormat)}>
          {FORMATS.map((f) => (
            <option key={f} value={f}>{t(`creator.format.${f}`)}</option>
          ))}
        </select>
      </Field>
      <Field label={t('creator.pieceSize')} htmlFor="cr-piece">
        <select id="cr-piece" className="input" value={piece ?? 0} onChange={(e) => setPiece(Number(e.target.value) || null)}>
          {PIECE_SIZES.map((p) => (
            <option key={p ?? 0} value={p ?? 0}>{p === null ? t('creator.pieceAuto') : bytes(p, locale)}</option>
          ))}
        </select>
      </Field>
      <Field label={t('creator.trackers')} htmlFor="cr-trk" help={t('creator.trackersHelp')}>
        <textarea id="cr-trk" className="input mono" dir="ltr" rows={4} spellCheck={false} value={trackers} onChange={(e) => setTrackers(e.target.value)} />
      </Field>
      <Field label={t('creator.webSeeds')} htmlFor="cr-ws" help={t('creator.webSeedsHelp')}>
        <textarea id="cr-ws" className="input mono" dir="ltr" rows={2} spellCheck={false} value={seeds} onChange={(e) => setSeeds(e.target.value)} />
      </Field>
      <Field label={t('creator.comment')} htmlFor="cr-cmt">
        <input id="cr-cmt" className="input" value={comment} onChange={(e) => setComment(e.target.value)} />
      </Field>
      <label className="check-row">
        <input type="checkbox" checked={priv} onChange={(e) => setPriv(e.target.checked)} />
        <span>
          {t('creator.private')}
          <small>{t('creator.privateHelp')}</small>
        </span>
      </label>
      <label className="check-row">
        <input type="checkbox" checked={share} onChange={(e) => setShare(e.target.checked)} />
        <span>
          {t('creator.share')}
          <small>{t('creator.shareHelp')}</small>
        </span>
      </label>
      {job && (
        <div className="creator-status" role="status">
          {job.state === 'hashing' && (
            <>
              <progress max={1} value={progress} aria-label={t('creator.hashing')} />
              <span>{t('creator.hashingAt', { done: percent(progress, locale) })}</span>
            </>
          )}
          {job.state === 'done' && <p className="opt-help">{job.download ? t('creator.doneShared') : t('creator.done')}</p>}
          {job.state === 'failed' && <p className="opt-help warn">{t('creator.failed', { reason: job.error ?? '' })}</p>}
          {job.state === 'cancelled' && <p className="opt-help">{t('creator.cancelled')}</p>}
        </div>
      )}
    </Frame>
  )
}
