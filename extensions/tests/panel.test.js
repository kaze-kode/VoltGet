// SPDX-License-Identifier: AGPL-3.0-only
// The popup's "This page" panel (lib/panel.js): grouping, the qualities
// VoltGet will actually honour, what is never offered, what a row may show,
// and how a manifest is read.
//
//   node --test extensions/tests/*.test.js
'use strict'
const test = require('node:test')
const assert = require('node:assert/strict')
const { loadLibs } = require('./harness')

const { VG } = loadLibs(['lib/compat.js', 'lib/sources.js', 'lib/panel.js'])
const P = VG.panel
const S = VG.sources
const plain = (v) => JSON.parse(JSON.stringify(v))
/** Deep equality across the vm boundary (the library's arrays are another realm's). */
const eq = (actual, expected, message) => assert.deepEqual(plain(actual), expected, message)
/** Every quality the background accepts from the popup (background.js QUALITIES). */
const PROTOCOL_QUALITIES = ['best', 'p2160', 'p1440', 'p1080', 'p720', 'p480', 'p360', 'audio', 'mp3']

const MASTER = `#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aac",NAME="English",LANGUAGE="en",DEFAULT=YES,URI="audio/en.m3u8?token=AUDIOSECRET"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aac",NAME="Deutsch",LANGUAGE="de",URI="audio/de.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="English",LANGUAGE="en",URI="subs/en.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=1400000,RESOLUTION=1280x720,CODECS="avc1.64001f,mp4a.40.2",AUDIO="aac",SUBTITLES="subs"
720/index.m3u8?token=VARIANTSECRET
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,CODECS="avc1.640028,mp4a.40.2",FRAME-RATE=60.000,AUDIO="aac",SUBTITLES="subs"
https://cdn2.example.com/1080/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=64000,CODECS="mp4a.40.5",AUDIO="aac"
audio-only.m3u8
`
const SIGNED_MASTER_URL = 'https://cdn.example.com/v/master.m3u8?X-Amz-Signature=SIGSECRET&X-Amz-Date=20261003T120000Z&X-Amz-Expires=600'
const PLAIN_MASTER_URL = 'https://cdn.example.com/v/master.m3u8'

function ladder(heights, extra = '') {
  let text = '#EXTM3U\n'
  heights.forEach((h, i) => {
    text += `#EXT-X-STREAM-INF:BANDWIDTH=${(h || 1) * 1000 + i},${h ? `RESOLUTION=${Math.round((h * 16) / 9)}x${h},` : ''}CODECS="avc1.64001f,mp4a.40.2"${extra}\nv${i}.m3u8\n`
  })
  return S.parseHls(text, 'https://e.com/m.m3u8')
}

test('detections are grouped into Media detected and Files detected', () => {
  const items = [
    { url: 'https://e.com/a.m3u8', kind: 'hls' },
    { url: 'https://e.com/doc.pdf', kind: 'file' },
    { url: 'https://e.com/b.mpd', kind: 'dash' },
    { url: 'https://e.com/c.mp4', kind: 'video' },
    { url: 'https://e.com/d.mp3', kind: 'audio' },
    { url: 'https://e.com/', kind: 'page' },
    { kind: 'file' },
    null
  ]
  const g = P.group(items)
  eq(g.media.map((m) => m.kind), ['hls', 'dash', 'video', 'audio'])
  eq(g.files.map((m) => m.url), ['https://e.com/doc.pdf'])
  eq(['hls', 'dash', 'video', 'audio', 'file'].map(P.protocolKind), ['stream', 'stream', 'file', 'file', 'file'])
})

test("pickVideo picks what the Core's pick_video picks (plan.rs table)", () => {
  // The ladder and expectations of `pick_video_table` in crates/voltget-media/src/plan.rs.
  const LADDER = [[360, 800000], [720, 2500000], [1080, 5000000], [1080, 6000000], [2160, 16000000]].map(([height, bandwidth]) => ({ height, bandwidth }))
  const cases = [['best', 4], ['p2160', 4], ['p1440', 3], ['p1080', 3], ['p720', 1], ['p480', 0], ['p360', 0]]
  for (const [q, i] of cases) assert.equal(P.pickVideo(LADDER, q), i, q)
  // None fits: the shortest. Unknown heights count only when none is known.
  const tall = [{ height: 1080, bandwidth: 5 }, { height: 720, bandwidth: 3 }, { height: 720, bandwidth: 2 }]
  assert.equal(P.pickVideo(tall, 'p360'), 1)
  assert.equal(P.pickVideo([{ bandwidth: 1 }, { bandwidth: 3 }, { bandwidth: 2 }], 'p360'), 1)
  assert.equal(P.pickVideo([{ bandwidth: 99000000 }, { height: 480, bandwidth: 1 }], 'best'), 1)
  assert.equal(P.pickVideo([], 'best'), -1)
  // Exact ties keep manifest order.
  assert.equal(P.pickVideo([{ height: 720, bandwidth: 5 }, { height: 720, bandwidth: 5 }], 'best'), 0)
})

test('an HLS master offers Best, the qualities VoltGet honours, and Audio only', () => {
  const info = S.parseHls(MASTER, SIGNED_MASTER_URL)
  const o = plain(P.offer('hls', info))
  assert.equal(o.status, 'ok')
  eq(o.best, { quality: 'best', label: '1080p60 · H.264 · AAC', height: 1080, needsMux: true })
  eq(o.choices.map((c) => [c.quality, c.label]), [
    ['best', '1080p60 · H.264 · AAC'],
    ['p720', '720p · H.264 · AAC'],
    ['audio', 'Audio only · AAC']
  ])
  assert.equal(o.hidden, 0)
  eq(o.tracks, { audio: 2, subtitles: 1 })
  for (const c of o.choices) assert.ok(PROTOCOL_QUALITIES.includes(c.quality), c.quality)

  // Separate audio needs FFmpeg in VoltGet; without it the choice says so.
  const noMux = plain(P.offer('hls', info, { canMux: false }))
  assert.equal(noMux.best.note, 'Needs FFmpeg in VoltGet')
  assert.equal(noMux.choices.find((c) => c.quality === 'audio').note, undefined)
})

test('a quality the protocol cannot ask for is not offered, and is counted', () => {
  // p480 picks the 360p variant, so 540p cannot be chosen from the browser.
  const o = P.offer('hls', ladder([1080, 720, 540, 360]))
  eq(o.choices.map((c) => [c.quality, c.height]), [['best', 1080], ['p720', 720], ['p360', 360]])
  assert.equal(o.hidden, 1)
  // Whatever is offered, sending it makes the Core choose exactly that height.
  const info = ladder([1088, 900, 720, 576, 480, 240])
  const video = info.variants
  for (const c of P.offer('hls', info).choices) assert.equal(video[P.pickVideo(video, c.quality)].height, c.height, c.quality)
  // The tallest is reached by Best even at a height no pN names.
  assert.equal(P.offer('hls', info).best.height, 1088)
  // No audio rendition and the lowest variant is video: no Audio only.
  assert.ok(!P.offer('hls', info).choices.some((c) => c.quality === 'audio'))
  // One quality only: nothing to choose.
  eq(plain(P.offer('hls', ladder([720])).choices), [])
  // No heights at all: Best only (the Core ranks by bandwidth).
  const unknown = P.offer('hls', ladder([0, 0]))
  eq([unknown.best.label, unknown.choices.length], ['H.264 · AAC', 0])
})

test('an audio-only variant offers Audio only; an audio-only stream offers just Best', () => {
  const withAudioVariant = S.parseHls(
    '#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=900000,RESOLUTION=640x360,CODECS="avc1.4d401e,mp4a.40.2"\nv.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2000000,RESOLUTION=1280x720,CODECS="avc1.4d401f,mp4a.40.2"\nw.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=96000,CODECS="mp4a.40.2"\na.m3u8\n',
    'https://e.com/m.m3u8'
  )
  eq(P.offer('hls', withAudioVariant).choices.map((c) => c.label), ['720p · H.264 · AAC', '360p · H.264 · AAC', 'Audio only · AAC'])
  const audioStream = S.parseHls('#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=96000,CODECS="mp4a.40.2"\na.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=192000,CODECS="mp4a.40.2"\nb.m3u8\n', 'https://e.com/m.m3u8')
  const o = P.offer('hls', audioStream)
  eq([o.status, o.best.label, o.choices.length], ['ok', 'Audio only · AAC', 0])
})

test('DRM, live, multi-period and unreadable manifests', () => {
  const fairplay = S.parseHls('#EXTM3U\n#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES,URI="skd://k",KEYFORMAT="com.apple.streamingkeydelivery"\n#EXT-X-STREAM-INF:BANDWIDTH=1,RESOLUTION=1280x720\nv.m3u8\n', 'https://e.com/')
  const drm = P.offer('hls', fairplay)
  eq([drm.status, drm.best, drm.choices.length], ['drm', null, 0])
  assert.match(drm.reason, /DRM/)

  const live = P.offer('hls', S.parseHls('#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2,\na.ts\n', 'https://e.com/'))
  eq([live.status, live.best], ['live', null])

  const vod = P.offer('hls', S.parseHls('#EXTM3U\n#EXTINF:2,\na.ts\n#EXT-X-ENDLIST\n', 'https://e.com/'))
  eq([vod.status, vod.best.quality, vod.best.label, vod.choices.length], ['ok', 'best', 'Single quality', 0])

  const mpd = (attrs, body) => `<MPD type="${attrs}">${body}</MPD>`
  const sets =
    '<Period><AdaptationSet mimeType="video/mp4" codecs="avc1.640028"><Representation bandwidth="5000000" height="1080"/><Representation bandwidth="2500000" height="720"/></AdaptationSet>' +
    '<AdaptationSet contentType="audio" mimeType="audio/mp4" codecs="mp4a.40.2" lang="en"><Representation bandwidth="128000"/></AdaptationSet></Period>'
  const dash = plain(P.offer('dash', S.parseDash(mpd('static', sets))))
  eq(dash.choices.map((c) => [c.quality, c.label, c.needsMux]), [
    ['best', '1080p · H.264 · AAC', true],
    ['p720', '720p · H.264 · AAC', true],
    ['audio', 'Audio only · AAC', false]
  ])
  assert.equal(P.offer('dash', S.parseDash(mpd('dynamic', sets))).status, 'live')
  assert.equal(P.offer('dash', S.parseDash(mpd('static', sets + sets))).status, 'unsupported')
  assert.equal(P.offer('dash', S.parseDash(mpd('static', sets.replace('<Period>', '<Period><ContentProtection schemeIdUri="x"/>')))).status, 'drm')

  // Not read: Best is still offered (VoltGet reads the manifest itself), nothing else.
  const unknown = plain(P.offer('hls', null))
  eq([unknown.status, unknown.best.quality, unknown.choices], ['unknown', 'best', []])
  assert.equal(P.offer('dash', null, { canMux: false }).best.note, 'Needs FFmpeg in VoltGet')
})

test('a row never carries a URL: no query, no signature, no variant address', () => {
  const info = S.parseHls(MASTER, SIGNED_MASTER_URL)
  const item = Object.assign({ url: SIGNED_MASTER_URL, kind: 'hls', name: '', meta: '', size: null, duplicates: 2 }, S.analyse(SIGNED_MASTER_URL))
  const c = P.card(item, info, { now: Date.UTC(2026, 9, 3, 12, 5, 0) })
  const text = JSON.stringify(c)
  for (const secret of ['SIGSECRET', 'X-Amz', 'VARIANTSECRET', 'AUDIOSECRET', 'cdn2.example.com', '1080/index', 'audio/en', 'subs/en', 'token=']) {
    assert.ok(!text.includes(secret), secret)
  }
  assert.equal(c.where, 'https://cdn.example.com/v/master.m3u8?…')
  assert.equal(c.title, 'master.m3u8')
  assert.equal(c.link, 'Link expires in 5 min')
  eq(c.details, ['cdn.example.com', '2 audio tracks', '1 subtitle', '2 duplicates'])
  eq([c.badge, c.sendKind], ['HLS', 'stream'])

  // A file: its own name, a size, no offer.
  const f = P.card({ url: 'https://files.example.com/dl/Report%202026.pdf?session=abc', kind: 'file', name: '', size: 2500000 }, null)
  eq([f.title, f.where, f.offer, f.sendKind, f.link], ['Report 2026.pdf', 'https://files.example.com/dl/Report%202026.pdf?…', null, 'file', ''])
  eq(f.details, ['files.example.com', '2.5 MB'])
  // Expired and long-lived links.
  assert.equal(P.linkState({ url: 'https://e.com/a?Expires=1', expiresAt: 1000 }, 5000000), 'Link expired')
  assert.equal(P.linkState({ url: 'https://e.com/a?token=1' }), 'Signed link')
})

test('Send all sends files as files, streams at Best, and never what cannot be downloaded', () => {
  const drm = S.parseHls('#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI="skd://k",KEYFORMAT="com.apple.streamingkeydelivery"\n#EXTINF:6,\na.ts\n#EXT-X-ENDLIST\n', 'https://e.com/')
  const items = [
    { url: 'https://e.com/a.m3u8', kind: 'hls' },
    { url: 'https://e.com/b.m3u8', kind: 'hls' },
    { url: 'https://e.com/c.pdf', kind: 'file' },
    { url: 'https://e.com/d.mp4', kind: 'video' },
    { url: 'https://e.com/e.mpd', kind: 'dash' }
  ]
  const sent = plain(P.sendAll(items, [null, drm, undefined, undefined, null]))
  eq(sent, [
    { url: 'https://e.com/a.m3u8', kind: 'stream', quality: 'best' },
    { url: 'https://e.com/c.pdf', kind: 'file', quality: null },
    { url: 'https://e.com/d.mp4', kind: 'file', quality: null },
    { url: 'https://e.com/e.mpd', kind: 'stream', quality: 'best' }
  ])
  // Only the protocol's own item fields: nothing new is sent.
  for (const it of sent) eq(Object.keys(it).sort(), ['kind', 'quality', 'url'])
})

function response(text, { ok = true, url = '', length, chunks } = {}) {
  const bytes = new TextEncoder().encode(text)
  const res = {
    ok,
    url,
    headers: { get: (n) => (n === 'content-length' && length !== undefined ? String(length) : null) },
    text: async () => text,
    cancelled: false
  }
  if (chunks) {
    let i = 0
    res.body = {
      getReader: () => ({
        read: async () => (i++ < chunks ? { done: false, value: bytes } : { done: true }),
        cancel: async () => {
          res.cancelled = true
        }
      })
    }
  }
  return res
}

test('a manifest is read once, without cookies, cache or referrer, and bounded', async () => {
  const calls = []
  const fetchFn = async (url, init) => {
    calls.push([url, init])
    return response(MASTER, { url: 'https://redirected.example.com/live/master.m3u8' })
  }
  const info = await P.readManifest({ url: PLAIN_MASTER_URL, kind: 'hls' }, { fetch: fetchFn })
  assert.equal(calls.length, 1)
  assert.equal(calls[0][0], PLAIN_MASTER_URL)
  eq([calls[0][1].credentials, calls[0][1].cache, calls[0][1].referrerPolicy, calls[0][1].method], ['omit', 'no-store', 'no-referrer', 'GET'])
  // Relative variants resolve against where the manifest really came from.
  assert.equal(info.variants.find((v) => v.height === 720).url, 'https://redirected.example.com/live/720/index.m3u8?token=VARIANTSECRET')

  const none = async () => {
    throw new Error('must not fetch')
  }
  for (const item of [{ url: 'https://e.com/a.mp4', kind: 'video' }, { url: 'https://e.com/a.pdf', kind: 'file' }, { url: 'blob:https://e.com/x', kind: 'hls' }, null]) {
    assert.equal(await P.readManifest(item, { fetch: none }), null)
  }
  const one = async (res) => P.readManifest({ url: 'https://e.com/m.mpd', kind: 'dash' }, { fetch: async () => res })
  assert.equal(await one(response('<html>', { ok: false })), null, 'an error status')
  assert.equal(await one(response('<html>not a manifest</html>')), null, 'not a manifest')
  assert.equal(await one(response('<MPD/>', { length: 2 * 1024 * 1024 })), null, 'declared too large')
  const big = response('#'.repeat(64 * 1024), { chunks: 20 })
  assert.equal(await one(big), null, 'streamed past the cap')
  assert.equal(big.cancelled, true)
  assert.equal(await P.readManifest({ url: 'https://e.com/m.m3u8', kind: 'hls' }, { fetch: async () => { throw new TypeError('Failed to fetch') } }), null)

  // A server that never answers is given up on.
  const hang = (url, init) => new Promise((_, reject) => init.signal.addEventListener('abort', () => reject(new Error('aborted'))))
  const started = Date.now()
  assert.equal(await P.readManifest({ url: 'https://e.com/m.m3u8', kind: 'hls' }, { fetch: hang, timeoutMs: 50 }), null)
  assert.ok(Date.now() - started < 2000)
})

// Owner decision, 2026-10-05: a signed, expiring or token-carrying manifest
// may be single-use or short-lived; the popup does not spend it to list
// qualities. The row offers Download Best and VoltGet fetches it.
test('a signed or expiring manifest is never read by the popup', async () => {
  // Counted, not thrown: readManifest swallows a failed fetch.
  let fetched = 0
  const none = async () => {
    fetched++
    return response(MASTER)
  }
  const signed = [
    { url: SIGNED_MASTER_URL, kind: 'hls' },
    { url: 'https://cdn.example.com/v/master.m3u8?token=abc', kind: 'hls' },
    { url: 'https://cdn.example.com/v/manifest.mpd?exp=4000000000', kind: 'dash' },
    { url: 'https://cdn.example.com/hdnts=exp=4000000000~hmac=ab/v/master.m3u8', kind: 'hls' },
    { url: PLAIN_MASTER_URL, kind: 'hls', signed: true },
    { url: PLAIN_MASTER_URL, kind: 'hls', expiring: true },
    { url: PLAIN_MASTER_URL, kind: 'hls', expiresAt: 4000000000000 }
  ]
  for (const item of signed) {
    assert.equal(P.mayRead(item), false, item.url)
    assert.equal(await P.readManifest(item, { fetch: none }), null, item.url)
  }
  assert.equal(fetched, 0, 'nothing was fetched')
  assert.equal(P.mayRead({ url: PLAIN_MASTER_URL, kind: 'hls' }), true)
  // Not read: Best only, and Send all still sends it at Best.
  const o = P.offer('hls', null)
  eq([o.status, o.best.quality, o.choices.length], ['unknown', 'best', 0])
  eq(P.sendAll([signed[0]], [null]), [{ url: SIGNED_MASTER_URL, kind: 'stream', quality: 'best' }])
})
