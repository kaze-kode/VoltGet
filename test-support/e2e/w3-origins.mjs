// SPDX-License-Identifier: AGPL-3.0-only
// W3 test origins for the four real-browser scenarios the W3 rows still need (W3-ROW-CHECKLIST.md):
// download_all_links_200 (ENG-085), torrent_link_opens_add_torrent (ENG-087), recapture_x5 (ENG-045) and
// partitioned_cookie_handoff (ENG-040). They serve the browser and VoltGet alike and record what they served, so a
// verdict on VoltGet's side never depends on asking the app (ENG-081 R2: the app under test is the W3-QA release
// build, checked through its own state and these logs).
//
//   const o = await startW3Origins({ ip, https: { cert, key } })   // https optional: CHIPS only
//
// File names use the .vgtest extension (no other download manager claims it; see e2e_app.rs).
import { createHash } from 'node:crypto'
import http from 'node:http'
import https from 'node:https'

const pseudoRandom = (n, seed) => {
  const b = Buffer.alloc(n)
  let x = seed >>> 0 || 1
  for (let i = 0; i < n; i++) {
    x ^= x << 13; x ^= x >>> 17; x ^= x << 5
    b[i] = x & 0xff
  }
  return b
}
const sha256 = (b) => createHash('sha256').update(b).digest('hex')
const escapeHtml = (v) => String(v).replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' })[c])
const cookieOf = (req, name) => (req.headers.cookie || '').split(/;\s*/).map((c) => c.split('=')).find(([k]) => k === name)?.[1]

/** Minimal bencoding (byte strings, integers, lists, dictionaries with sorted keys). */
function bencode(v) {
  if (Buffer.isBuffer(v)) return Buffer.concat([Buffer.from(`${v.length}:`), v])
  if (typeof v === 'string') return bencode(Buffer.from(v))
  if (Number.isInteger(v)) return Buffer.from(`i${v}e`)
  if (Array.isArray(v)) return Buffer.concat([Buffer.from('l'), ...v.map(bencode), Buffer.from('e')])
  const keys = Object.keys(v).sort()
  return Buffer.concat([Buffer.from('d'), ...keys.flatMap((k) => [bencode(k), bencode(v[k])]), Buffer.from('e')])
}

/** A single-file torrent for `payload` (no tracker: VoltGet only has to open it in Add Torrent). */
function torrentFor(name, payload, pieceLength = 256 * 1024) {
  const pieces = []
  for (let o = 0; o < payload.length; o += pieceLength) pieces.push(createHash('sha1').update(payload.subarray(o, o + pieceLength)).digest())
  const info = { length: payload.length, name, 'piece length': pieceLength, pieces: Buffer.concat(pieces) }
  return { file: bencode({ info, 'created by': 'VoltGet W3 e2e' }), infoHash: createHash('sha1').update(bencode(info)).digest('hex') }
}

/**
 * Serve `body` (Range-aware), `throttleBps` bytes per second in 64 KiB writes, and record what was actually written
 * per request: { gen, start, end (inclusive, of what was written), bytes, complete }.
 */
function serveBody(req, res, body, { type = 'application/octet-stream', name, throttleBps = 0, log, gen = 0 }) {
  const m = /bytes=(\d+)-(\d*)/.exec(req.headers.range || '')
  const start = m ? Number(m[1]) : 0
  const end = m && m[2] ? Math.min(Number(m[2]), body.length - 1) : body.length - 1
  if (start > end) {
    res.writeHead(416, { 'content-range': `bytes */${body.length}` })
    return res.end()
  }
  // A stable validator: the same bytes have the same ETag under every link (what lets VoltGet prove a refreshed
  // link is the same file, ENG-045), and a fixed date.
  const headers = { 'content-type': type, 'content-length': end - start + 1, 'accept-ranges': 'bytes', etag: `"${sha256(body).slice(0, 32)}"`, 'last-modified': 'Wed, 21 Oct 2026 12:00:00 GMT' }
  if (name) headers['content-disposition'] = `attachment; filename="${name}"`
  if (m) headers['content-range'] = `bytes ${start}-${end}/${body.length}`
  res.writeHead(m ? 206 : 200, headers)
  if (req.method === 'HEAD') return res.end()
  const entry = { gen, start, end: start - 1, bytes: 0, complete: false }
  log?.push(entry)
  let at = start
  const chunk = 64 * 1024
  const next = () => {
    if (res.destroyed) return
    if (at > end) {
      entry.complete = true
      return res.end()
    }
    const piece = body.subarray(at, Math.min(at + chunk, end + 1))
    res.write(piece, () => {
      entry.bytes += piece.length
      entry.end = at + piece.length - 1
      at += piece.length
      if (throttleBps > 0) setTimeout(next, Math.round((piece.length / throttleBps) * 1000))
      else next()
    })
  }
  next()
}

/**
 * The origins e2e_app served (crates/voltget-browser-bridge/examples/e2e_app.rs), now from here for the W3-QA runs:
 * one origin (port) each, the file at /file, the same sizes, throttles, names and cookie rules as voltget-testserver's
 * Behaviour (require_cookie: the Cookie header must EQUAL it; forbid_cookie_containing: 403 if it contains it).
 * Returns the `ready` shape e2e-browser.mjs reads, plus each origin's served log.
 */
export async function startE2eOrigins({ ip }) {
  const origin = async ({ body, name, bps, requireCookie = null, forbidCookie = null }) => {
    const log = []
    const refused = []
    const s = http.createServer((req, res) => {
      const u = new URL(req.url, 'http://x')
      if (u.pathname !== '/file') {
        res.writeHead(404)
        return res.end()
      }
      const cookie = req.headers.cookie || ''
      if ((requireCookie !== null && cookie !== requireCookie) || (forbidCookie !== null && cookie.includes(forbidCookie))) {
        refused.push({ cookie: cookie || null, method: req.method, query: u.search })
        res.writeHead(403, { 'content-type': 'text/html' })
        return res.end(requireCookie !== null ? '<html>login required</html>' : '<html>cookie leaked</html>')
      }
      return serveBody(req, res, body, { name, throttleBps: bps, log })
    })
    await new Promise((r) => s.listen(0, ip, r))
    return { url: `http://${ip}:${s.address().port}/file`, sha256: sha256(body), size: body.length, log, refused, close: () => s.close() }
  }
  const file = await origin({ body: pseudoRandom(4 * 1024 * 1024, 11), name: 'voltget-e2e.vgtest', bps: 1_500_000 })
  const cookie = await origin({ body: pseudoRandom(2 * 1024 * 1024, 12), name: 'voltget-cookie.vgtest', bps: 1_000_000, requireCookie: 'vgsession=e2e-cookie-value' })
  const priv = await origin({ body: pseudoRandom(2 * 1024 * 1024, 13), name: 'voltget-private.vgtest', bps: 1_000_000, requireCookie: 'vgprivate=only-in-private' })
  const slowA = await origin({ body: pseudoRandom(3 * 1024 * 1024, 14), name: 'voltget-slow-a.vgtest', bps: 150_000 })
  const slowB = await origin({ body: pseudoRandom(3 * 1024 * 1024, 15), name: 'voltget-slow-b.vgtest', bps: 150_000 })
  const isolated = await origin({ body: pseudoRandom(1024 * 1024, 16), name: 'voltget-isolated.vgtest', bps: 500_000, forbidCookie: 'vgsession=' })
  const all = { file, cookie, priv, slowA, slowB, isolated }
  return {
    ready: {
      event: 'ready',
      ip,
      file_url: file.url,
      file_sha256: file.sha256,
      cookie_url: cookie.url,
      cookie_sha256: cookie.sha256,
      cookie_host: ip,
      private_url: priv.url,
      slow_a_url: slowA.url,
      slow_b_url: slowB.url,
      isolated_url: isolated.url,
      isolated_sha256: isolated.sha256
    },
    origins: all,
    close() {
      for (const o of Object.values(all)) o.close()
    }
  }
}

export async function startW3Origins({ ip, https: tls = null, x5Size = 24 * 1024 * 1024, x5Bps = 1_500_000 }) {
  // download_all_links_200: 200 links, each to a small file; every request to one is counted (none may happen until
  // the review is confirmed, and then only for the confirmed links).
  const linkBodies = Array.from({ length: 200 }, (_, i) => pseudoRandom(16 * 1024, 1000 + i))
  const linkRequests = Array(200).fill(0)
  // torrent_link_opens_add_torrent
  const torrentPayload = pseudoRandom(1024 * 1024, 77)
  const torrent = torrentFor('voltget-w3-e2e.vgtest', torrentPayload)
  let torrentServed = 0
  // recapture_x5: a cookie-gated, signed link. expireX5() makes the current cookie and signature stale (403); the
  // page then links a new signature. Every range served is logged with the generation it was served under.
  const x5Body = pseudoRandom(x5Size, 4242)
  const x5Log = []
  let x5Gen = 1
  const x5Token = (g) => `x5-${g}-${sha256(Buffer.from(`w3-${g}`)).slice(0, 12)}`
  const x5Refused = []

  const server = http.createServer((req, res) => {
    const u = new URL(req.url, 'http://x')
    if (u.pathname === '/links200') {
      res.writeHead(200, { 'content-type': 'text/html' })
      const links = linkBodies.map((_, i) => `<li><a href="/files/link-${String(i).padStart(3, '0')}.vgtest">link ${i}</a></li>`).join('')
      return res.end(`<!doctype html><title>200 links</title><body><ol id="links">${links}</ol></body>`)
    }
    const lm = /^\/files\/link-(\d{3})\.vgtest$/.exec(u.pathname)
    if (lm && Number(lm[1]) < 200) {
      const i = Number(lm[1])
      linkRequests[i]++
      return serveBody(req, res, linkBodies[i], { name: `link-${lm[1]}.vgtest` })
    }
    if (u.pathname === '/torrent-page') {
      res.writeHead(200, { 'content-type': 'text/html' })
      return res.end(`<!doctype html><title>torrent</title><body style="margin:40px"><a id="torrent" href="/t/voltget-w3-e2e.torrent" style="font-size:24px">torrent</a></body>`)
    }
    if (u.pathname === '/t/voltget-w3-e2e.torrent') {
      torrentServed++
      res.writeHead(200, { 'content-type': 'application/x-bittorrent', 'content-length': torrent.file.length, 'content-disposition': 'attachment; filename="voltget-w3-e2e.torrent"' })
      return res.end(torrent.file)
    }
    if (u.pathname === '/x5/page') {
      // Visiting the page signs the visitor in for the current generation and links the current signature.
      res.writeHead(200, { 'content-type': 'text/html', 'set-cookie': `vgx5=${x5Token(x5Gen)}; Path=/x5; HttpOnly; SameSite=Lax` })
      return res.end(`<!doctype html><title>x5</title><body style="margin:40px"><a id="file" href="/x5/file.vgtest?sig=${x5Gen}" style="font-size:24px">file (generation ${x5Gen})</a></body>`)
    }
    if (u.pathname === '/x5/file.vgtest') {
      const sig = Number(u.searchParams.get('sig'))
      const ok = sig === x5Gen && cookieOf(req, 'vgx5') === x5Token(x5Gen)
      if (!ok) {
        x5Refused.push({ sig, gen: x5Gen, cookie: cookieOf(req, 'vgx5') || null, range: req.headers.range || null })
        res.writeHead(403, { 'content-type': 'text/plain' })
        return res.end('link expired')
      }
      return serveBody(req, res, x5Body, { name: 'voltget-x5.vgtest', throttleBps: x5Bps, log: x5Log, gen: x5Gen })
    }
    res.writeHead(404)
    res.end()
  })
  await new Promise((r) => server.listen(0, ip, r))
  const base = `http://${ip}:${server.address().port}`

  // partitioned_cookie_handoff (ENG-040): only with a certificate (a Partitioned cookie must be Secure). The frame
  // site sets the CHIPS cookie inside a cross-site top-level page; the gated file needs it. The certificate and its
  // trust are the D16 session's (W3-QA-DESIGN.md Q2); none is created or installed here.
  let chips = null
  if (tls) {
    const chipsBody = pseudoRandom(2 * 1024 * 1024, 9090)
    const chipsLog = []
    const chipsRefused = []
    const frame = https.createServer(tls, (req, res) => {
      const u = new URL(req.url, 'https://x')
      if (u.pathname === '/chips/frame') {
        res.writeHead(200, { 'content-type': 'text/html', 'set-cookie': 'vgchips=w3-partitioned; Path=/chips; Secure; HttpOnly; SameSite=None; Partitioned' })
        return res.end(`<!doctype html><title>frame</title><body><a id="file" href="/chips/file.vgtest" target="_top" style="font-size:24px">gated file</a></body>`)
      }
      if (u.pathname === '/chips/file.vgtest') {
        if (cookieOf(req, 'vgchips') !== 'w3-partitioned') {
          chipsRefused.push({ cookie: req.headers.cookie || null, referer: req.headers.referer || null })
          res.writeHead(403)
          return res.end('no partitioned cookie')
        }
        return serveBody(req, res, chipsBody, { name: 'voltget-chips.vgtest', throttleBps: 1_000_000, log: chipsLog })
      }
      res.writeHead(404)
      res.end()
    })
    await new Promise((r) => frame.listen(0, ip, r))
    const frameBase = `https://${ip}:${frame.address().port}`
    // The top-level site: loopback, another site than the frame's LAN address.
    const top = https.createServer(tls, (_req, res) => {
      res.writeHead(200, { 'content-type': 'text/html' })
      res.end(`<!doctype html><title>top</title><body><iframe id="f" src="${escapeHtml(frameBase)}/chips/frame" width="640" height="200"></iframe></body>`)
    })
    await new Promise((r) => top.listen(0, '127.0.0.1', r))
    chips = {
      topUrl: `https://127.0.0.1:${top.address().port}/`,
      frameBase,
      fileUrl: `${frameBase}/chips/file.vgtest`,
      sha256: sha256(chipsBody),
      size: chipsBody.length,
      log: chipsLog,
      refused: chipsRefused,
      close() {
        frame.close()
        top.close()
      }
    }
  }

  return {
    base,
    links200: {
      pageUrl: `${base}/links200`,
      urls: linkBodies.map((_, i) => `${base}/files/link-${String(i).padStart(3, '0')}.vgtest`),
      sha256: linkBodies.map(sha256),
      requests: () => [...linkRequests]
    },
    torrent: { pageUrl: `${base}/torrent-page`, url: `${base}/t/voltget-w3-e2e.torrent`, infoHash: torrent.infoHash, name: 'voltget-w3-e2e.vgtest', served: () => torrentServed },
    x5: {
      pageUrl: `${base}/x5/page`,
      sha256: sha256(x5Body),
      size: x5Body.length,
      generation: () => x5Gen,
      /** The old cookie and signature stop working: the recorded link "expires". */
      expire() {
        x5Gen++
        return x5Gen
      },
      log: x5Log,
      refused: x5Refused,
      /** Bytes written under generation `g`, and whether any byte range was written twice across generations. */
      servedUnder: (g) => x5Log.filter((e) => e.gen === g).reduce((n, e) => n + e.bytes, 0),
      overlapAcross: () => {
        const spans = x5Log.filter((e) => e.bytes > 0).map((e) => [e.start, e.end, e.gen]).sort((a, b) => a[0] - b[0])
        for (let i = 1; i < spans.length; i++) if (spans[i][0] <= spans[i - 1][1] && spans[i][2] !== spans[i - 1][2]) return true
        return false
      }
    },
    chips,
    close() {
      server.close()
      chips?.close()
    }
  }
}
