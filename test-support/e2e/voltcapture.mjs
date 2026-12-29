// SPDX-License-Identifier: AGPL-3.0-only
// The video button in a real browser, against the real Core.
//
//   node test-support/e2e/voltcapture.mjs --browser <chrome.exe|msedge.exe|firefox.exe> --bin <target/debug> --ffmpeg <ffmpeg.exe>
//        --out <evidence folder> [--extension <folder>] [--headed] [--only <regex>] [--live <address>]
//
// Real: the browser (a throwaway profile), the extension, and VoltGet's Core and bridge (`e2e_app --wire`).
// Not covered: the native host and its pipe. Windows finds the host only through the user's registry and there is one
// browser pipe per user, which an installed VoltGet holds; a test must touch neither (ENG-081). So a copy of the
// extension carries its native port over 127.0.0.1 to this script, which hands each message to the bridge's own
// connection code over e2e_app's stdin. The host has tests of its own (crates/voltget-nm-host).
// Every media file is a test pattern made here; its origin is this computer's LAN address.
import { spawn, execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import fs from 'node:fs'
import http from 'node:http'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { Firefox } from './bidi.mjs'
import { Browser } from './cdp.mjs'

const repo = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..')
const opt = (n, d) => (process.argv.includes('--' + n) ? process.argv[process.argv.indexOf('--' + n) + 1] : d)
const exe = opt('browser'), bin = opt('bin'), ffmpeg = opt('ffmpeg'), out = opt('out'), live = opt('live')
const fx = /firefox/i.test(exe)
const only = new RegExp(opt('only', '.'))
if (!exe || !bin || !ffmpeg || !out) throw new Error('--browser, --bin, --ffmpeg and --out are needed')
const work = fs.mkdtempSync(path.join(os.tmpdir(), 'voltget-vc-'))
fs.mkdirSync(out, { recursive: true })
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
const sha = (p) => createHash('sha256').update(fs.readFileSync(p)).digest('hex')

// ── media ──
const media = path.join(work, 'media')
fs.mkdirSync(media)
const ff = (...a) => execFileSync(ffmpeg, ['-hide_banner', '-loglevel', 'error', '-y', ...a], { cwd: media })
const pic = (w, h, s = 4) => ['-f', 'lavfi', '-i', `testsrc2=size=${w}x${h}:rate=24:duration=${s}`]
const tone = (s = 4) => ['-f', 'lavfi', '-i', `sine=frequency=440:duration=${s}`]
const h264 = (k) => ['-c:v', 'libopenh264', '-b:v', k, '-g', '24', '-pix_fmt', 'yuv420p']
ff(...pic(640, 360), ...tone(), ...h264('600k'), '-c:a', 'aac', '-movflags', '+faststart', 'plain.mp4')
ff(...pic(426, 240), ...tone(), ...h264('300k'), '-c:a', 'aac', '-movflags', '+faststart', 'other.mp4')
ff(...pic(640, 360), ...tone(), '-c:v', 'libvpx', '-b:v', '500k', '-c:a', 'libvorbis', 'plain.webm')
for (const [n, w, h, k] of [['lo', 426, 240, '300k'], ['hi', 854, 480, '900k']]) {
  fs.mkdirSync(path.join(media, n))
  ff(...pic(w, h), ...tone(), ...h264(k), '-c:a', 'aac', '-f', 'hls', '-hls_time', '1', '-hls_playlist_type', 'vod', '-hls_segment_type', 'fmp4', '-hls_fmp4_init_filename', 'init.mp4', '-hls_segment_filename', `${n}/s%d.m4s`, `${n}/index.m3u8`)
}
fs.mkdirSync(path.join(media, 'ts'))
ff(...pic(640, 360), ...tone(), ...h264('600k'), '-c:a', 'aac', '-f', 'hls', '-hls_time', '1', '-hls_playlist_type', 'vod', '-hls_segment_filename', 'ts/s%d.ts', 'ts/index.m3u8')
fs.mkdirSync(path.join(media, 'dash'))
ff(...pic(854, 480, 8), ...pic(426, 240, 8), ...tone(8), '-map', '0:v', '-map', '1:v', '-map', '2:a', ...h264('700k'), '-aspect', '16:9', '-c:a', 'aac', '-use_template', '1', '-use_timeline', '0', '-seg_duration', '1', '-adaptation_sets', 'id=0,streams=v id=1,streams=a', '-f', 'dash', 'dash/index.mpd')
const master = '#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=450000,RESOLUTION=426x240,CODECS="avc1.42c01e,mp4a.40.2"\nlo/index.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=1100000,RESOLUTION=854x480,CODECS="avc1.42c01e,mp4a.40.2"\nhi/index.m3u8\n'
const locked = '#EXTM3U\n#EXT-X-VERSION:6\n#EXT-X-TARGETDURATION:1\n#EXT-X-KEY:METHOD=SAMPLE-AES,URI="skd://k",KEYFORMAT="com.apple.streamingkeydelivery"\n#EXT-X-MAP:URI="/lo/init.mp4"\n#EXTINF:1,\n/lo/s0.m4s\n#EXT-X-ENDLIST\n'

// ── the site ──
const css = '<style>body{margin:0;font:14px sans-serif}video,iframe,x-player{display:block;width:640px;height:360px;margin:20px;border:0;background:#222}</style>'
// A player that keeps its address to itself (Media Source): the manifest, then the first pieces of one quality.
const mse = `<script>
const DASH = ['init-stream0.m4s', ...[1, 2, 3, 4, 5, 6, 7, 8].map((n) => 'chunk-stream0-0000' + n + '.m4s')]
async function play(v, manifest, dir, pieces) {
  const ms = new MediaSource(); v.muted = true; v.src = URL.createObjectURL(ms)
  await new Promise((r) => ms.addEventListener('sourceopen', r, { once: true }))
  await fetch(manifest, { headers: { 'x-player': '1' } }).then((r) => r.text()).catch(() => {})
  const sb = ms.addSourceBuffer(pieces ? 'video/mp4; codecs="avc1.42c01e"' : 'video/mp4; codecs="avc1.42c01e,mp4a.40.2"')
  for (const f of pieces || ['init.mp4', 's0.m4s', 's1.m4s', 's2.m4s', 's3.m4s']) {
    sb.appendBuffer(await fetch(dir + '/' + f).then((r) => r.arrayBuffer()))
    await new Promise((r) => sb.addEventListener('updateend', r, { once: true }))
  }
  ms.endOfStream(); v.loop = true; v.play().catch(() => {})
}
</script>`
const pages = {
  '/direct': '<video src="/plain.mp4" muted loop autoplay></video>',
  '/webm': '<video src="/plain.webm" muted loop autoplay></video>',
  '/hls': `<video id=v></video>${mse}<script>play(v, '/master.m3u8', '/lo')</script>`,
  '/ts': `<video id=v></video>${mse}<script>play(v, '/ts/index.m3u8', '/lo')</script>`,
  '/dash': `<video id=v></video>${mse}<script>play(v, '/dash/index.mpd', '/dash', DASH)</script>`,
  '/typeless': `<video id=v></video>${mse}<script>play(v, '/stream?of=film.m3u8', '/lo')</script>`,
  '/slow': `<video id=v></video>${mse}<script>play(v, '/slow.m3u8', '/lo')</script>`,
  '/locked': `<video id=v></video>${mse}<script>play(v, '/locked.m3u8', '/lo')</script>`,
  '/shadow': '<x-player id=x></x-player><script>const s=x.attachShadow({mode:"open"});setTimeout(()=>{const v=document.createElement("video");v.src="/plain.mp4";v.muted=v.loop=true;v.style="width:640px;height:360px";s.append(v);v.play()},300)</script>',
  '/srcdoc': `<iframe srcdoc='<style>body{margin:0}video{width:640px;height:360px}</style><video src="/plain.mp4" muted loop autoplay></video>'></iframe>`,
  '/frame': '<iframe src="/direct"></iframe>',
  '/spa': '<video id=v src="/plain.mp4" muted loop autoplay></video><script>function next(){history.pushState({},"","/spa/2");v.src="/other.mp4";v.play()}</script>',
  '/two': `<video id=a></video><video id=b></video>${mse}<script>play(a, '/one/master.m3u8', '/lo').then(() => play(b, '/dash/index.mpd', '/dash', DASH))</script>`,
  '/late': '<div id=d></div><script>setTimeout(()=>{d.innerHTML=\'<video src="/plain.mp4" muted loop autoplay></video>\'},800)</script>',
  '/expiring': '<video id=v src="/gone.mp4" muted loop autoplay></video>'
}
const hits = new Map()
let gone = false
const TYPES = { '.mp4': 'video/mp4', '.webm': 'video/webm', '.m3u8': 'application/vnd.apple.mpegurl', '.mpd': 'application/dash+xml', '.m4s': 'video/iso.segment', '.ts': 'video/mp2t' }
const lan = Object.values(os.networkInterfaces()).flat().find((i) => i.family === 'IPv4' && !i.internal && !i.address.startsWith('169.254.') && /^(192\.168|10\.|172\.)/.test(i.address)).address
const site = http.createServer(async (req, res) => {
  const p = new URL(req.url, 'http://x').pathname
  hits.set(p, (hits.get(p) || 0) + 1)
  const page = pages[p] || (p.startsWith('/spa/') && pages['/spa'])
  if (page) return res.writeHead(200, { 'content-type': 'text/html' }).end(`<!doctype html><title>Test video ${p.slice(1)}</title>${css}${page}`)
  const text = (t, type = TYPES['.m3u8']) => res.writeHead(200, { 'content-type': type }).end(t)
  if (p === '/master.m3u8' || p === '/one/master.m3u8') return text(master.replaceAll('lo/', '/lo/').replaceAll('hi/', '/hi/'))
  if (p === '/locked.m3u8') return text(locked)
  // No file name and a type that says nothing: only the address hints at it.
  if (p === '/stream') return text(master.replaceAll('lo/', '/lo/').replaceAll('hi/', '/hi/'), 'application/octet-stream')
  // At once for the page's player, slow for anyone else.
  if (p === '/slow.m3u8') return void setTimeout(() => text(master.replaceAll('lo/', '/lo/').replaceAll('hi/', '/hi/')), req.headers['x-player'] ? 0 : 8000)
  if (p === '/gone.mp4' && gone) return res.writeHead(410).end()
  const file = path.join(media, p === '/gone.mp4' ? 'plain.mp4' : path.normalize(p))
  if (!file.startsWith(media) || !fs.existsSync(file) || fs.statSync(file).isDirectory()) return res.writeHead(404).end()
  const body = fs.readFileSync(file)
  const h = { 'content-type': TYPES[path.extname(file)] || 'application/octet-stream', 'accept-ranges': 'bytes', etag: `"${body.length}"` }
  const m = /^bytes=(\d+)-(\d*)$/.exec(req.headers.range || '')
  if (!m) return res.writeHead(200, { ...h, 'content-length': body.length }).end(req.method === 'HEAD' ? undefined : body)
  const from = +m[1], to = m[2] ? Math.min(+m[2], body.length - 1) : body.length - 1
  if (from > to) return res.writeHead(416, { 'content-range': `bytes */${body.length}` }).end()
  res.writeHead(206, { ...h, 'content-range': `bytes ${from}-${to}/${body.length}`, 'content-length': to - from + 1 }).end(body.subarray(from, to + 1))
})
await new Promise((r) => site.listen(0, lan, r))
const base = `http://${lan}:${site.address().port}`

// ── VoltGet, and the way to its bridge ──
const app = spawn(path.join(bin, 'examples', 'e2e_app.exe'), ['--wire', '--dir', path.join(work, 'app')], { stdio: ['pipe', 'pipe', fs.openSync(path.join(out, 'app.log'), 'w')] })
const events = [], wires = new Map()
let part = ''
app.stdout.on('data', (d) => {
  part += d
  const lines = part.split('\n')
  part = lines.pop()
  for (const l of lines) {
    let e
    try { e = JSON.parse(l) } catch { continue }
    if (e.event === 'wire') wires.get(e.id)?.write(JSON.stringify(e.body) + '\n')
    else if (e.event === 'wire_closed') wires.get(e.id)?.end()
    else events.push({ at: performance.now(), ...e })
  }
})
const until = async (f, ms, what) => {
  for (const end = performance.now() + ms; ; await sleep(20)) {
    const v = await f()
    if (v) return v
    if (performance.now() > end) throw new Error('timed out: ' + what)
  }
}
const event = (f, ms, what, from = 0) => until(() => events.slice(from).find(f), ms, what)
const tell = (c) => app.stdin.write(JSON.stringify(c) + '\n')
await event((e) => e.event === 'ready' || e.event === 'server_error', 30000, 'VoltGet')

let origin
const wire = { types: new Map() }
const relay = http.createServer(async (req, res) => {
  const u = new URL(req.url, 'http://x'), id = u.searchParams.get('id')
  if (u.pathname === '/rx') {
    wires.set(id, res)
    res.writeHead(200, { 'content-type': 'text/plain' })
    res.write('\n')
    tell({ cmd: 'wire_open', id, args: fx ? ['com.voltget.native.json', 'voltget@voltget.app'] : [origin] })
    return void res.on('close', () => tell({ cmd: 'wire_close', id }))
  }
  const chunks = []
  for await (const c of req) chunks.push(c)
  const body = JSON.parse(Buffer.concat(chunks)), t = body.body.type
  wire.types.set(t, (wire.types.get(t) || 0) + 1)
  tell({ cmd: 'wire', id, body })
  res.end()
})
await new Promise((r) => relay.listen(0, '127.0.0.1', r))
const shim = `
const connectNative = () => {
  const on = () => { const l = new Set(); return { addListener: (f) => l.add(f), removeListener: (f) => l.delete(f), fire: (...a) => l.forEach((f) => f(...a)) } }
  const at = 'http://127.0.0.1:${relay.address().port}', id = crypto.randomUUID(), abort = new AbortController()
  const port = { onMessage: on(), onDisconnect: on(), disconnect: () => abort.abort() }
  let ready, sent = new Promise((r) => { ready = r })
  port.postMessage = (m) => { const body = JSON.stringify(m); sent = sent.then(() => fetch(at + '/tx?id=' + id, { method: 'POST', body })).catch(() => {}) }
  ;(async () => {
    const reader = (await fetch(at + '/rx?id=' + id, { signal: abort.signal })).body.pipeThrough(new TextDecoderStream()).getReader()
    let text = ''
    for (;;) {
      const { done, value } = await reader.read()
      if (done) break
      ready()
      const lines = (text + value).split('\\n'); text = lines.pop()
      for (const l of lines) if (l) port.onMessage.fire(JSON.parse(l))
    }
  })().catch(() => {}).finally(() => port.onDisconnect.fire(port))
  return port
}
for (const x of [globalThis.browser, chrome]) if (x) Object.defineProperty(x.runtime, 'connectNative', { value: connectNative, configurable: true })
`
const extension = path.join(work, 'extension')
fs.cpSync(opt('extension', path.join(repo, 'extensions', 'browser')), extension, { recursive: true })
if (fx) {
  const m = JSON.parse(fs.readFileSync(path.join(extension, 'manifest.json'), 'utf8'))
  m.background.scripts.unshift('shim.js')
  // Firefox would ask for the relay over https by default.
  m.content_security_policy = { extension_pages: "script-src 'self'" }
  fs.writeFileSync(path.join(extension, 'manifest.json'), JSON.stringify(m))
  fs.writeFileSync(path.join(extension, 'shim.js'), `{${shim}}`)
} else fs.writeFileSync(path.join(extension, 'background.js'), shim + fs.readFileSync(path.join(extension, 'background.js'), 'utf8'))

// ── the browser ──
const profile = path.join(work, 'profile')
fs.mkdirSync(profile)
const PAIR = "(async()=>{for(let i=0;i<50&&!VG?.native;i++)await new Promise(r=>setTimeout(r,100));const r=await VG.native.pairRequest();for(let i=0;i<50;i++){const p=await VG.native.pairPoll(r.data.pairing_id);if(p.type==='paired')return true;await new Promise(r=>setTimeout(r,100))}throw new Error(JSON.stringify(r))})()"
let b, version, worker, own
if (fx) {
  const uuid = '6c7b1f0e-3a52-4c1b-9d4e-2f8a7b6c5d4e'
  origin = `moz-extension://${uuid}/`
  const prefs = { 'intl.locale.requested': opt('lang', 'en-US'), 'extensions.webextensions.uuids': JSON.stringify({ 'voltget@voltget.app': uuid }), 'media.autoplay.default': 0, 'media.autoplay.blocking_policy': 0, 'browser.shell.checkDefaultBrowser': false, 'browser.aboutwelcome.enabled': false, 'browser.startup.homepage_override.mstone': 'ignore', 'datareporting.policy.dataSubmissionEnabled': false, 'app.update.auto': false, 'app.update.disabledForTesting': true, 'dom.disable_open_during_load': false }
  fs.writeFileSync(path.join(profile, 'user.js'), Object.entries(prefs).map(([k, v]) => `user_pref(${JSON.stringify(k)}, ${JSON.stringify(v)});\n`).join(''))
  b = await Firefox.launch(exe, profile, { headless: !process.argv.includes('--headed') })
  await b.send('webExtension.install', { extensionData: { type: 'path', path: extension } })
  const { context } = await b.send('browsingContext.create', { type: 'tab', background: true })
  await b.send('browsingContext.navigate', { context, url: origin + 'options.html', wait: 'complete' })
  own = (e) => b.evalIn(context, `(async()=>{const {VG}=await browser.runtime.getBackgroundPage();return await (${e})})()`)
  await own(PAIR)
  await own('VG.native.hello().then(()=>true)')
  version = 'Firefox ' + (await b.evalIn(context, 'navigator.userAgent')).split('/').pop()
} else {
  const args = [`--user-data-dir=${profile}`, '--remote-debugging-pipe', '--enable-unsafe-extension-debugging', '--no-first-run', '--no-default-browser-check', '--disable-search-engine-choice-screen', '--autoplay-policy=no-user-gesture-required', '--window-size=1100,1000', 'about:blank']
  if (!process.argv.includes('--headed')) args.unshift('--headless=new')
  b = /msedge/i.test(exe) ? await Browser.launchOverPort(exe, args, profile) : Browser.launch(exe, args)
  await b.send('Target.setDiscoverTargets', { discover: true })
  version = (await b.send('Browser.getVersion')).product
  // The host is told who calls before the first call: the id comes from the manifest's key.
  const key = JSON.parse(fs.readFileSync(path.join(extension, 'manifest.json'), 'utf8')).key
  const eid = [...createHash('sha256').update(Buffer.from(key, 'base64')).digest('hex').slice(0, 32)].map((c) => String.fromCharCode(97 + parseInt(c, 16))).join('')
  origin = `chrome-extension://${eid}/`
  const loaded = (await b.send('Extensions.loadUnpacked', { path: extension })).id
  if (loaded !== eid) throw new Error(`the extension is ${loaded}, not ${eid}`)
  worker = async () => {
    const find = async () => (await b.send('Target.getTargets')).targetInfos.find((t) => t.type === 'service_worker' && t.url.startsWith(origin))
    return b.attach((await b.waitFor(find, 15000, 'the worker')).targetId)
  }
  {
    const w = await worker()
    await w.eval(PAIR)
    await w.eval('VG.native.hello()')
  }
}
tell({ cmd: 'trust_http_site', host: lan })

/** The page `at`, with the button under real pointer events. */
async function chromePage(at, newWindow = false) {
  const { targetId } = await b.send('Target.createTarget', { url: at.startsWith('http') ? at : base + at, newWindow })
  const p = await b.attach(targetId)
  for (const d of ['Page', 'DOM', 'Runtime']) await p.send(d + '.enable')
  await p.send('Page.bringToFront')
  const mouse = (type, x, y, more = {}) => p.send('Input.dispatchMouseEvent', { type, x, y, ...more })
  const click = async (x, y) => {
    await mouse('mouseMoved', x, y)
    await mouse('mousePressed', x, y, { button: 'left', clickCount: 1 })
    await mouse('mouseReleased', x, y, { button: 'left', clickCount: 1 })
  }
  /** `f(root)` in the extension's own world, where the button lives. */
  const ui = async (f, ...a) => {
    const { root } = await p.send('DOM.getDocument', { depth: -1, pierce: true })
    let found = null
    const walk = (n) => {
      if (n.localName === 'voltget-grabber') found = n.shadowRoots[0]
      for (const c of [...(n.children || []), ...(n.shadowRoots || []), ...(n.contentDocument ? [n.contentDocument] : [])]) if (!found) walk(c)
    }
    walk(root)
    if (!found) return null
    const { object } = await p.send('DOM.resolveNode', { backendNodeId: found.backendNodeId })
    const r = await p.send('Runtime.callFunctionOn', { objectId: object.objectId, functionDeclaration: `function(...a){return (${f})(this,...a)}`, arguments: a.map((value) => ({ value })), returnByValue: true, awaitPromise: true })
    if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description || r.exceptionDetails.text)
    return r.result.value
  }
  return { mouse, click, ui, targetId, eval: (e) => p.eval(e), reload: () => p.send('Page.reload'), png: async () => (await p.send('Page.captureScreenshot')).data, close: () => b.send('Target.closeTarget', { targetId }) }
}
async function firefoxPage(at) {
  const { context } = await b.send('browsingContext.create', { type: 'tab' })
  await b.send('browsingContext.navigate', { context, url: at.startsWith('http') ? at : base + at, wait: 'interactive' })
  await b.send('browsingContext.activate', { context })
  const act = (actions) => b.send('input.performActions', { context, actions: [{ type: 'pointer', id: 'm', parameters: { pointerType: 'mouse' }, actions }] })
  const to = (x, y) => ({ type: 'pointerMove', x: Math.round(x), y: Math.round(y) })
  const ui = async (f, ...a) => {
    const kids = (c) => [c.context, ...(c.children || []).flatMap(kids)]
    for (const c of kids((await b.send('browsingContext.getTree', { root: context })).contexts[0])) {
      const { nodes } = await b.send('browsingContext.locateNodes', { context: c, locator: { type: 'css', value: 'voltget-grabber' }, serializationOptions: { maxDomDepth: 1, includeShadowTree: 'all' } }).catch(() => ({ nodes: [] }))
      const root = nodes[0]?.value.shadowRoot
      if (!root) continue
      const r = await b.send('script.callFunction', { target: { context: c }, functionDeclaration: `async (root, a) => JSON.stringify(await (${f})(root, ...JSON.parse(a)))`, arguments: [{ sharedId: root.sharedId }, { type: 'string', value: JSON.stringify(a) }], awaitPromise: true })
      if (r.type === 'exception') throw new Error(r.exceptionDetails.text)
      return r.result.value === undefined ? undefined : JSON.parse(r.result.value)
    }
    return null
  }
  return {
    mouse: (_, x, y) => act([to(x, y)]), ui, targetId: context,
    click: (x, y) => act([to(x, y), { type: 'pointerDown', button: 0 }, { type: 'pointerUp', button: 0 }]),
    eval: (e) => b.evalIn(context, e), reload: () => b.send('browsingContext.reload', { context, wait: 'interactive' }),
    png: async () => (await b.send('browsingContext.captureScreenshot', { context })).data, close: () => b.send('browsingContext.close', { context })
  }
}
async function open(at, newWindow) {
  const raw = await (fx ? firefoxPage(at) : chromePage(at, newWindow))
  const { mouse, click, ui } = raw
  const look = () => ui((root) => {
    const at = (n) => { const r = n.getBoundingClientRect(); let x = 0, y = 0; for (let w = n.ownerDocument.defaultView; w.frameElement; w = w.parent) { const f = w.frameElement.getBoundingClientRect(); x += f.left; y += f.top } return [r.left + r.width / 2 + x, r.top + r.height / 2 + y] }
    const menu = root.querySelector('.menu'), main = root.querySelector('.main')
    return {
      shown: root.querySelector('.bar').classList.contains('show'), main: at(main), caret: at(root.querySelector('.caret')), hint: root.querySelector('.hint').textContent,
      open: !menu.hidden, status: root.querySelector('.status')?.textContent, act: root.querySelector('.head button') && at(root.querySelector('.head button')),
      rows: [...menu.querySelectorAll('button[role=menuitem]')].filter((x) => !x.closest('.head')).map((x) => ({ text: x.querySelector('.text').textContent, note: x.querySelector('.note')?.textContent || '', type: x.querySelector('.type')?.textContent || '', off: x.getAttribute('aria-disabled') === 'true', at: at(x) })),
      types: [...menu.querySelectorAll('.types button')].map((x) => ({ text: x.querySelector('.text').textContent, on: x.getAttribute('aria-checked') === 'true', at: at(x) }))
    }
  })
  const button = async (x = 340, y = 200) => until(async () => {
    await mouse('mouseMoved', x + (performance.now() % 7), y)
    const l = await look()
    return l?.shown && l
  }, 8000, 'the button')
  /** Records, in the page, when the menu showed and when its first choice came, from the click itself. */
  const arm = () => ui((root) => {
    const t = (globalThis.__t = {}), menu = root.querySelector('.menu')
    root.querySelector('.bar').addEventListener('pointerdown', () => { t.down ??= performance.now() }, { capture: true, once: true })
    const see = () => {
      if (!menu.hidden) t.menu ??= performance.now()
      if (!menu.hidden && [...menu.querySelectorAll('button[role=menuitem]')].some((x) => !x.closest('.head'))) t.row ??= performance.now()
    }
    new MutationObserver(see).observe(menu, { attributes: true, childList: true, subtree: true })
  })
  const times = () => ui(() => ({ menu: Math.round(globalThis.__t.menu - globalThis.__t.down), row: globalThis.__t.row && Math.round(globalThis.__t.row - globalThis.__t.down) }))
  const settled = (ms = 20000) => until(async () => { const l = await look(); return l?.open && !/looking for more|Reading/.test(l.status) && l }, ms, 'the choices')
  return { ...raw, look, button, arm, times, settled, shot: async (name) => fs.writeFileSync(path.join(out, name + '.png'), Buffer.from(await raw.png(), 'base64')) }
}

/** Clicks what is at `pos`, says yes in VoltGet, and returns the finished file. */
async function take(page, pos, ms = 40000) {
  const from = events.length
  await page.click(...pos)
  const asked = await event((e) => e.event === 'confirm_shown' || e.event === 'download_created', 8000, 'VoltGet to be asked', from)
  if (asked.event === 'confirm_shown') tell({ cmd: 'confirm', confirm_id: asked.confirm_id })
  const end = await event((e) => ['download_completed', 'download_failed'].includes(e.event), ms, 'the download', from)
  if (end.event === 'download_failed') throw new Error('the download failed: ' + end.message)
  return { path: end.path, sha256: end.sha256, streams: probe(end.path) }
}
const probe = (f) => JSON.parse(execFileSync(ffmpeg.replace(/ffmpeg\.exe$/, 'ffprobe.exe'), ['-v', 'error', '-show_entries', 'stream=codec_type,codec_name,height:format=format_name', '-of', 'json', f])).streams.map((s) => s.codec_name + (s.height ? s.height : '')).sort().join('+')
const must = (ok, why) => { if (!ok) throw new Error(why) }
const near = (a, c) => Math.abs(a[0] - c[0]) < 2 && Math.abs(a[1] - c[1]) < 2

const results = []
async function scenario(name, f) {
  if (!only.test(name)) return
  const t = performance.now()
  let page
  const go = async (at) => (page = await open(at))
  try {
    const data = await f(go)
    results.push({ name, ok: true, ...data })
  } catch (e) {
    results.push({ name, ok: false, error: String(e.message || e).slice(0, 500), look: await page?.look().catch(() => null) })
    await page?.shot('failed-' + name).catch(() => {})
  }
  const r = results.at(-1)
  console.log(`${r.ok ? 'PASS' : 'FAIL'} ${name} (${Math.round(performance.now() - t)} ms) ${JSON.stringify({ ...r, name: undefined, ok: undefined }).replaceAll(lan, '<lan>')}`)
  await Promise.race([page?.close().catch(() => {}), sleep(3000)])
}
const first = async (page, name) => {
  const l = await page.button()
  await page.arm()
  // --caret: an extension from before the first click opened the menu
  await page.click(...(l.hint || process.argv.includes('--caret') ? l.caret : l.main))
  const done = await page.settled()
  if (name) await page.shot(name)
  return { l: done, t: await page.times() }
}
const row = (l, re) => { const r = l.rows.find((x) => re.test(x.text)); must(r, `no ${re} in ${JSON.stringify(l.rows.map((x) => x.text))}`); return r }

await scenario('direct_mp4_is_the_original_file', async (go) => {
  const page = await go('/direct')
  const { l, t } = await first(page, 'menu-direct')
  must(l.rows.filter((r) => /original file/i.test(r.text)).every((r) => !r.note), 'a plain file needs no processing')
  const r = await take(page, l.rows[0].at)
  must(r.sha256 === sha(path.join(media, 'plain.mp4')), 'not the same bytes')
  must(r.path.endsWith('.mp4'), r.path)
  return { t, rows: l.rows.map((x) => [x.text, x.type, x.note]) }
})
await scenario('webm_stays_webm', async (go) => {
  const page = await go('/webm')
  const { l, t } = await first(page)
  const r = await take(page, l.rows[0].at)
  must(r.path.endsWith('.webm') && r.sha256 === sha(path.join(media, 'plain.webm')), r.path)
  return { t }
})
await scenario('hls_shows_its_qualities_and_saves_the_chosen_one', async (go) => {
  const page = await go('/hls')
  const { l, t } = await first(page, 'menu-hls')
  must(row(l, /480/) && row(l, /240/), '')
  const r = await take(page, row(l, /240/).at)
  must(r.streams === 'aac+h264240', r.streams)
  const again = await page.button()
  must(!again.open, 'the menu closes when a choice is taken')
  return { t, streams: r.streams, rows: l.rows.map((x) => [x.text, x.type, x.note]) }
})
await scenario('ts_is_original_and_becomes_mkv_only_when_asked', async (go) => {
  const page = await go('/ts')
  let { l } = await first(page, 'menu-output')
  must(l.types.find((x) => x.on)?.text === 'Original', JSON.stringify(l.types))
  const a = await take(page, l.rows[0].at)
  must(a.path.endsWith('.ts'), a.path)
  await page.button()
  await page.click(...(await page.look()).caret)
  l = await page.settled()
  await page.click(...l.types.find((x) => x.text === 'MKV').at)
  l = await page.look()
  await page.shot('menu-output-mkv')
  must(/Repackaged/.test(l.rows[0].note) && l.rows[0].type === 'MKV', JSON.stringify(l.rows[0]))
  const c = await take(page, l.rows[0].at)
  must(c.path.endsWith('.mkv') && c.streams === a.streams, c.path + ' ' + c.streams)
  return { streams: [a.streams, c.streams] }
})
await scenario('dash_joins_video_and_sound_and_says_so', async (go) => {
  const page = await go('/dash')
  const { l, t } = await first(page, 'menu-dash')
  const v = row(l, /480/)
  must(/joined/.test(v.note), 'not said: ' + JSON.stringify(v))
  const r = await take(page, v.at)
  must(r.streams === 'aac+h264480', r.streams)
  return { t, streams: r.streams }
})
await scenario('sound_alone_and_mp3', async (go) => {
  const page = await go('/dash')
  let { l } = await first(page)
  const audio = l.rows.filter((r) => !/\d{3,4}p/.test(r.text))
  const mp3 = audio.find((r) => /MP3/i.test(r.text)), own = audio.find((r) => !/MP3/i.test(r.text))
  must(mp3 && own, JSON.stringify(audio.map((r) => r.text)))
  must(/converted/.test(mp3.note), 'conversion is not said')
  const a = await take(page, own.at)
  await page.button()
  await page.click(...(await page.look()).caret)
  l = await page.settled()
  const c = await take(page, l.rows.find((r) => /MP3/i.test(r.text)).at)
  must(a.streams === 'aac' && c.streams === 'mp3', a.streams + ' ' + c.streams)
  return { audio: audio.map((r) => r.text) }
})
await scenario('an_address_without_a_name_or_a_type_is_found_by_its_hint', async (go) => {
  const { l } = await first(await go('/typeless'))
  must(row(l, /480/), '')
})
for (const [name, at] of [['a_player_in_a_shadow_root', '/shadow'], ['a_player_in_a_srcdoc_frame', '/srcdoc'], ['a_player_in_a_frame', '/frame'], ['a_player_added_later', '/late']]) {
  await scenario(name, async (go) => {
    const { l, t } = await first(await go(at))
    must(l.rows.length > 0, 'no choices: ' + l.status)
    return { t }
  })
}
await scenario('two_players_keep_their_own_videos', async (go) => {
  const page = await go('/two')
  await sleep(2500)
  const read = async (y) => {
    await page.button(340, y)
    const l = await until(async () => { await page.mouse('mouseMoved', 340 + (performance.now() % 7), y); const l = await page.look(); return Math.abs(l.main[1] - (y - 150)) < 60 && l }, 5000, 'the button on that player')
    // --caret: an extension from before the first click opened the menu
  await page.click(...(l.hint || process.argv.includes('--caret') ? l.caret : l.main))
    const s = await page.settled()
    await page.click(20, 5)
    return s
  }
  const a = await read(200), c = await read(580)
  // The first is HLS (one stream with its sound), the second DASH (sound apart).
  must(!a.rows.some((r) => /joined/.test(r.note)) && c.rows.some((r) => /joined/.test(r.note)), JSON.stringify([a.rows.map((r) => [r.text, r.note]), c.rows.map((r) => [r.text, r.note])]))
})
await scenario('the_next_video_of_a_page_is_not_the_last_one', async (go) => {
  const page = await go('/spa')
  const a = (await first(page)).l
  await page.click(20, 5)
  await page.eval('next()')
  await sleep(500)
  const { l } = await first(page)
  const r = await take(page, l.rows[0].at)
  must(r.sha256 === sha(path.join(media, 'other.mp4')), 'the last video was saved')
  return { before: a.rows.length }
})
await scenario('a_slow_video_does_not_hold_up_another', async (go) => {
  const slow = await open('/slow')
  try {
    const l = await slow.button()
    await slow.arm()
    await slow.click(...l.main)
    await sleep(400)
    must((await slow.look()).open, 'the menu is not open at once')
    const page = await go('/direct')
    const t = performance.now()
    const f = await first(page)
    must(f.l.rows.length, 'none')
    const ms = Math.round(performance.now() - t)
    const s = await slow.look()
    return { other_ready_ms: ms, slow_menu_ms: (await slow.times()).menu, slow_status: s.status }
  } finally {
    await slow.close()
  }
})
await scenario('cancel_ends_it_and_retry_starts_it_again', async (go) => {
  const page = await go('/slow')
  const l = await page.button()
  await page.click(...l.main)
  const c = await until(async () => { const l = await page.look(); return l.act && l }, 3000, 'Cancel')
  await page.shot('menu-reading')
  await page.click(...c.act)
  const d = await until(async () => { const l = await page.look(); return /Cancelled/.test(l.status) && l }, 2000, 'cancelled')
  await page.click(...d.act)
  await until(async () => /Reading|looking/.test((await page.look()).status), 2000, 'reading again')
  return { cancels: wire.types.get('media_cancel') || 0 }
})
await scenario('opened_again_it_is_known_and_a_new_worker_keeps_it', async (go) => {
  const page = await go('/hls')
  await first(page)
  await page.click(20, 5)
  const reads = () => wire.types.get('media_analyze') || 0
  const n = reads()
  const again = await first(page)
  must(reads() === n, 'read again')
  await page.click(20, 5)
  // Firefox's event page stays while the extension's own tab here is open: only read again there.
  if (!fx) {
    const { targetInfos } = await b.send('Target.getTargets')
    await b.send('Target.closeTarget', { targetId: targetInfos.find((t) => t.type === 'service_worker' && t.url.startsWith(origin)).targetId })
  }
  await sleep(500)
  await page.reload()
  await sleep(1500)
  const { l } = await first(page)
  must(row(l, /480/), '')
  return { again: again.t }
})
await scenario('the_same_video_in_two_windows_at_once', async (go) => {
  const page = await go('/direct')
  // A window of its own: Chrome holds back what is done to a tab behind another.
  const other = await open('/direct', true)
  try {
    const [x, y] = [await page.button(), await other.button()]
    await Promise.all([page.click(...x.main), other.click(...y.main)])
    const [p, q] = await Promise.all([page.settled(), other.settled()])
    must(p.rows.length && q.rows.length, 'none')
  } finally {
    await other.close()
  }
})
await scenario('protected_video_is_refused_and_says_why', async (go) => {
  const { l } = await first(await go('/locked'), )
  must(!l.rows.length && /protected/i.test(l.status), l.status)
  return { status: l.status }
})
await scenario('a_link_gone_since_says_so', async (go) => {
  const page = await go('/expiring')
  await page.button()
  await sleep(800)
  gone = true
  const { l } = await first(page)
  let end = l.status
  if (l.rows.length) end = await take(page, l.rows[0].at, 30000).then(() => 'saved', (e) => e.message)
  must(end !== 'saved' && !/^timed out/.test(end), end)
  return { end }
})
if (live) {
  await scenario('live_site', async (go) => {
    const page = await go(live)
    // As a person would: the page's video is playing when it is asked about.
    const find = "const deep=(r)=>r.querySelector('video')||[...r.querySelectorAll('*')].reduce((f,e)=>f||(e.shadowRoot&&deep(e.shadowRoot)),null);const v=deep(document);"
    const playing = !process.argv.includes('--unplayed') && await until(() => page.eval(`(async()=>{${find}if(!v)return false;v.muted=true;v.scrollIntoView({block:'center'});await Promise.race([v.play().catch(()=>{}),new Promise(r=>setTimeout(r,3000))]);return v.readyState>0})()`), 12000, 'the page to play').catch(() => false)
    if (!playing) await page.eval(`(()=>{${find}v&&v.scrollIntoView({block:'center'})})()`)
    const { l, t } = await first(page, 'live')
    must(l.rows.length, l.status)
    return { address: live, playing: !!playing, t, status: l.status, rows: l.rows.map((x) => [x.text, x.type, x.note]) }
  })
}
await scenario('closing_the_browser_leaves_no_helper', async (go) => {
  const page = await go('/slow')
  const l = await page.button()
  await page.click(...l.main)
  await sleep(700)
  await b.close()
  await until(() => [...wires.values()].every((w) => w.closed || w.destroyed), 8000, 'the connections to end')
  await sleep(500)
  const mine = execFileSync('powershell', ['-NoProfile', '-Command', `@(Get-CimInstance Win32_Process -Filter "ParentProcessId=${app.pid}" | Where-Object Name -ne 'conhost.exe').Count`], { encoding: 'utf8' }).trim()
  must(mine === '0', mine + ' helpers still run')
})

try { await Promise.race([b.close(), sleep(5000)]) } catch {}
app.stdin.end()
await Promise.race([new Promise((r) => app.on('exit', r)), sleep(6000)])
app.kill()
site.close(); relay.close(); site.closeAllConnections(); relay.closeAllConnections()
const report = { date: new Date().toISOString(), browser: version, passed: results.filter((r) => r.ok).length, failed: results.filter((r) => !r.ok).length, messages: Object.fromEntries(wire.types), results }
fs.writeFileSync(path.join(out, 'results.json'), JSON.stringify(report, (k, v) => (typeof v === 'string' ? v.replaceAll(lan, '<lan>').replaceAll(work, '<work>') : v), 1))
await sleep(300)
try { fs.rmSync(work, { recursive: true, force: true, maxRetries: 5, retryDelay: 300 }) } catch {}
console.log(`${report.passed} passed, ${report.failed} failed, ${version}`)
process.exit(report.failed ? 1 : 0)
