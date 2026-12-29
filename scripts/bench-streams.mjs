#!/usr/bin/env node
// SPDX-License-Identifier: AGPL-3.0-only
// Stream engines compared on the same local, authorized, non-DRM fixtures
// (owner directive 07, P10). One bounded invocation (cap 55 min).
//
//   node scripts/bench-streams.mjs --ffmpeg <dir> --out <dir>
//        [--nm3u8 <N_m3u8DL-RE.exe>] [--streamlink <streamlink.exe>] [--voltget <media_fetch.exe>]
//
// Fixtures are made here by the FFmpeg given (test patterns and tones, no
// copyrighted media) and served from 127.0.0.1 by this script:
//   hls-multi   HLS: 2 video variants, separate audio in en and de, WebVTT subtitles (en)
//   hls-aes     HLS: fMP4 segments, AES-128 with a key URI
//   hls-disc    HLS: TS with a discontinuity (two encodes, clocks restart)
//   dash-sep    DASH: 2 video representations, audio in en and de, SegmentTemplate
//   dash-multi  DASH: two periods
//   hls-live    HLS live: a sliding 6-segment window advancing every 2 s, ending after 30 s
// Every engine downloads the best quality of each; its output is checked with
// ffprobe (streams, codecs, duration) and decoded completely. Recorded per run:
// success, wall time, output size, streams, duration error, audio tracks, and
// what the engine could not do. Nothing here is a claim about any website.
import { spawn, spawnSync } from 'node:child_process'
import http from 'node:http'
import fs from 'node:fs'
import path from 'node:path'

const args = process.argv.slice(2)
const opt = (n) => (args.includes(n) ? args[args.indexOf(n) + 1] : null)
const ffdir = opt('--ffmpeg')
const out = opt('--out')
if (!ffdir || !out) {
  console.error('usage: bench-streams.mjs --ffmpeg <dir> --out <dir> [--nm3u8 exe] [--streamlink exe] [--voltget exe]')
  process.exit(2)
}
const FF = path.join(ffdir, 'ffmpeg.exe')
const FP = path.join(ffdir, 'ffprobe.exe')
const started = Date.now()
const CAP = 55 * 60_000
const fx = path.join(out, 'fixtures')
fs.mkdirSync(fx, { recursive: true })

function ff(cwd, a) {
  const r = spawnSync(FF, ['-nostdin', '-hide_banner', '-loglevel', 'error', '-y', ...a], { cwd, encoding: 'utf8', timeout: 10 * 60_000, windowsHide: true })
  if (r.status !== 0) throw new Error('fixture: ' + (r.stderr || '').trim().split('\n').pop())
}
const enc = ['-c:v', 'libopenh264', '-pix_fmt', 'yuv420p', '-g', '25', '-c:a', 'aac']

function make() {
  const d = (n) => {
    const p = path.join(fx, n)
    fs.mkdirSync(p, { recursive: true })
    return p
  }
  // hls-multi
  let p = d('hls-multi')
  if (!fs.existsSync(path.join(p, 'master.m3u8'))) {
    ff(p, ['-f', 'lavfi', '-i', 'testsrc2=size=1280x720:rate=25:duration=20', '-f', 'lavfi', '-i', 'sine=frequency=440:duration=20', '-f', 'lavfi', '-i', 'sine=frequency=660:duration=20',
      '-filter_complex', '[0:v]split=2[a][b];[b]scale=640:360[c]', '-map', '[a]', '-map', '[c]', '-map', '1:a', '-map', '2:a',
      '-c:v', 'libopenh264', '-pix_fmt', 'yuv420p', '-g', '25', '-b:v:0', '2000k', '-b:v:1', '700k', '-c:a', 'aac', '-b:a', '128k',
      '-f', 'hls', '-hls_time', '4', '-hls_playlist_type', 'vod', '-master_pl_name', 'master.m3u8',
      '-var_stream_map', 'v:0,agroup:aud v:1,agroup:aud a:0,agroup:aud,language:en,name:English,default:yes a:1,agroup:aud,language:de,name:Deutsch',
      '-hls_segment_filename', 'seg_%v_%03d.ts', 'stream_%v.m3u8'])
    // WebVTT subtitles, one segmented track, added to the master.
    const vtt = (i) => `WEBVTT\nX-TIMESTAMP-MAP=MPEGTS:126000,LOCAL:00:00:00.000\n\n00:00:${String(i * 4 + 1).padStart(2, '0')}.000 --> 00:00:${String(i * 4 + 3).padStart(2, '0')}.000\nLine ${i + 1}\n`
    let pl = '#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:4\n#EXT-X-PLAYLIST-TYPE:VOD\n'
    for (let i = 0; i < 5; i++) {
      fs.writeFileSync(path.join(p, `sub_${i}.vtt`), vtt(i))
      pl += `#EXTINF:4.0,\nsub_${i}.vtt\n`
    }
    fs.writeFileSync(path.join(p, 'subs_en.m3u8'), pl + '#EXT-X-ENDLIST\n')
    let m = fs.readFileSync(path.join(p, 'master.m3u8'), 'utf8')
    m = m.replace('#EXTM3U', '#EXTM3U\n#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="subs",NAME="English",LANGUAGE="en",DEFAULT=NO,AUTOSELECT=YES,URI="subs_en.m3u8"')
    m = m.replace(/(#EXT-X-STREAM-INF:[^\n]*AUDIO="aud")/g, '$1,SUBTITLES="subs"')
    fs.writeFileSync(path.join(p, 'master.m3u8'), m)
  }
  // hls-aes (fMP4 + AES-128)
  p = d('hls-aes')
  if (!fs.existsSync(path.join(p, 'index.m3u8'))) {
    fs.writeFileSync(path.join(p, 'key.bin'), Buffer.from('000102030405060708090a0b0c0d0e0f', 'hex'))
    fs.writeFileSync(path.join(p, 'keyinfo.txt'), `http://127.0.0.1:PORT/hls-aes/key.bin\n${path.join(p, 'key.bin')}\n00000000000000000000000000000001\n`)
    ff(p, ['-f', 'lavfi', '-i', 'testsrc=size=960x540:rate=25:duration=16', '-f', 'lavfi', '-i', 'sine=frequency=330:duration=16', ...enc, '-shortest',
      '-f', 'hls', '-hls_time', '4', '-hls_playlist_type', 'vod', '-hls_key_info_file', 'keyinfo.txt', '-hls_segment_filename', 's%03d.ts', 'index.m3u8'])
  }
  // hls-disc
  p = d('hls-disc')
  if (!fs.existsSync(path.join(p, 'index.m3u8'))) {
    ff(p, ['-f', 'lavfi', '-i', 'testsrc=size=640x360:rate=25:duration=8', '-f', 'lavfi', '-i', 'sine=duration=8', ...enc, '-shortest', '-f', 'hls', '-hls_time', '4', '-hls_playlist_type', 'vod', '-hls_segment_filename', 'a%d.ts', 'a.m3u8'])
    ff(p, ['-f', 'lavfi', '-i', 'smptebars=size=640x360:rate=25:duration=8', '-f', 'lavfi', '-i', 'sine=frequency=880:duration=8', ...enc, '-shortest', '-f', 'hls', '-hls_time', '4', '-hls_playlist_type', 'vod', '-hls_segment_filename', 'b%d.ts', 'b.m3u8'])
    const segs = (f) => fs.readFileSync(path.join(p, f), 'utf8').split('\n').filter((l) => l.startsWith('#EXTINF') || l.endsWith('.ts'))
    const body = ['#EXTM3U', '#EXT-X-VERSION:3', '#EXT-X-TARGETDURATION:4', '#EXT-X-PLAYLIST-TYPE:VOD', ...segs('a.m3u8'), '#EXT-X-DISCONTINUITY', ...segs('b.m3u8'), '#EXT-X-ENDLIST', '']
    fs.writeFileSync(path.join(p, 'index.m3u8'), body.join('\n'))
  }
  // dash-sep
  p = d('dash-sep')
  if (!fs.existsSync(path.join(p, 'manifest.mpd'))) {
    ff(p, ['-f', 'lavfi', '-i', 'testsrc2=size=1280x720:rate=25:duration=20', '-f', 'lavfi', '-i', 'sine=frequency=440:duration=20', '-f', 'lavfi', '-i', 'sine=frequency=550:duration=20',
      '-filter_complex', '[0:v]split=2[a][b];[b]scale=640:360[c]', '-map', '[a]', '-map', '[c]', '-map', '1:a', '-map', '2:a',
      '-c:v', 'libopenh264', '-pix_fmt', 'yuv420p', '-g', '25', '-b:v:0', '2000k', '-b:v:1', '700k', '-c:a', 'aac',
      '-metadata:s:a:0', 'language=eng', '-metadata:s:a:1', 'language=deu',
      '-f', 'dash', '-seg_duration', '4', '-use_template', '1', '-use_timeline', '0', '-adaptation_sets', 'id=0,streams=v id=1,streams=2 id=2,streams=3', 'manifest.mpd'])
  }
  // dash-multi: two periods, hand-joined from two single-period packages
  p = d('dash-multi')
  if (!fs.existsSync(path.join(p, 'manifest.mpd'))) {
    for (const n of ['p1', 'p2']) {
      const q = path.join(p, n)
      fs.mkdirSync(q, { recursive: true })
      ff(q, ['-f', 'lavfi', '-i', `testsrc=size=640x360:rate=25:duration=8`, '-f', 'lavfi', '-i', 'sine=duration=8', ...enc, '-shortest', '-f', 'dash', '-seg_duration', '4', '-use_template', '1', '-use_timeline', '0', '-adaptation_sets', 'id=0,streams=v id=1,streams=a', 'manifest.mpd'])
    }
    const period = (n, start) => {
      const m = fs.readFileSync(path.join(p, n, 'manifest.mpd'), 'utf8')
      const body = m.slice(m.indexOf('<Period'), m.indexOf('</Period>') + '</Period>'.length)
      return body.replace(/<Period[^>]*>/, `<Period id="${n}" start="PT${start}S" duration="PT8S"><BaseURL>${n}/</BaseURL>`)
    }
    const head = fs.readFileSync(path.join(p, 'p1', 'manifest.mpd'), 'utf8')
    const mpd = head.slice(0, head.indexOf('<Period')).replace(/mediaPresentationDuration="[^"]*"/, 'mediaPresentationDuration="PT16S"') + period('p1', 0) + period('p2', 8) + '\n</MPD>\n'
    fs.writeFileSync(path.join(p, 'manifest.mpd'), mpd)
  }
  // hls-live source: 40 s of 2-second segments
  p = d('hls-live')
  if (!fs.existsSync(path.join(p, 'all.m3u8'))) {
    ff(p, ['-f', 'lavfi', '-i', 'testsrc=size=640x360:rate=25:duration=40', '-f', 'lavfi', '-i', 'sine=duration=40', ...enc, '-shortest', '-f', 'hls', '-hls_time', '2', '-hls_playlist_type', 'vod', '-hls_segment_filename', 'l%03d.ts', 'all.m3u8'])
  }
}

// ── server ─────────────────────────────────────────────────────────────────
let port = 0
const liveStart = { at: 0 }
function liveWindow() {
  const segs = fs.readFileSync(path.join(fx, 'hls-live', 'all.m3u8'), 'utf8').split('\n').filter((l) => l.endsWith('.ts'))
  const elapsed = (Date.now() - liveStart.at) / 1000
  const avail = Math.min(segs.length, 3 + Math.floor(elapsed / 2))
  const ended = elapsed >= 30
  const first = Math.max(0, avail - 6)
  let b = `#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:${first}\n`
  for (let i = first; i < (ended ? Math.min(segs.length, 15) : avail); i++) b += `#EXTINF:2.0,\n${segs[i]}\n`
  return ended ? b + '#EXT-X-ENDLIST\n' : b
}
const server = http.createServer((req, res) => {
  const u = new URL(req.url, 'http://x')
  if (u.pathname === '/hls-live/live.m3u8') {
    if (!liveStart.at) liveStart.at = Date.now()
    res.writeHead(200, { 'content-type': 'application/vnd.apple.mpegurl', 'cache-control': 'no-store' })
    return res.end(liveWindow())
  }
  const f = path.join(fx, ...u.pathname.split('/').filter((s) => s && s !== '..'))
  if (!f.startsWith(fx) || !fs.existsSync(f) || fs.statSync(f).isDirectory()) {
    res.writeHead(404)
    return res.end()
  }
  const ct = f.endsWith('.m3u8') ? 'application/vnd.apple.mpegurl' : f.endsWith('.mpd') ? 'application/dash+xml' : f.endsWith('.vtt') ? 'text/vtt' : f.endsWith('.ts') ? 'video/mp2t' : 'application/octet-stream'
  const body = fs.readFileSync(f)
  const range = /bytes=(\d+)-(\d*)/.exec(req.headers.range || '')
  if (range) {
    const s = Number(range[1])
    const e = range[2] ? Number(range[2]) : body.length - 1
    res.writeHead(206, { 'content-type': ct, 'content-range': `bytes ${s}-${e}/${body.length}`, 'content-length': e - s + 1 })
    return res.end(body.subarray(s, e + 1))
  }
  res.writeHead(200, { 'content-type': ct, 'content-length': body.length })
  res.end(body)
})

function probe(file) {
  const r = spawnSync(FP, ['-v', 'error', '-show_entries', 'format=duration:stream=codec_type,codec_name,height:stream_tags=language', '-of', 'json', file], { encoding: 'utf8', windowsHide: true })
  try {
    return JSON.parse(r.stdout)
  } catch (_) {
    return null
  }
}
function decodes(file) {
  const r = spawnSync(FF, ['-nostdin', '-hide_banner', '-v', 'error', '-i', file, '-map', '0', '-f', 'null', '-'], { encoding: 'utf8', timeout: 10 * 60_000, windowsHide: true })
  return r.status === 0 && !(r.stderr || '').trim()
}
function newest(dir, exts = /\.(mp4|mkv|ts|m4a|webm|mka)$/i) {
  const files = []
  const walk = (d) => {
    for (const e of fs.readdirSync(d, { withFileTypes: true })) {
      const p = path.join(d, e.name)
      if (e.isDirectory()) walk(p)
      else if (exts.test(e.name)) files.push(p)
    }
  }
  if (fs.existsSync(dir)) walk(dir)
  return files.sort((a, b) => fs.statSync(b).size - fs.statSync(a).size)[0] || null
}
function run(exe, a, cwd, ms) {
  return new Promise((resolve) => {
    const t0 = Date.now()
    const c = spawn(exe, a, { cwd, windowsHide: true })
    let log = ''
    c.stdout.on('data', (d) => (log += d))
    c.stderr.on('data', (d) => (log += d))
    const timer = setTimeout(() => spawnSync('taskkill', ['/PID', String(c.pid), '/T', '/F']), ms)
    c.on('close', (code) => {
      clearTimeout(timer)
      resolve({ code, secs: (Date.now() - t0) / 1000, log: log.slice(-4000) })
    })
  })
}

const CASES = [
  { id: 'hls-multi', url: '/hls-multi/master.m3u8', secs: 20, video: true, audios: 2, subs: 1 },
  { id: 'hls-aes', url: '/hls-aes/index.m3u8', secs: 16, video: true, audios: 1 },
  { id: 'hls-disc', url: '/hls-disc/index.m3u8', secs: 16, video: true, audios: 1 },
  { id: 'dash-sep', url: '/dash-sep/manifest.mpd', secs: 20, video: true, audios: 2 },
  { id: 'dash-multi', url: '/dash-multi/manifest.mpd', secs: 16, video: true, audios: 1 },
  { id: 'hls-live', url: '/hls-live/live.m3u8', secs: 30, video: true, audios: 1, live: true }
]

const ENGINES = []
if (opt('--nm3u8')) ENGINES.push({ id: 'N_m3u8DL-RE', exe: opt('--nm3u8'), args: (url, dir) => [url, '--save-dir', dir, '--tmp-dir', path.join(dir, 'tmp'), '--auto-select', '--ffmpeg-binary-path', FF, '--no-log', '--binary-merge', '--mux-after-done', 'format=mkv', '--live-real-time-merge', '--live-record-limit', '00:00:40'] })
if (opt('--streamlink')) ENGINES.push({ id: 'Streamlink', exe: opt('--streamlink'), args: (url, dir) => ['--ffmpeg-ffmpeg', FF, '-o', path.join(dir, 'out.ts'), url, 'best'] })
if (opt('--voltget')) ENGINES.push({ id: 'VoltGet', exe: opt('--voltget'), args: (url, dir) => [url, dir] })

make()
await new Promise((r) => server.listen(0, '127.0.0.1', r))
port = server.address().port
const aes = path.join(fx, 'hls-aes', 'index.m3u8')
fs.writeFileSync(aes, fs.readFileSync(aes, 'utf8').replace(/http:\/\/127\.0\.0\.1:(PORT|\d+)\//, `http://127.0.0.1:${port}/`))

const results = []
for (const e of ENGINES) {
  for (const c of CASES) {
    if (Date.now() - started > CAP) {
      results.push({ engine: e.id, case: c.id, status: 'NOT-RUN', why: 'cap reached' })
      continue
    }
    liveStart.at = 0
    const dir = path.join(out, 'runs', e.id, c.id)
    fs.rmSync(dir, { recursive: true, force: true })
    fs.mkdirSync(dir, { recursive: true })
    const r = await run(e.exe, e.args(`http://127.0.0.1:${port}${c.url}`, dir), dir, 6 * 60_000)
    const file = newest(dir)
    const p = file ? probe(file) : null
    const streams = p ? p.streams : []
    const duration = p && p.format ? Number(p.format.duration) : null
    const row = {
      engine: e.id,
      case: c.id,
      exit: r.code,
      secs: +r.secs.toFixed(2),
      file: file ? path.relative(out, file) : null,
      bytes: file ? fs.statSync(file).size : 0,
      video: streams.filter((s) => s.codec_type === 'video').map((s) => `${s.codec_name} ${s.height}p`),
      audio: streams.filter((s) => s.codec_type === 'audio').map((s) => `${s.codec_name}${s.tags && s.tags.language ? ' ' + s.tags.language : ''}`),
      subtitles: streams.filter((s) => s.codec_type === 'subtitle').length,
      duration_error: duration !== null ? +(duration - c.secs).toFixed(2) : null,
      decodes: file ? decodes(file) : false
    }
    row.status = file && row.decodes && row.video.length && row.audio.length && (c.live || Math.abs(row.duration_error) < 1.5) ? 'PASS' : 'FAIL'
    if (row.status !== 'PASS') row.log_tail = r.log.split('\n').slice(-6).join(' | ')
    results.push(row)
    console.log(`${e.id} ${c.id}: ${row.status} ${row.secs}s v=${row.video} a=${row.audio} subs=${row.subtitles} dur_err=${row.duration_error}`)
  }
}
server.close()
fs.writeFileSync(path.join(out, 'bench-streams.json'), JSON.stringify({ started: new Date(started).toISOString(), finished: new Date().toISOString(), results }, null, 2))
const md = ['| Engine | Case | Status | Time s | Video | Audio | Subs | Duration error s | Decodes |', '|---|---|---|---|---|---|---|---|---|']
for (const r of results) md.push(`| ${r.engine} | ${r.case} | ${r.status} | ${r.secs ?? ''} | ${(r.video || []).join(', ')} | ${(r.audio || []).join(', ')} | ${r.subtitles ?? ''} | ${r.duration_error ?? ''} | ${r.decodes ?? ''} |`)
fs.writeFileSync(path.join(out, 'bench-streams.md'), md.join('\n') + '\n')
console.log(md.join('\n'))
