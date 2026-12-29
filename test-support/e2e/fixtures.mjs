// SPDX-License-Identifier: AGPL-3.0-only
// Fixtures shared by the Chromium (CDP) and Firefox (BiDi) real-browser tests:
// the stand-in VoltGet, the pages media detection and the grabber load, a
// cross-site "hop" page, and the scenario runner. Both drivers run the same
// servers, so a difference in results is a difference in the browser.
import { spawn, execFileSync } from 'node:child_process'
import { createCipheriv, createHash } from 'node:crypto'
import fs from 'node:fs'
import http from 'node:http'
import path from 'node:path'
import readline from 'node:readline'
import { fileURLToPath } from 'node:url'

const here = path.dirname(fileURLToPath(import.meta.url))
export const REPO = path.resolve(here, '..', '..')
export const EXTENSION = path.join(REPO, 'extensions', 'browser')
export const HOST = path.join(REPO, 'target', 'debug', 'voltget-nm-host.exe')
export const APP = path.join(REPO, 'target', 'debug', 'examples', 'e2e_app.exe')

export const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

export function sha256File(p) {
  return createHash('sha256').update(fs.readFileSync(p)).digest('hex')
}

/**
 * The native host a run may register, and only inside the owner-approved D16
 * session (2026-10-22: backup -> test -> restore -> verify; ENG-081 R2: real
 * browsers only against the W3-QA release build). Registering writes the
 * user's HKCU native-messaging keys and manifests, so without all of these it
 * refuses and writes nothing:
 *   VOLTGET_D16_MARKER   the marker s3-nm-guard.ps1 -Mode backup wrote ("backup ok"), under 12 h old
 *   VOLTGET_D16_BACKUP   that backup's folder (holds snapshot.txt)
 *   VOLTGET_W3QA_HOST    the W3-QA build's voltget-nm-host.exe (absolute)
 *   VOLTGET_W3QA_HOST_SHA256  its expected SHA-256
 * The debug host in target/debug is never registered (R2, R3).
 */
/** The D16 session itself (marker + backup), without a host: for runs that register nothing (S-9 dev half). */
export function d16Session() {
  const why = d16SessionProblems()
  if (why.length) throw new Error(`refusing outside the D16 session: ${why.join('; ')}`)
}

function d16SessionProblems() {
  const env = process.env
  const why = []
  const marker = env.VOLTGET_D16_MARKER
  const backup = env.VOLTGET_D16_BACKUP
  if (!marker || !fs.existsSync(marker)) why.push('VOLTGET_D16_MARKER missing or not found')
  else {
    const text = fs.readFileSync(marker, 'utf8').replace(/^﻿/, '').trim()
    if (text !== 'backup ok') why.push(`D16 marker says "${text}", not "backup ok"`)
    if (Date.now() - fs.statSync(marker).mtimeMs > 12 * 3600 * 1000) why.push('D16 marker older than 12 h')
  }
  if (!backup || !fs.existsSync(path.join(backup, 'snapshot.txt'))) why.push('VOLTGET_D16_BACKUP missing or holds no snapshot.txt')
  return why
}

export function d16Host() {
  const env = process.env
  const why = d16SessionProblems()
  const host = env.VOLTGET_W3QA_HOST
  if (!host || !path.isAbsolute(host) || !fs.existsSync(host)) why.push('VOLTGET_W3QA_HOST missing, relative or not found')
  else if (path.resolve(host) === path.resolve(HOST)) why.push('VOLTGET_W3QA_HOST is the debug host (retired for real browsers)')
  else if (!env.VOLTGET_W3QA_HOST_SHA256 || sha256File(host) !== env.VOLTGET_W3QA_HOST_SHA256.toLowerCase()) why.push('the W3-QA host does not have VOLTGET_W3QA_HOST_SHA256')
  if (why.length) throw new Error(`refusing to register the native host outside the D16 session: ${why.join('; ')}`)
  return host
}

/**
 * Register the native host for a run, and remove the registration however the
 * run ends (pass, fail, crash or Ctrl+C). A test must not leave VoltGet set up
 * in the user's browsers; the D16 restore + verify puts back what was there.
 */
export function registerHost(which) {
  const host = d16Host()
  execFileSync(host, ['--register', which], { stdio: 'inherit' })
  const unregister = () => {
    try {
      execFileSync(host, ['--unregister', which], { stdio: 'ignore' })
    } catch {}
  }
  process.once('exit', unregister)
  for (const sig of ['SIGINT', 'SIGTERM']) process.once(sig, () => process.exit(130))
}

/** Remove a work directory; a browser child still releasing files must not crash the run. */
export function removeWorkDir(dir, log) {
  try {
    fs.rmSync(dir, { recursive: true, force: true, maxRetries: 20, retryDelay: 250 })
  } catch (e) {
    log(`could not remove ${dir}: ${e.code || e.message}`)
  }
}

// ── the stand-in VoltGet ────────────────────────────────────────────────────
// RETIRED for real-browser runs (owner, ENG-081 R2, 2026-10-22): real browsers
// are driven only against the W3-QA release build of the real app, checked
// through the app's own state. The e2e_app example (a debug Core + bridge that
// auto-approves pairing) stays in the tree, unused by these drivers, until it
// is removed on purpose; nothing else starts it (README.md here).
export function startApp(workDir) {
  throw new Error(`the e2e_app stand-in is retired for real-browser runs (ENG-081 R2: W3-QA release build only); not started for ${workDir}`)
  // eslint-disable-next-line no-unreachable
  const proc = spawn(APP, ['--dir', workDir, '--expected-host', HOST], { stdio: ['pipe', 'pipe', 'inherit'] })
  const events = []
  const waiters = new Set()
  readline.createInterface({ input: proc.stdout }).on('line', (line) => {
    let ev
    try {
      ev = JSON.parse(line)
    } catch {
      return
    }
    events.push(ev)
    for (const w of waiters) w()
  })
  return {
    proc,
    events,
    async waitEvent(pred, timeoutMs = 30000, what = 'app event') {
      const until = Date.now() + timeoutMs
      for (;;) {
        const hit = events.find(pred)
        if (hit) return hit
        if (Date.now() > until) throw new Error(`timed out waiting for ${what}`)
        await new Promise((r) => {
          const done = () => {
            waiters.delete(done)
            r()
          }
          waiters.add(done)
          setTimeout(done, 250)
        })
      }
    },
    /** Send one JSON command line to the stand-in app. */
    command(cmd) {
      proc.stdin.write(JSON.stringify(cmd) + '\n')
    },
    stop() {
      try {
        proc.stdin.end()
      } catch {}
      setTimeout(() => proc.kill(), 3000)
    }
  }
}

// ── pages ───────────────────────────────────────────────────────────────────
const escapeHtml = (v) => String(v).replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[c])

/**
 * A real two-variant HLS stream: 720p and 360p renditions with different
 * MPEG-TS segments, the middle segment of each AES-128 encrypted. Returns the
 * routes and the SHA-256 VoltGet's output must have for each quality.
 */
function hlsFixture() {
  const packets = (tag, n) => {
    const b = Buffer.alloc(188 * n)
    for (let p = 0; p < n; p++) {
      b[p * 188] = 0x47
      for (let i = 1; i < 188; i++) b[p * 188 + i] = (tag * 31 + p * 7 + i) & 0xff
    }
    return b
  }
  const lines = (...l) => Buffer.from(l.join('\n') + '\n')
  const key = Buffer.from('voltget-e2e-key!')
  const iv = Buffer.alloc(16, 9)
  const routes = new Map()
  const expected = {}
  routes.set('/s/master.m3u8', ['application/vnd.apple.mpegurl', lines(
    '#EXTM3U',
    '#EXT-X-STREAM-INF:BANDWIDTH=2400000,RESOLUTION=1280x720,CODECS="avc1.4d401f,mp4a.40.2"',
    '720/index.m3u8',
    '#EXT-X-STREAM-INF:BANDWIDTH=700000,RESOLUTION=640x360,CODECS="avc1.4d401e,mp4a.40.2"',
    '360/index.m3u8'
  )])
  routes.set('/s/key.bin', ['application/octet-stream', key])
  for (const [height, base] of [[720, 100], [360, 50]]) {
    const segs = [packets(base + 1, 300), packets(base + 2, 300), packets(base + 3, 150)]
    const cipher = createCipheriv('aes-128-cbc', key, iv)
    const encrypted = Buffer.concat([cipher.update(segs[1]), cipher.final()])
    routes.set(`/s/${height}/a.ts`, ['video/mp2t', segs[0]])
    routes.set(`/s/${height}/b.ts`, ['video/mp2t', encrypted])
    routes.set(`/s/${height}/c.ts`, ['video/mp2t', segs[2]])
    routes.set(`/s/${height}/index.m3u8`, ['application/vnd.apple.mpegurl', lines(
      '#EXTM3U',
      '#EXT-X-VERSION:3',
      '#EXT-X-TARGETDURATION:4',
      '#EXT-X-MEDIA-SEQUENCE:0',
      '#EXTINF:4.0,',
      'a.ts',
      `#EXT-X-KEY:METHOD=AES-128,URI="/s/key.bin",IV=0x${iv.toString('hex')}`,
      '#EXTINF:4.0,',
      'b.ts',
      '#EXT-X-KEY:METHOD=NONE',
      '#EXTINF:2.0,',
      'c.ts',
      '#EXT-X-ENDLIST'
    )])
    expected[height] = createHash('sha256').update(Buffer.concat(segs)).digest('hex')
  }
  return { routes, expected }
}

/**
 * The media page server (on the LAN address, like the app's origins) and the
 * hop server (on loopback — another site). Returns their URLs and the list of
 * test origins.
 */
export async function startPages(ready) {
  const clip = Buffer.alloc(256 * 1024)
  const hls = hlsFixture()
  const mediaServer = http.createServer((req, res) => {
    const u = new URL(req.url, 'http://x')
    if (u.pathname === '/media-page') {
      res.writeHead(200, { 'content-type': 'text/html' })
      return res.end(`<!doctype html><title>media</title><video src="/m/clip.vgvideo" width="640" height="360" muted preload="auto"></video>
<script>fetch('/m/master.m3u8'); fetch('/m/manifest.mpd'); fetch('/m/seg-001.ts')</script>`)
    }
    if (hls.routes.has(u.pathname)) {
      const [type, body] = hls.routes.get(u.pathname)
      res.writeHead(200, { 'content-type': type, 'content-length': body.length })
      return res.end(body)
    }
    if (u.pathname === '/stream-page') {
      res.writeHead(200, { 'content-type': 'text/html' })
      return res.end(`<!doctype html><title>stream</title><body style="margin:40px"><video width="640" height="360" muted></video>
<script>fetch('/s/master.m3u8')</script></body>`)
    }
    if (u.pathname === '/links-page') {
      // Two big links, for the Alt+click shortcuts: `a` and `b` are their addresses.
      res.writeHead(200, { 'content-type': 'text/html' })
      const link = (id, href) => `<p><a id="${id}" href="${escapeHtml(href)}" style="display:inline-block;padding:20px;font-size:24px">${id}</a></p>`
      return res.end(`<!doctype html><title>links</title><body style="margin:40px">${link('force', u.searchParams.get('a') || '')}${link('bypass', u.searchParams.get('b') || '')}</body>`)
    }
    if (u.pathname === '/grabber-page') {
      res.writeHead(200, { 'content-type': 'text/html' })
      return res.end(`<!doctype html><title>grabber</title><body style="margin:40px"><video src="${escapeHtml(u.searchParams.get('src') || '')}" width="640" height="360" muted></video></body>`)
    }
    if (u.pathname === '/m/clip.vgvideo') {
      const m = /bytes=(\d+)-(\d*)/.exec(req.headers.range || '')
      if (m) {
        const start = Number(m[1])
        const end = m[2] ? Number(m[2]) : clip.length - 1
        res.writeHead(206, { 'content-type': 'video/mp4', 'content-range': `bytes ${start}-${end}/${clip.length}`, 'content-length': end - start + 1, 'accept-ranges': 'bytes' })
        return res.end(clip.subarray(start, end + 1))
      }
      res.writeHead(200, { 'content-type': 'video/mp4', 'content-length': clip.length })
      return res.end(clip)
    }
    if (u.pathname === '/m/master.m3u8') {
      res.writeHead(200, { 'content-type': 'application/vnd.apple.mpegurl' })
      return res.end(['#EXTM3U', '#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=1280x720', 'v720.m3u8', ''].join('\n'))
    }
    if (u.pathname === '/m/manifest.mpd') {
      res.writeHead(200, { 'content-type': 'application/dash+xml' })
      return res.end('<?xml version="1.0"?><MPD xmlns="urn:mpeg:dash:schema:mpd:2011"></MPD>')
    }
    if (u.pathname === '/m/seg-001.ts') {
      res.writeHead(200, { 'content-type': 'video/mp2t', 'content-length': 188 * 1000 })
      return res.end(Buffer.alloc(188 * 1000))
    }
    res.writeHead(404)
    res.end()
  })
  await new Promise((r) => mediaServer.listen(0, ready.ip, r))
  const mediaPort = mediaServer.address().port

  // A page on another site (loopback vs the LAN address) that sends the tab to
  // `to`: a cross-site, top-level navigation, as when a page links elsewhere.
  const localFile = Buffer.alloc(512 * 1024, 7)
  const hopServer = http.createServer((req, res) => {
    const u = new URL(req.url, 'http://x')
    // A download on this computer's loopback address. VoltGet refuses
    // browser handoffs to local addresses, so the browser must keep it.
    if (u.pathname === '/local-file') {
      res.writeHead(200, { 'content-type': 'application/octet-stream', 'content-length': localFile.length, 'content-disposition': 'attachment; filename="voltget-local.vgtest"' })
      return res.end(localFile)
    }
    const to = u.searchParams.get('to') || ''
    res.writeHead(200, { 'content-type': 'text/html' })
    res.end(`<!doctype html><title>hop</title><script>location.href = ${JSON.stringify(to).replace(/</g, '\\u003c')}</script>`)
  })
  await new Promise((r) => hopServer.listen(0, '127.0.0.1', r))

  const mediaBase = `http://${ready.ip}:${mediaPort}`
  const origins = [
    ...new Set([
      mediaBase,
      ...Object.entries(ready)
        .filter(([k, v]) => k.endsWith('_url') && typeof v === 'string')
        .map(([, v]) => new URL(v).origin)
    ])
  ]
  return {
    mediaBase,
    mediaPort,
    origins,
    streamSha256: hls.expected,
    hopUrl: (to) => `http://127.0.0.1:${hopServer.address().port}/?to=${encodeURIComponent(to)}`,
    localFileUrl: () => `http://127.0.0.1:${hopServer.address().port}/local-file`,
    localFileSize: localFile.length,
    close() {
      mediaServer.close()
      hopServer.close()
    }
  }
}

// ── scenarios ───────────────────────────────────────────────────────────────
export function scenarioRunner(log, only) {
  const results = []
  const runner = {
    results,
    /** Automatic retries of harness/driver operations, with why. Reported, never hidden. */
    retries: [],
    current: null,
    noteRetry(what) {
      runner.retries.push({ scenario: runner.current, ...what })
      log(`RETRY in ${runner.current}: ${JSON.stringify(what)}`)
    },
    beforeEach: null,
    /** Optional, after every scenario (W3 fix c): records what it left behind; its errors are logged, never fatal. */
    afterEach: null,
    async run(name, fn) {
      if (only && !only.split(',').includes(name)) return
      runner.current = name
      const started = Date.now()
      if (runner.beforeEach) {
        try {
          await runner.beforeEach()
        } catch (e) {
          // A dirty start (W3 fix c: e.voidEnv) is VOID-ENV: neither a PASS nor a FAIL of the scenario.
          if (e.voidEnv) {
            results.push({ name, ok: false, void: 'env', ms: 0, detail: e.message })
            log(`VOID-ENV ${name} — ${e.message}`)
          } else {
            results.push({ name, ok: false, ms: 0, detail: 'setup: ' + e.message })
            log(`FAIL ${name} — setup: ${e.message}`)
          }
          return
        }
      }
      try {
        const detail = await fn()
        results.push({ name, ok: true, ms: Date.now() - started, detail: detail || '' })
        log(`PASS ${name}${detail ? ' — ' + detail : ''}`)
      } catch (e) {
        results.push({ name, ok: false, ms: Date.now() - started, detail: e.message })
        log(`FAIL ${name} — ${e.message}`)
      }
      if (runner.afterEach) await Promise.resolve(runner.afterEach()).catch((e) => log(`after ${name}: ${e.message}`))
    }
  }
  return runner
}
