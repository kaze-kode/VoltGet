// SPDX-License-Identifier: AGPL-3.0-only
// VoltGet extension — the popup's "This page" panel, as data.
//
// Pure functions (plus one bounded fetch) that turn what was detected on a
// page into what the popup shows and what it may send, tested outside a
// browser (extensions/tests/panel.test.js):
//
//   group(items)                  Media detected / Files detected
//   readManifest(item, options)   fetch a detected HLS/DASH manifest, parse it
//   offer(kind, info, options)    what can be downloaded from one manifest:
//                                 Best, the qualities VoltGet will honour,
//                                 Audio only; or why nothing can be
//   card(item, info, options)     one row of the panel, without any URL
//
// What VoltGet honours is decided by the Core, not here: the protocol carries
// one quality per item (`best`, `p2160` … `p360`, `audio`), and the Core picks
// a variant with `pick_video` (crates/voltget-media/src/plan.rs). `pickVideo`
// below mirrors it, so a quality is only offered when sending it makes the
// Core choose exactly that variant. A 540p variant between 720p and 360p, for
// example, cannot be asked for (p480 picks the 360p one) and is not listed.
//
// Nothing returned by `card` or `offer` contains a URL: the popup keeps the
// item's URL to itself and sends it only to VoltGet. Variant, audio and
// subtitle URLs from a manifest never leave this file.
'use strict'

var VG = globalThis.VG || (globalThis.VG = {})

VG.panel = (() => {
  const S = VG.sources

  /** Protocol qualities with a height cap, tallest first. */
  const CAPS = [
    ['p2160', 2160],
    ['p1440', 1440],
    ['p1080', 1080],
    ['p720', 720],
    ['p480', 480],
    ['p360', 360]
  ]
  const MEDIA_KINDS = new Set(['hls', 'dash', 'video', 'audio'])
  const MANIFEST_KINDS = new Set(['hls', 'dash'])
  /** Bytes read from a manifest at most; the parsers read 512 K characters. */
  const MAX_MANIFEST_BYTES = 1024 * 1024
  const FETCH_TIMEOUT_MS = 6000
  const KIND_LABEL = { hls: 'HLS', dash: 'DASH', video: 'Video', audio: 'Audio', file: 'File' }

  // ── grouping ────────────────────────────────────────────────────────────

  /**
   * Media detected (streams, video and audio) and Files detected (links the
   * page shows), each in the order given. Anything else is left out.
   */
  function group(items) {
    const media = []
    const files = []
    for (const it of items || []) {
      if (!it || typeof it.url !== 'string') continue
      if (MEDIA_KINDS.has(it.kind)) media.push(it)
      else if (it.kind === 'file') files.push(it)
    }
    return { media, files }
  }

  /** The protocol kind an item is sent as. */
  function protocolKind(kind) {
    return MANIFEST_KINDS.has(kind) ? 'stream' : 'file'
  }

  /** The last path segment, decoded; never the query. */
  function nameOf(url) {
    try {
      const u = new URL(url)
      const last = u.pathname.split('/').filter(Boolean).pop() || ''
      let name = last
      try {
        name = decodeURIComponent(last)
      } catch (_) {}
      return (name || u.hostname).slice(0, 200)
    } catch (_) {
      return ''
    }
  }

  // ── reading a manifest ──────────────────────────────────────────────────

  /**
   * Fetches a detected manifest once and parses it. `null` when it cannot be
   * read (refused, too slow, not a manifest): the popup then offers Best only.
   *
   * No cookies are sent (`credentials: 'omit'`) and nothing is cached: the
   * request carries nothing of the user's session, and a private window's
   * manifest is not written to the normal profile's cache. A manifest that
   * needs cookies is simply not read here; VoltGet still gets the cookies
   * when the user sends it.
   */
  async function readManifest(item, { fetch: fetchFn = globalThis.fetch, timeoutMs = FETCH_TIMEOUT_MS } = {}) {
    if (!item || !MANIFEST_KINDS.has(item.kind) || !/^https?:\/\//i.test(item.url || '') || typeof fetchFn !== 'function') return null
    if (!mayRead(item)) return null
    const abort = typeof AbortController === 'function' ? new AbortController() : null
    const timer = setTimeout(() => abort && abort.abort(), timeoutMs)
    try {
      const res = await fetchFn(item.url, {
        method: 'GET',
        credentials: 'omit',
        cache: 'no-store',
        redirect: 'follow',
        referrerPolicy: 'no-referrer',
        signal: abort ? abort.signal : undefined
      })
      if (!res || !res.ok) return null
      const finalUrl = /^https?:\/\//i.test(res.url || '') ? res.url : item.url
      const text = await boundedText(res, MAX_MANIFEST_BYTES)
      if (text === null) return null
      return item.kind === 'hls' ? S.parseHls(text, finalUrl) : S.parseDash(text)
    } catch (_) {
      return null
    } finally {
      clearTimeout(timer)
    }
  }

  /**
   * Whether the popup may read a manifest itself to list its qualities. Not
   * a signed, expiring or token-carrying address (owner decision,
   * 2026-10-05): such a link may be short-lived or single-use, and reading
   * it here could spend it before VoltGet's own request. Its row offers
   * Download Best, and VoltGet fetches the manifest when the download
   * starts. Flags recorded at detection (lib/media.js) count as well as
   * what the address itself says.
   */
  function mayRead(item) {
    if (!item || item.signed === true || item.expiring === true || item.expiresAt) return false
    const a = S.analyse(item.url)
    return !a.signed && !a.expiring
  }

  /** At most `max` bytes of a response body as text; `null` past that. */
  async function boundedText(res, max) {
    const declared = Number(res.headers && typeof res.headers.get === 'function' ? res.headers.get('content-length') : NaN)
    if (Number.isFinite(declared) && declared > max) return null
    if (!res.body || typeof res.body.getReader !== 'function') {
      const text = await res.text()
      return text.length > max ? null : text
    }
    const reader = res.body.getReader()
    const decoder = new TextDecoder()
    let size = 0
    let text = ''
    for (;;) {
      const { done, value } = await reader.read()
      if (done) break
      size += value.byteLength
      if (size > max) {
        reader.cancel().catch(() => {})
        return null
      }
      text += decoder.decode(value, { stream: true })
    }
    return text + decoder.decode()
  }

  // ── what VoltGet will pick ──────────────────────────────────────────────

  /**
   * Index of the variant the Core picks for `quality`, or -1. Mirrors
   * `pick_video` in crates/voltget-media/src/plan.rs:
   *   pN    the tallest variant no taller than N (ties: higher bandwidth);
   *         none fits: the shortest one
   *   best  the tallest, then the higher bandwidth
   * Variants without a height count only when none has one, and then by
   * bandwidth alone. Exact ties keep manifest order (the first wins).
   */
  function pickVideo(variants, quality) {
    const list = variants || []
    const firstMax = (pairs, better) => {
      let best = null
      for (const p of pairs) if (best === null || better(p, best)) best = p
      return best ? best.i : -1
    }
    const bw = (v) => v.bandwidth || 0
    const known = list.map((v, i) => ({ i, h: v.height, b: bw(v) })).filter((p) => p.h)
    if (!known.length) return firstMax(list.map((v, i) => ({ i, b: bw(v) })), (a, b) => a.b > b.b)
    const cap = (CAPS.find(([q]) => q === quality) || [])[1]
    const taller = (a, b) => a.h > b.h || (a.h === b.h && a.b > b.b)
    if (!cap) return firstMax(known, taller)
    const fits = firstMax(known.filter((p) => p.h <= cap), taller)
    if (fits >= 0) return fits
    return firstMax(known, (a, b) => a.h < b.h || (a.h === b.h && a.b > b.b))
  }

  /** Every comma-separated codec is an audio codec (the Core's rule). */
  function audioOnlyVariant(v) {
    const parts = String(v.codecs || '')
      .split(',')
      .map((c) => c.trim())
      .filter(Boolean)
    return parts.length > 0 && parts.every((c) => S.codecs(c).audio && !S.codecs(c).video)
  }

  /** The audio rendition the Core takes from a group: the default, else the first. */
  function renditionOf(info, groupId) {
    if (!groupId) return null
    const inGroup = (info.audio || []).filter((a) => a.group === groupId)
    return inGroup.find((a) => a.isDefault) || inGroup[0] || null
  }

  function label(v, audioCodec) {
    return S.describe(Object.assign({}, v, { audio: v.audio || audioCodec || null })) || 'Stream'
  }

  /**
   * What can be sent from one manifest.
   *
   *   status    'ok' | 'unknown' (not read: Best only) | 'drm' | 'live' |
   *             'unsupported' (nothing is offered for the last three)
   *   reason    why nothing is offered, for the user
   *   best      { quality: 'best', label, needsMux }
   *   choices   [{ quality, label, height, needsMux }], tallest first; the
   *             first is the same variant as Best. Only when there is more
   *             than one thing to choose from.
   *   hidden    variants the protocol cannot ask for (see the file comment)
   *   tracks    { audio, subtitles } counts, shown, not selectable (a track
   *             or subtitle choice needs a protocol field that does not exist)
   *
   * `canMux`: VoltGet has FFmpeg to join separate video and audio.
   */
  function offer(kind, info, { canMux = true } = {}) {
    const none = (status, reason) => ({ status, reason, best: null, choices: [], hidden: 0, tracks: tracksOf(info) })
    if (!info) {
      // DASH keeps video and audio apart; joining them needs FFmpeg.
      const best = { quality: 'best', label: 'Best available', needsMux: kind === 'dash' }
      if (!canMux && best.needsMux) best.note = 'Needs FFmpeg in VoltGet'
      return { status: 'unknown', reason: '', best, choices: [], hidden: 0, tracks: { audio: 0, subtitles: 0 } }
    }
    if (info.drm) return none('drm', 'Protected (DRM). VoltGet does not download protected streams.')
    if (info.live) return none('live', 'Live stream. VoltGet does not record live streams from the browser yet.')
    if (kind === 'dash' && info.periods > 1) return none('unsupported', 'This stream has several parts (DASH periods), which VoltGet cannot join yet.')

    if (kind === 'hls' && info.kind === 'media') {
      // A single rendition: nothing to choose, and the Core cannot tell
      // whether it is audio only.
      return { status: 'ok', reason: '', best: { quality: 'best', label: 'Single quality', needsMux: false }, choices: [], hidden: 0, tracks: tracksOf(info) }
    }

    const all = info.variants || []
    let video
    let audioCodec = null
    let audioOffered = false
    let audioLabelCodec = null
    let muxFor
    if (kind === 'dash') {
      video = all
      const bestAudio = (info.audio || []).reduce((a, b) => (!a || (b.bandwidth || 0) > (a.bandwidth || 0) ? b : a), null)
      audioCodec = bestAudio ? bestAudio.codec : null
      audioOffered = !!bestAudio
      audioLabelCodec = audioCodec
      muxFor = () => !!bestAudio
    } else {
      video = all.filter((v) => !audioOnlyVariant(v))
      // Audio only: a rendition with its own playlist, or else the
      // lowest-bandwidth variant when it is audio only (the Core's order).
      const withUri = (info.audio || []).find((a) => a.url)
      const lowest = all.reduce((a, b) => (!a || (b.bandwidth || 0) < (a.bandwidth || 0) ? b : a), null)
      if (withUri) {
        audioOffered = true
        const carrier = all.find((v) => v.audioGroup === withUri.group && v.audio)
        audioLabelCodec = carrier ? carrier.audio : null
      } else if (lowest && audioOnlyVariant(lowest)) {
        audioOffered = true
        audioLabelCodec = lowest.audio
      }
      muxFor = (v) => {
        const r = renditionOf(info, v.audioGroup)
        return !!(r && r.url)
      }
    }
    const audioChoice = audioOffered
      ? { quality: 'audio', label: 'Audio only' + (audioLabelCodec ? ' · ' + audioLabelCodec : ''), height: null, needsMux: false }
      : null

    if (!video.length) {
      // Nothing but audio: Best is that audio.
      if (!all.length && !audioOffered) return none('unsupported', 'No playable track was found in this stream.')
      return { status: 'ok', reason: '', best: { quality: 'best', label: audioChoice ? audioChoice.label : 'Audio only', needsMux: false }, choices: [], hidden: 0, tracks: tracksOf(info) }
    }

    const bestIdx = pickVideo(video, 'best')
    const reached = new Map() // variant index -> quality that picks it
    reached.set(bestIdx, 'best')
    for (const [q] of CAPS) {
      const i = pickVideo(video, q)
      if (i < 0 || reached.has(i)) continue
      // Prefer the quality named after the variant's own height when it picks it.
      const own = S.qualityFor(video[i].height)
      reached.set(i, own && pickVideo(video, own) === i ? own : q)
    }
    const choices = [...reached.entries()]
      .map(([i, quality]) => ({ quality, label: label(video[i], audioCodec), height: video[i].height || null, needsMux: muxFor(video[i]) }))
      .sort((a, b) => (b.height || 0) - (a.height || 0))
    // Variants of a height already offered are the same choice to the user.
    const heights = new Set(choices.map((c) => c.height))
    const hidden = new Set(video.filter((v) => v.height && !heights.has(v.height)).map((v) => v.height)).size
    if (audioChoice) choices.push(audioChoice)
    const best = Object.assign({}, choices.find((c) => c.quality === 'best'))
    if (!canMux && best.needsMux) best.note = 'Needs FFmpeg in VoltGet'
    for (const c of choices) if (!canMux && c.needsMux) c.note = 'Needs FFmpeg in VoltGet'
    return { status: 'ok', reason: '', best, choices: choices.length > 1 ? choices : [], hidden, tracks: tracksOf(info) }
  }

  function tracksOf(info) {
    if (!info) return { audio: 0, subtitles: 0 }
    const langs = (list) => new Set((list || []).map((t) => t.language || t.name || t.group)).size
    return { audio: langs(info.audio), subtitles: langs(info.subtitles) }
  }

  // ── one row ─────────────────────────────────────────────────────────────

  /** "Link expires in 5 min", "Link expired", "Expiring link", "Signed link" or ''. */
  function linkState(item, now = Date.now()) {
    // Flags recorded at detection (lib/media.js) win; else the URL is read.
    const a = item.signed === undefined && item.expiresAt === undefined ? S.analyse(item.url) : item
    if (a.expiresAt) {
      const mins = Math.round((a.expiresAt - now) / 60000)
      if (mins <= 0) return 'Link expired'
      if (mins < 120) return `Link expires in ${mins} min`
      return 'Expiring link'
    }
    return a.signed ? 'Signed link' : ''
  }

  function formatSize(b) {
    if (!b) return ''
    if (b >= 1e9) return (b / 1e9).toFixed(2) + ' GB'
    if (b >= 1e6) return (b / 1e6).toFixed(1) + ' MB'
    if (b >= 1e3) return Math.round(b / 1e3) + ' KB'
    return b + ' B'
  }

  function hostOf(url) {
    try {
      return new URL(url).hostname
    } catch (_) {
      return ''
    }
  }

  /**
   * What one row shows. No URL: `where` is `sources.displayUrl` (origin and
   * path, a query only as "?…"), meant for a tooltip.
   *
   *   { kind, badge, title, where, details[], link, offer|null, sendKind }
   */
  function card(item, info, { canMux = true, now = Date.now() } = {}) {
    const stream = MANIFEST_KINDS.has(item.kind)
    const o = stream ? offer(item.kind, info, { canMux }) : null
    const details = [hostOf(item.url), item.meta, formatSize(item.size)]
    if (o && o.tracks.audio > 1) details.push(o.tracks.audio + ' audio tracks')
    if (o && o.tracks.subtitles) details.push(o.tracks.subtitles === 1 ? '1 subtitle' : o.tracks.subtitles + ' subtitles')
    if (item.duplicates) details.push(item.duplicates === 1 ? '1 duplicate' : item.duplicates + ' duplicates')
    return {
      kind: item.kind,
      badge: KIND_LABEL[item.kind] || 'File',
      title: String(item.name || '').trim() || nameOf(item.url),
      where: S.displayUrl(item.url),
      details: details.filter(Boolean),
      link: linkState(item, now),
      offer: o,
      sendKind: protocolKind(item.kind)
    }
  }

  /**
   * The items "Send all" sends: every file and direct medium, every stream
   * at Best, but never a stream the panel says cannot be downloaded.
   */
  function sendAll(items, infos) {
    const out = []
    ;(items || []).forEach((it, i) => {
      if (!it || typeof it.url !== 'string') return
      if (MANIFEST_KINDS.has(it.kind)) {
        const o = offer(it.kind, infos ? infos[i] : null)
        if (!o.best) return
        out.push({ url: it.url, kind: 'stream', quality: 'best' })
      } else if (MEDIA_KINDS.has(it.kind) || it.kind === 'file') {
        out.push({ url: it.url, kind: 'file', quality: null })
      }
    })
    return out
  }

  /**
   * Round 97 (B11): what "Send all"'s answer means for the popup. It closes
   * only when VoltGet took every item sent; otherwise the taken ones are
   * marked sent and the popup stays open to say why the rest were not.
   */
  function afterSendAll(sent, answer) {
    const taken = new Set(answer && answer.ok && Array.isArray(answer.taken) ? answer.taken : [])
    const isTaken = (url) => taken.has(String(url).slice(0, 8192))
    const all = (sent || []).length > 0 && sent.every((it) => it && isTaken(it.url))
    return { close: !!(answer && answer.ok) && all, isTaken }
  }

  return { group, protocolKind, nameOf, readManifest, mayRead, pickVideo, offer, card, linkState, sendAll, afterSendAll, formatSize }
})()
