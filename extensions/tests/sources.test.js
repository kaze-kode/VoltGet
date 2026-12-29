// SPDX-License-Identifier: AGPL-3.0-only
// Source intelligence (lib/sources.js): signed and expiring URLs, what may be
// shown, duplicate detection, and what HLS and DASH manifests offer.
//
//   node --test extensions/tests/*.test.js
'use strict'
const test = require('node:test')
const assert = require('node:assert/strict')
const { loadLibs } = require('./harness')

const { VG } = loadLibs(['lib/compat.js', 'lib/sources.js'])
const S = VG.sources
const plain = (v) => JSON.parse(JSON.stringify(v))

test('signed and expiring URLs are recognised, with their expiry when the URL states it', () => {
  const aws =
    'https://bucket.s3.amazonaws.com/v.mp4?X-Amz-Algorithm=AWS4-HMAC-SHA256&X-Amz-Credential=AKIA%2F20261003%2Fus-east-1%2Fs3%2Faws4_request&X-Amz-Date=20261003T120000Z&X-Amz-Expires=600&X-Amz-SignedHeaders=host&X-Amz-Signature=abc123'
  const a = S.analyse(aws)
  assert.equal(a.signed, true)
  assert.equal(a.expiring, true)
  assert.equal(a.expiresAt, Date.UTC(2026, 9, 3, 12, 10, 0))
  assert.ok(a.params.includes('x-amz-signature'))
  // Only names, never values.
  assert.ok(!JSON.stringify(a).includes('abc123'))

  const cloudfront = S.analyse('https://d1.cloudfront.net/v.m3u8?Expires=1790000000&Signature=xyz&Key-Pair-Id=K1')
  assert.deepEqual([cloudfront.signed, cloudfront.expiresAt], [true, 1790000000 * 1000])

  const gcs = S.analyse('https://storage.googleapis.com/b/o.mp4?X-Goog-Algorithm=GOOG4-RSA-SHA256&X-Goog-Date=20261003T000000Z&X-Goog-Expires=3600&X-Goog-Signature=ff')
  assert.deepEqual([gcs.signed, gcs.expiresAt], [true, Date.UTC(2026, 9, 3, 1, 0, 0)])

  const azure = S.analyse('https://acct.blob.core.windows.net/c/f.bin?sv=2022-11-02&se=2026-10-03T13%3A00%3A00Z&sr=b&sp=r&sig=abc%3D')
  assert.deepEqual([azure.signed, azure.expiresAt], [true, Date.UTC(2026, 9, 3, 13, 0, 0)])

  const akamai = S.analyse('https://cdn.example.com/master.m3u8?hdnts=st=1790000000~exp=1790003600~acl=/*~hmac=deadbeef')
  assert.deepEqual([akamai.signed, akamai.expiresAt], [true, 1790003600 * 1000])
  assert.equal(S.analyse('https://cdn.example.com/hdnts=exp=1~hmac=1/master.m3u8').signed, true, 'a token in the path')

  const ms = S.analyse('https://cdn.example.com/f.mp4?token=t&expires=1790000000123')
  assert.deepEqual([ms.signed, ms.expiresAt], [true, 1790000000123])

  // An expiry alone is expiring, not signed; ordinary URLs are neither.
  const lone = S.analyse('https://example.com/f.mp4?exp=1790000000')
  assert.deepEqual([lone.signed, lone.expiring], [false, true])
  for (const url of ['https://example.com/video.mp4', 'https://example.com/watch?v=abc&list=x', 'https://example.com/f?se=2026-01-01', 'not a url', 'ftp://example.com/x?token=1']) {
    const r = S.analyse(url)
    assert.equal(r.signed || r.expiring, false, url)
  }
})

test('only the origin and path of a URL are ever shown', () => {
  assert.equal(S.displayUrl('https://user:pass@cdn.example.com:8443/a/b.mp4?Signature=s&token=t#frag'), 'https://cdn.example.com:8443/a/b.mp4?…')
  assert.equal(S.displayUrl('https://example.com/a.zip'), 'https://example.com/a.zip')
  assert.equal(S.displayUrl('https://example.com/a.zip#x'), 'https://example.com/a.zip')
  assert.equal(S.displayUrl('javascript:alert(1)'), '')
  assert.equal(S.displayUrl('blob:https://example.com/123'), '')
})

test('the same resource under different signatures has one identity; different resources never share one', () => {
  const a = 'https://CDN.example.com/v/master.m3u8?id=7&Expires=1&Signature=a&Key-Pair-Id=K'
  const b = 'https://cdn.example.com/v/master.m3u8?Signature=b&Expires=2&id=7&Key-Pair-Id=K&_=171'
  assert.equal(S.identity(a), S.identity(b))
  assert.equal(S.identity(a), 'https://cdn.example.com/v/master.m3u8?id=7')
  // Anything not known to be volatile keeps URLs apart.
  assert.notEqual(S.identity('https://e.com/f?id=1'), S.identity('https://e.com/f?id=2'))
  assert.notEqual(S.identity('https://e.com/a/f.mp4'), S.identity('https://e.com/b/f.mp4'))
  assert.notEqual(S.identity('https://e.com/f.mp4'), S.identity('http://e.com/f.mp4'))
  // Azure's SAS fields go only when a SAS signature is there.
  assert.equal(S.identity('https://a.blob.core.windows.net/c/f?sp=r&sv=1&sig=x'), 'https://a.blob.core.windows.net/c/f')
  assert.equal(S.identity('https://e.com/f?sp=r&sv=1'), 'https://e.com/f?sp=r&sv=1')
  assert.equal(S.identity('data:text/plain,x'), '')
})

test('dedupe keeps the newest of each resource and says how many it stood for', () => {
  const list = [
    { url: 'https://cdn.example.com/m.m3u8?Signature=new&Expires=2', kind: 'hls' },
    { url: 'https://cdn.example.com/f.mp4', kind: 'video', size: null },
    { url: 'https://cdn.example.com/m.m3u8?Signature=old&Expires=1', kind: 'hls' },
    { url: 'https://cdn.example.com/f.mp4', kind: 'video', size: 5000000 },
    null,
    { kind: 'video' }
  ]
  const out = plain(S.dedupe(list))
  assert.equal(out.length, 2)
  assert.equal(out[0].url, list[0].url)
  assert.equal(out[0].duplicates, 1)
  assert.equal(out[1].size, 5000000, 'a size learnt from a duplicate is kept')
  assert.equal(list[1].size, null, 'the input is not changed')
})

test('codec strings become the names people know', () => {
  assert.deepEqual(plain(S.codecs('avc1.640028,mp4a.40.2')), { video: 'H.264', audio: 'AAC' })
  assert.deepEqual(plain(S.codecs('hvc1.2.4.L150.B0, ec-3')), { video: 'H.265', audio: 'E-AC-3' })
  assert.deepEqual(plain(S.codecs('av01.0.08M.08')), { video: 'AV1', audio: null })
  assert.deepEqual(plain(S.codecs('vp09.00.40.08,opus')), { video: 'VP9', audio: 'Opus' })
  assert.deepEqual(plain(S.codecs('mp4a.69')), { video: null, audio: 'MP3' })
  assert.deepEqual(plain(S.codecs('')), { video: null, audio: null })
})

const MASTER = `#EXTM3U
#EXT-X-VERSION:6
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aac",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,URI="audio/en.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aac",NAME="Deutsch",LANGUAGE="de",URI="audio/de.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="English",LANGUAGE="en",FORCED=NO,URI="subs/en.m3u8"
#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID="cc",NAME="CC1",INSTREAM-ID="CC1"
#EXT-X-STREAM-INF:BANDWIDTH=1400000,AVERAGE-BANDWIDTH=1200000,RESOLUTION=1280x720,CODECS="avc1.64001f,mp4a.40.2",FRAME-RATE=30,AUDIO="aac",SUBTITLES="subs"
720/index.m3u8?token=abc
#EXT-X-STREAM-INF:BANDWIDTH=5000000,RESOLUTION=1920x1080,CODECS="avc1.640028,mp4a.40.2",FRAME-RATE=60.000,AUDIO="aac",SUBTITLES="subs"
https://cdn2.example.com/1080/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=64000,CODECS="mp4a.40.5",AUDIO="aac"
audio-only.m3u8

#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360,CODECS="avc1.4d401e,mp4a.40.2"
javascript:alert(1)
`

test('an HLS master playlist lists its qualities, audio tracks and subtitles', () => {
  const m = plain(S.parseHls(MASTER, 'https://cdn.example.com/v/master.m3u8?sig=1'))
  assert.equal(m.kind, 'master')
  assert.equal(m.drm, false)
  // Best first; a variant whose URI is not http(s) is dropped.
  assert.deepEqual(
    m.variants.map((v) => [v.height, v.video, v.audio, v.url]),
    [
      [1080, 'H.264', 'AAC', 'https://cdn2.example.com/1080/index.m3u8'],
      [720, 'H.264', 'AAC', 'https://cdn.example.com/v/720/index.m3u8?token=abc'],
      [null, null, 'AAC', 'https://cdn.example.com/v/audio-only.m3u8']
    ]
  )
  assert.equal(m.variants[1].bandwidth, 1200000, 'the average bandwidth when given')
  assert.equal(m.variants[0].frameRate, 60)
  assert.equal(m.variants[0].audioGroup, 'aac')
  assert.deepEqual(m.audio.map((a) => [a.language, a.isDefault, a.url]), [
    ['en', true, 'https://cdn.example.com/v/audio/en.m3u8'],
    ['de', false, 'https://cdn.example.com/v/audio/de.m3u8']
  ])
  assert.deepEqual(m.subtitles.map((s) => [s.language, s.captions, s.url]), [
    ['en', false, 'https://cdn.example.com/v/subs/en.m3u8'],
    ['', true, null]
  ])
  assert.equal(S.describe(m.variants[0]), '1080p60 · H.264 · AAC')
  assert.equal(S.describe(m.variants[1]), '720p · H.264 · AAC')
  assert.equal(S.describe(m.variants[2]), 'AAC')
})

test('an HLS media playlist says whether it is live, encrypted or DRM-protected', () => {
  const vod = '#EXTM3U\n#EXT-X-TARGETDURATION:6\n#EXT-X-KEY:METHOD=AES-128,URI="key.bin",IV=0x1\n#EXTINF:6,\na.ts\n#EXTINF:6,\nb.ts\n#EXT-X-ENDLIST\n'
  const v = plain(S.parseHls(vod, 'https://e.com/p.m3u8'))
  assert.deepEqual([v.kind, v.live, v.encrypted, v.drm, v.segments], ['media', false, true, false, 2])

  const live = '﻿#EXTM3U\r\n#EXT-X-TARGETDURATION:2\r\n#EXTINF:2,\r\nlive1.ts\r\n'
  assert.equal(S.parseHls(live, 'https://e.com/l.m3u8').live, true)

  const fairplay = '#EXTM3U\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI="skd://key",KEYFORMAT="com.apple.streamingkeydelivery",KEYFORMATVERSIONS="1"\n#EXTINF:6,\na.ts\n#EXT-X-ENDLIST\n'
  assert.deepEqual(plain(S.parseHls(fairplay, 'https://e.com/p.m3u8')).drm, true)
  const widevine = '#EXTM3U\n#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES-CTR,URI="data:x",KEYFORMAT="urn:uuid:edef8ba9-79d6-4ace-a3c8-27dcd51d21ed"\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n'
  assert.equal(S.parseHls(widevine, 'https://e.com/p.m3u8').drm, true)
  assert.equal(S.parseHls('#EXTM3U\n#EXT-X-KEY:METHOD=NONE\n#EXTINF:1,\na.ts\n', 'https://e.com/').encrypted, false)

  for (const notHls of ['', '<html>', '{"x":1}', 'EXTM3U', null]) assert.equal(S.parseHls(notHls, 'https://e.com/'), null)
})

test('manifest parsing is bounded', () => {
  let text = '#EXTM3U\n'
  for (let i = 0; i < 500; i++) text += `#EXT-X-STREAM-INF:BANDWIDTH=${i + 1},RESOLUTION=1x${i + 1}\nv${i}.m3u8\n`
  const m = S.parseHls(text, 'https://e.com/')
  assert.equal(m.variants.length, 100)
  // A huge text costs a bounded slice, not a hang.
  const huge = '#EXTM3U\n' + '#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8\n'.repeat(200000)
  const started = Date.now()
  assert.equal(S.parseHls(huge, 'https://e.com/').variants.length, 100)
  assert.ok(Date.now() - started < 2000)
})

const MPD = `<?xml version="1.0"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10M">
  <Period id="1">
    <AdaptationSet mimeType="video/mp4" codecs="avc1.640028" segmentAlignment="true">
      <Representation id="v1" bandwidth="800000" width="640" height="360"/>
      <Representation id="v2" bandwidth="5000000" width="1920" height="1080" frameRate="30000/1001"/>
      <Representation id="v3" bandwidth='2500000' width='1280' height='720' codecs='hvc1.1.6.L93.B0'/>
    </AdaptationSet>
    <AdaptationSet contentType="audio" mimeType="audio/mp4" lang="en" codecs="mp4a.40.2">
      <Representation id="a1" bandwidth="128000"/>
    </AdaptationSet>
    <AdaptationSet contentType="text" mimeType="text/vtt" lang="fr">
      <Representation id="t1" bandwidth="1000"/>
    </AdaptationSet>
  </Period>
</MPD>`

test('a DASH manifest lists its qualities, languages, DRM and periods without a DOM', () => {
  const d = plain(S.parseDash(MPD))
  assert.deepEqual(
    d.variants.map((v) => [v.height, v.video, v.bandwidth]),
    [
      [1080, 'H.264', 5000000],
      [720, 'H.265', 2500000],
      [360, 'H.264', 800000]
    ]
  )
  assert.equal(d.variants[0].frameRate, 29.97)
  assert.deepEqual(d.audio.map((a) => [a.language, a.codec]), [['en', 'AAC']])
  assert.deepEqual(d.subtitles.map((s) => s.language), ['fr'])
  assert.deepEqual([d.live, d.drm, d.periods], [false, false, 1])

  const protectedLive = MPD.replace('type="static"', 'type="dynamic"')
    .replace('<Period id="1">', '<Period id="1"><ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011" value="cenc"/>')
    .replace('</Period>', '</Period><Period id="2"></Period>')
  const p = plain(S.parseDash(protectedLive))
  assert.deepEqual([p.live, p.drm, p.periods], [true, true, 2])
  assert.equal(S.parseDash('#EXTM3U'), null)
})

test('a height maps to the quality that picks it', () => {
  const cases = [[2160, 'p2160'], [4320, 'p2160'], [1440, 'p1440'], [1080, 'p1080'], [1088, 'p1080'], [720, 'p720'], [576, 'p480'], [480, 'p480'], [360, 'p360'], [144, 'p360'], [0, null], [null, null], ['x', null]]
  for (const [h, q] of cases) assert.equal(S.qualityFor(h), q, String(h))
})
