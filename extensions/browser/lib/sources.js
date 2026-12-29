// SPDX-License-Identifier: AGPL-3.0-only
// VoltGet extension — source intelligence.
//
// Pure functions over URLs and manifest text, shared by the background and
// the popup and tested outside a browser (extensions/tests/sources.test.js):
//
//   analyse(url)      is it signed or expiring, and until when
//   displayUrl(url)   what may be shown: origin and path, never the query
//   identity(url)     the same resource behind differently signed URLs
//   dedupe(list)      one entry per resource, newest first
//   parseHls(text)    what an HLS playlist offers: variants, audio, subtitles
//   parseDash(text)   the same for a DASH manifest (best effort, no DOM)
//   describe(v)       "1080p · H.264 · AAC"
//   qualityFor(h)     the protocol quality that picks a height
//
// Nothing here fetches, stores or logs. Signed URLs stay where they already
// are (storage.session, memory-backed); these functions only decide what is
// shown and what is the same.
'use strict'

var VG = globalThis.VG || (globalThis.VG = {})

VG.sources = (() => {
  /** Query parameters that sign or authorise a URL (lower case). */
  const SIGNING = new Set([
    // AWS SigV4 / SigV2, CloudFront
    'x-amz-signature', 'x-amz-credential', 'x-amz-security-token', 'awsaccesskeyid', 'signature', 'key-pair-id', 'policy',
    // Google Cloud Storage
    'x-goog-signature', 'x-goog-credential', 'googleaccessid',
    // Azure SAS
    'sig',
    // Akamai, Fastly, nginx secure_link, generic CDNs
    'hdnts', 'hdntl', 'hdnea', '__token__', 'token', 'access_token', 'auth', 'authorization', 'md5', 'hash', 'hmac', 'sign', 'lsig'
  ])
  /** Query parameters that say when a URL stops working (lower case). */
  const EXPIRY = new Set(['x-amz-expires', 'x-amz-date', 'x-goog-expires', 'x-goog-date', 'expires', 'expire', 'expiry', 'exp', 'se', 'validto', 'ttl'])
  /** Parameters that only defeat caches. Dropped from identity, never shown. */
  const CACHE_BUSTERS = new Set(['_', 'cb', 'cachebust', 'nocache', 'rnd', 'rand', 'random'])

  const MAX_MANIFEST_CHARS = 512 * 1024
  const MAX_ENTRIES = 100

  function parse(url) {
    try {
      const u = new URL(url)
      return u.protocol === 'http:' || u.protocol === 'https:' ? u : null
    } catch (_) {
      return null
    }
  }

  /** Seconds or milliseconds since 1970, as text, to milliseconds. */
  function epochMs(text) {
    if (!/^\d{9,13}$/.test(text)) return null
    const n = Number(text)
    return text.length >= 12 ? n : n * 1000
  }

  /** `20261003T120000Z` (AWS and Google) to milliseconds. */
  function basicIsoMs(text) {
    const m = /^(\d{4})(\d{2})(\d{2})T(\d{2})(\d{2})(\d{2})Z$/.exec(text || '')
    return m ? Date.UTC(+m[1], +m[2] - 1, +m[3], +m[4], +m[5], +m[6]) : null
  }

  /**
   * Whether a URL is signed (carries a signature or token) and whether it
   * expires, and when, as far as the URL itself says. `params` names what
   * was found; values are never returned.
   */
  function analyse(url) {
    const u = parse(url)
    const out = { signed: false, expiring: false, expiresAt: null, params: [] }
    if (!u) return out
    const q = new Map()
    for (const [k, v] of u.searchParams) q.set(k.toLowerCase(), v)
    for (const k of q.keys()) {
      if (SIGNING.has(k) || EXPIRY.has(k)) out.params.push(k)
    }
    // Signed: a signature or token is present. An expiry alone (`exp=`)
    // makes a URL expiring, not signed; Azure's `se` counts only beside `sig`.
    const signing = [...q.keys()].some((k) => SIGNING.has(k))
    const pathToken = /(^|\/)(hdnts|hdnea|__token__)=/i.test(u.pathname)
    out.signed = signing || pathToken

    let at = null
    const amz = basicIsoMs(q.get('x-amz-date'))
    if (amz !== null && /^\d+$/.test(q.get('x-amz-expires') || '')) at = amz + Number(q.get('x-amz-expires')) * 1000
    const goog = basicIsoMs(q.get('x-goog-date'))
    if (at === null && goog !== null && /^\d+$/.test(q.get('x-goog-expires') || '')) at = goog + Number(q.get('x-goog-expires')) * 1000
    for (const k of ['expires', 'expire', 'expiry', 'exp', 'validto']) {
      if (at === null && q.has(k)) at = epochMs(q.get(k))
    }
    if (at === null && q.has('se') && q.has('sig')) {
      const t = Date.parse(q.get('se'))
      if (Number.isFinite(t)) at = t
    }
    if (at === null && q.has('hdnts')) {
      const m = /(?:^|~)exp=(\d{9,13})(?:~|$)/.exec(q.get('hdnts'))
      if (m) at = epochMs(m[1])
    }
    out.expiresAt = at
    out.expiring = at !== null
    return out
  }

  /**
   * What may be shown of a URL: scheme, host, port and path. The query (where
   * signatures, tokens and session ids live), the fragment and any user name
   * are never shown; a query that was there is marked with "?…".
   */
  function displayUrl(url) {
    const u = parse(url)
    if (!u) return ''
    return u.protocol + '//' + u.host + u.pathname + (u.search ? '?…' : '')
  }

  /**
   * A key that is the same for two URLs of the same resource: the same host
   * and path and the same query once signing, expiry and cache-busting
   * parameters are dropped. Conservative: anything else in the query keeps
   * two URLs apart.
   */
  function identity(url) {
    const u = parse(url)
    if (!u) return ''
    const kept = []
    for (const [k, v] of u.searchParams) {
      const name = k.toLowerCase()
      if (SIGNING.has(name) || EXPIRY.has(name) || CACHE_BUSTERS.has(name)) continue
      // Azure SAS fields other than the signature and expiry.
      if (u.searchParams.has('sig') && ['sp', 'sv', 'st', 'sr', 'spr', 'skoid', 'sktid', 'skt', 'ske', 'sks', 'skv'].includes(name)) continue
      kept.push([k, v])
    }
    kept.sort((a, b) => (a[0] === b[0] ? (a[1] < b[1] ? -1 : a[1] > b[1] ? 1 : 0) : a[0] < b[0] ? -1 : 1))
    const query = kept.map(([k, v]) => encodeURIComponent(k) + '=' + encodeURIComponent(v)).join('&')
    return u.protocol + '//' + u.host.toLowerCase() + u.pathname + (query ? '?' + query : '')
  }

  /**
   * One entry per resource. `list` is newest first; the first of each
   * identity is kept and told how many others it stood for (`duplicates`).
   */
  function dedupe(list) {
    const out = []
    const byKey = new Map()
    for (const item of list || []) {
      if (!item || typeof item.url !== 'string') continue
      const key = identity(item.url) || item.url
      const first = byKey.get(key)
      if (first) {
        first.duplicates = (first.duplicates || 0) + 1
        if (!first.size && item.size) first.size = item.size
        continue
      }
      const copy = Object.assign({}, item, { duplicates: 0 })
      byKey.set(key, copy)
      out.push(copy)
    }
    return out
  }

  // ── codecs ──────────────────────────────────────────────────────────────

  const VIDEO_CODECS = [
    [/^(avc1|avc3)\b/i, 'H.264'],
    [/^(hvc1|hev1|dvh1|dvhe)\b/i, 'H.265'],
    [/^av01\b/i, 'AV1'],
    [/^(vp09|vp9)\b/i, 'VP9'],
    [/^vp8\b/i, 'VP8']
  ]
  const AUDIO_CODECS = [
    [/^mp4a\.40\b/i, 'AAC'],
    [/^mp4a\.(69|6b)\b/i, 'MP3'],
    [/^mp4a\b/i, 'AAC'],
    [/^ac-3\b/i, 'AC-3'],
    [/^ec-3\b/i, 'E-AC-3'],
    [/^opus\b/i, 'Opus'],
    [/^flac\b/i, 'FLAC'],
    [/^vorbis\b/i, 'Vorbis']
  ]

  /** `"avc1.640028,mp4a.40.2"` to `{ video: 'H.264', audio: 'AAC' }`. */
  function codecs(text) {
    const out = { video: null, audio: null }
    for (const raw of String(text || '').split(',')) {
      const c = raw.trim()
      // First match wins: the table runs from specific to general.
      const video = VIDEO_CODECS.find(([re]) => re.test(c))
      const audio = AUDIO_CODECS.find(([re]) => re.test(c))
      if (!out.video && video) out.video = video[1]
      if (!out.audio && audio) out.audio = audio[1]
    }
    return out
  }

  function resolve(uri, base) {
    try {
      const u = new URL(uri, base)
      return u.protocol === 'http:' || u.protocol === 'https:' ? u.href : null
    } catch (_) {
      return null
    }
  }

  // ── HLS ─────────────────────────────────────────────────────────────────

  /** `KEY=VALUE,KEY="quoted, value"` to a Map. */
  function attributes(text) {
    const out = new Map()
    const re = /([A-Z0-9-]+)=("[^"]*"|[^,]*)/g
    let m
    while ((m = re.exec(text))) out.set(m[1], m[2].startsWith('"') ? m[2].slice(1, -1) : m[2])
    return out
  }

  /** Key formats that mean DRM (FairPlay, Widevine, PlayReady): never offered. */
  function isDrmKey(attrs) {
    const format = (attrs.get('KEYFORMAT') || '').toLowerCase()
    const method = (attrs.get('METHOD') || '').toUpperCase()
    return method === 'SAMPLE-AES-CTR' || (format !== '' && format !== 'identity')
  }

  /**
   * What an HLS playlist offers. `null` when the text is not one.
   *
   *   kind       'master' (variants) or 'media' (segments)
   *   variants   [{ url, bandwidth, width, height, frameRate, video, audio,
   *                 codecs, audioGroup, subtitleGroup }] best first
   *   audio      [{ url, name, language, group, isDefault }]
   *   subtitles  [{ url, name, language, group, isDefault, forced }]
   *   live       a media playlist without #EXT-X-ENDLIST
   *   encrypted  AES-128 / SAMPLE-AES with a key VoltGet can fetch
   *   drm        a DRM key system; VoltGet does not handle these
   */
  function parseHls(text, baseUrl) {
    const src = String(text || '').slice(0, MAX_MANIFEST_CHARS).replace(/^﻿/, '')
    if (!/^\s*#EXTM3U/.test(src)) return null
    const lines = src.split(/\r?\n/).map((l) => l.trim())
    const out = { kind: 'media', variants: [], audio: [], subtitles: [], live: false, encrypted: false, drm: false, segments: 0 }
    let pendingStream = null
    let ended = false
    for (const line of lines) {
      if (!line) continue
      if (line.startsWith('#EXT-X-STREAM-INF:')) {
        out.kind = 'master'
        pendingStream = attributes(line.slice(18))
        continue
      }
      if (line.startsWith('#EXT-X-MEDIA:')) {
        out.kind = 'master'
        const a = attributes(line.slice(13))
        const type = (a.get('TYPE') || '').toUpperCase()
        const entry = {
          url: a.has('URI') ? resolve(a.get('URI'), baseUrl) : null,
          name: (a.get('NAME') || '').slice(0, 80),
          language: (a.get('LANGUAGE') || '').slice(0, 20),
          group: (a.get('GROUP-ID') || '').slice(0, 80),
          isDefault: (a.get('DEFAULT') || '').toUpperCase() === 'YES'
        }
        if (type === 'AUDIO' && out.audio.length < MAX_ENTRIES) out.audio.push(entry)
        if ((type === 'SUBTITLES' || type === 'CLOSED-CAPTIONS') && out.subtitles.length < MAX_ENTRIES) {
          out.subtitles.push(Object.assign(entry, { forced: (a.get('FORCED') || '').toUpperCase() === 'YES', captions: type === 'CLOSED-CAPTIONS' }))
        }
        continue
      }
      if (line.startsWith('#EXT-X-KEY:') || line.startsWith('#EXT-X-SESSION-KEY:')) {
        const a = attributes(line.slice(line.indexOf(':') + 1))
        if ((a.get('METHOD') || 'NONE').toUpperCase() !== 'NONE') {
          if (isDrmKey(a)) out.drm = true
          else out.encrypted = true
        }
        continue
      }
      if (line.startsWith('#EXTINF')) {
        out.segments++
        continue
      }
      if (line.startsWith('#EXT-X-ENDLIST')) {
        ended = true
        continue
      }
      if (line.startsWith('#')) continue
      if (pendingStream) {
        const a = pendingStream
        pendingStream = null
        const url = resolve(line, baseUrl)
        if (!url || out.variants.length >= MAX_ENTRIES) continue
        const res = /^(\d{1,5})x(\d{1,5})$/.exec(a.get('RESOLUTION') || '')
        const c = codecs(a.get('CODECS'))
        out.variants.push({
          url,
          bandwidth: Number(a.get('AVERAGE-BANDWIDTH') || a.get('BANDWIDTH')) || null,
          width: res ? Number(res[1]) : null,
          height: res ? Number(res[2]) : null,
          frameRate: Number(a.get('FRAME-RATE')) || null,
          video: c.video,
          audio: c.audio,
          codecs: (a.get('CODECS') || '').slice(0, 120),
          audioGroup: a.get('AUDIO') || null,
          subtitleGroup: a.get('SUBTITLES') || null
        })
      }
    }
    out.live = out.kind === 'media' && !ended
    out.variants.sort(byQuality)
    return out
  }

  function byQuality(a, b) {
    return (b.height || 0) - (a.height || 0) || (b.bandwidth || 0) - (a.bandwidth || 0)
  }

  // ── DASH ────────────────────────────────────────────────────────────────

  /** Attributes of one XML start tag (`<Tag a="1" b='2'>`). */
  function xmlAttributes(tag) {
    const out = new Map()
    const re = /([A-Za-z_:][\w:.-]*)\s*=\s*("([^"]*)"|'([^']*)')/g
    let m
    while ((m = re.exec(tag))) out.set(m[1], m[3] !== undefined ? m[3] : m[4])
    return out
  }

  /** `30000/1001` or `25` to frames per second. */
  function rate(text) {
    const m = /^(\d+)(?:\/(\d+))?$/.exec(String(text || ''))
    if (!m) return null
    const n = Number(m[1]) / (m[2] ? Number(m[2]) || 1 : 1)
    return Number.isFinite(n) && n > 0 ? Math.round(n * 1000) / 1000 : null
  }

  /**
   * What a DASH manifest offers, read without a DOM (a service worker has
   * none): adaptation sets and their representations, by regular expression.
   * Good enough to show qualities, languages and DRM; the Core parses the
   * manifest properly when it downloads.
   */
  function parseDash(text) {
    const src = String(text || '').slice(0, MAX_MANIFEST_CHARS)
    const mpd = /<MPD\b[^>]*>/.exec(src)
    if (!mpd) return null
    const top = xmlAttributes(mpd[0])
    const out = {
      kind: 'mpd',
      variants: [],
      audio: [],
      subtitles: [],
      live: (top.get('type') || 'static') === 'dynamic',
      drm: /<ContentProtection\b/.test(src),
      periods: (src.match(/<Period\b/g) || []).length
    }
    const sets = src.match(/<AdaptationSet\b[\s\S]*?<\/AdaptationSet>/g) || []
    for (const set of sets) {
      const head = xmlAttributes(/<AdaptationSet\b[^>]*>/.exec(set)[0])
      const setMime = head.get('mimeType') || ''
      const setType = head.get('contentType') || setMime.split('/')[0]
      const setCodecs = head.get('codecs') || ''
      const lang = (head.get('lang') || '').slice(0, 20)
      const reps = set.match(/<Representation\b[^>]*>/g) || []
      for (const tag of reps) {
        const r = xmlAttributes(tag)
        const mime = r.get('mimeType') || setMime
        const type = setType || mime.split('/')[0]
        const c = codecs(r.get('codecs') || setCodecs)
        const bandwidth = Number(r.get('bandwidth')) || null
        if (type === 'video' && out.variants.length < MAX_ENTRIES) {
          out.variants.push({
            url: null,
            bandwidth,
            width: Number(r.get('width') || head.get('width')) || null,
            height: Number(r.get('height') || head.get('height')) || null,
            frameRate: rate(r.get('frameRate') || head.get('frameRate')),
            video: c.video,
            audio: null,
            codecs: (r.get('codecs') || setCodecs).slice(0, 120)
          })
        } else if (type === 'audio' && out.audio.length < MAX_ENTRIES) {
          out.audio.push({ url: null, name: '', language: lang, group: head.get('id') || '', isDefault: false, codec: c.audio, bandwidth })
        } else if ((type === 'text' || /vtt|ttml|stpp|wvtt/.test(mime + (r.get('codecs') || ''))) && out.subtitles.length < MAX_ENTRIES) {
          out.subtitles.push({ url: null, name: '', language: lang, group: head.get('id') || '', isDefault: false, forced: false })
        }
      }
    }
    out.variants.sort(byQuality)
    return out
  }

  // ── what the user sees and sends ────────────────────────────────────────

  /** "1080p · H.264 · AAC", from what is known. */
  function describe(v) {
    if (!v) return ''
    const parts = []
    // 1080p60: the frame rate only when it is above the usual 30.
    if (v.height) parts.push(v.height + 'p' + (v.frameRate && v.frameRate > 30.5 ? Math.round(v.frameRate) : ''))
    if (v.video) parts.push(v.video)
    if (v.audio) parts.push(v.audio)
    return parts.join(' · ')
  }

  /**
   * The protocol quality that makes VoltGet pick a variant of this height:
   * the largest standard height not above it. `null` when it is not known.
   */
  function qualityFor(height) {
    const h = Number(height)
    if (!Number.isFinite(h) || h <= 0) return null
    if (h >= 2160) return 'p2160'
    if (h >= 1440) return 'p1440'
    if (h >= 1080) return 'p1080'
    if (h >= 720) return 'p720'
    if (h >= 480) return 'p480'
    return 'p360'
  }

  return { analyse, displayUrl, identity, dedupe, codecs, parseHls, parseDash, describe, qualityFor }
})()
