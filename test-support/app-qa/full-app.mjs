// SPDX-License-Identifier: AGPL-3.0-only
// Phase 25: full-application QA through the running VoltGet desktop shell.
//
//   node test-support/app-qa/full-app.mjs [--only name,name] [--soak rounds] [--idle minutes]
//
// Needs: `cargo build` in apps/desktop/src-tauri (the debug app), and
// `cargo build -p voltget-testserver --example qa_scenarios` and
// `cargo build -p voltget-torrent --features test-support --example
// qa_seed_torrent`. VOLTGET_DEV_HELPERS enables the MMS scenario.
// Results go to %TEMP%\voltget-app-qa\results.json. See docs/APP-QA.md.
//
// Starts Vite, the scenario origin (qa_scenarios) and the debug desktop app
// with a scratch app-data folder (never the real one), then drives the app's
// own commands over CDP, exactly as its windows do. Every finished file is
// hashed here, independently of the app's own verification.
import { spawn, execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import readline from 'node:readline'
import { fileURLToPath } from 'node:url'

const REPO = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..')
const DESKTOP = path.join(REPO, 'apps/desktop')
const APP_EXE = path.join(DESKTOP, 'src-tauri/target/debug/VoltGet.exe')
const SCEN_EXE = path.join(REPO, 'target/debug/examples/qa_scenarios.exe')
const SEED_EXE = path.join(REPO, 'target/debug/examples/qa_seed_torrent.exe')
const WORK = path.join(os.tmpdir(), 'voltget-app-qa')
const HERE = WORK
const DATA = path.join(WORK, 'appdata')
const OUT = path.join(WORK, 'downloads')
const PORT = 9333

const REAL = path.join(process.env.APPDATA, 'com.voltget.desktop')
if (path.resolve(DATA).toLowerCase().startsWith(path.resolve(REAL).toLowerCase())) throw new Error('refusing: scratch data inside the real app data')

const argv = process.argv.slice(2)
const only = (argv[argv.indexOf('--only') + 1] || '').split(',').filter((s) => argv.includes('--only') && s)
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
const results = []
const log = (...a) => console.log(new Date().toISOString().slice(11, 19), ...a)

function lanAddress() {
  for (const list of Object.values(os.networkInterfaces()))
    for (const a of list) if (a.family === 'IPv4' && !a.internal && !a.address.startsWith('169.254.')) return a.address
  throw new Error('no LAN address')
}
const HOST = lanAddress()

// ── processes ───────────────────────────────────────────────────────────────
const children = []
function start(cmd, args, opts = {}) {
  const p = spawn(cmd, args, { stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true, ...opts })
  children.push(p)
  return p
}
function cleanup() {
  for (const c of children) try { c.kill() } catch {}
}
process.on('exit', cleanup)
process.on('SIGINT', () => process.exit(130))

async function waitHttp(url, ms) {
  const end = Date.now() + ms
  while (Date.now() < end) {
    try { if ((await fetch(url)).ok) return } catch {}
    await sleep(300)
  }
  throw new Error(`not reachable: ${url}`)
}

// The dev server every window loads from. Started as node itself, not through
// `cmd /c npx`, so stopping it stops the server and not only a wrapper: a
// server left behind holds the port, the next run's own server then exits,
// and that run silently depends on one it does not control.
async function startVite() {
  try {
    await fetch('http://127.0.0.1:5174/')
    throw new Error('port 5174 is already served (a dev server left from another run?); stop it first')
  } catch (e) {
    if (e.message.startsWith('port 5174')) throw e
  }
  const p = start(process.execPath, [path.join(DESKTOP, 'node_modules', 'vite', 'bin', 'vite.js'), '--port', '5174', '--strictPort'], { cwd: DESKTOP })
  // Drained: a full pipe would stall the server mid-run.
  p.stdout.on('data', () => {})
  p.stderr.on('data', () => {})
  await waitHttp('http://localhost:5174/', 60000)
  if (p.exitCode !== null) throw new Error('the dev server exited on start')
  return p
}

// The scenario origin: JSON lines out, commands in.
let scen, scenLines
const scenarios = {}
async function startScenarios(asf) {
  scen = start(SCEN_EXE, ['--host', HOST, ...(asf ? ['--asf', asf] : [])])
  scenLines = readline.createInterface({ input: scen.stdout })
  const waiters = []
  scenLines.on('line', (l) => {
    let v
    try { v = JSON.parse(l) } catch { return }
    if (v.name && !v.error && !('requests' in v)) scenarios[v.name] = { ...(scenarios[v.name] || {}), ...v }
    const w = waiters.shift()
    if (w && !v.name && !v.ready) w(v)
  })
  scen.stderr.on('data', () => {})
  scen.ask = (cmd) => new Promise((res) => { waiters.push(res); scen.stdin.write(cmd + '\n') })
  const end = Date.now() + 30000
  while (!scenarios.known || !Object.keys(scenarios).includes('ftp')) {
    if (Date.now() > end) throw new Error('scenario origin did not start')
    await sleep(200)
  }
}

// The app.
let app
const timings = []
async function startApp() {
  fs.mkdirSync(DATA, { recursive: true })
  const t0 = Date.now()
  app = start(APP_EXE, [], {
    env: {
      ...process.env,
      VOLTGET_DEV_DATA: DATA,
      VOLTGET_DEV_NOTICES_IGNORE_QUIET: '1',
      WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${PORT}`
    }
  })
  // The app's own log (VOLTGET_LOG sets the level), kept for diagnosis.
  const appLog = fs.createWriteStream(path.join(WORK, 'app.log'), { flags: 'a' })
  app.stdout.pipe(appLog)
  app.stderr.pipe(appLog)
  await waitHttp(`http://127.0.0.1:${PORT}/json/version`, 60000)
  cdp = await mainWindow(60000)
  timings.push({ what: 'start to main window', ms: Date.now() - t0 })
}
async function stopApp(hard) {
  if (!app) return
  const pid = app.pid
  const t0 = Date.now()
  if (hard) execFileSync('taskkill', ['/F', '/T', '/PID', String(pid)], { stdio: 'ignore' })
  else try { cdp.evaluate("window.__TAURI_INTERNALS__.invoke('app_exit')").catch(() => {}) } catch {}
  try { cdp?.close() } catch {}
  cdp = null
  for (let i = 0; i < 100 && app.exitCode === null; i++) await sleep(100)
  if (!hard) timings.push({ what: 'app_exit to process gone', ms: Date.now() - t0, exited: app.exitCode !== null })
  if (app.exitCode === null) execFileSync('taskkill', ['/F', '/T', '/PID', String(pid)], { stdio: 'ignore' })
  app = null
  await sleep(1500)
}

// ── CDP ─────────────────────────────────────────────────────────────────────
let cdp
class Session {
  constructor(ws) {
    this.ws = ws
    this.id = 0
    this.pending = new Map()
    ws.onmessage = (e) => {
      const m = JSON.parse(e.data)
      const p = this.pending.get(m.id)
      if (p) { this.pending.delete(m.id); m.error ? p.reject(new Error(JSON.stringify(m.error))) : p.resolve(m.result) }
    }
  }
  send(method, params = {}) {
    const id = ++this.id
    this.ws.send(JSON.stringify({ id, method, params }))
    return new Promise((resolve, reject) => this.pending.set(id, { resolve, reject }))
  }
  async evaluate(expression) {
    const r = await this.send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true })
    if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description ?? r.exceptionDetails.text ?? 'threw')
    return r.result.value
  }
  close() { this.ws.close() }
}
async function connect(url) {
  const ws = new WebSocket(url)
  await new Promise((res, rej) => { ws.onopen = res; ws.onerror = rej })
  return new Session(ws)
}
async function mainWindow(ms) {
  const end = Date.now() + ms
  while (Date.now() < end) {
    try {
      const list = await (await fetch(`http://127.0.0.1:${PORT}/json/list`)).json()
      for (const t of list.filter((t) => t.type === 'page' && t.webSocketDebuggerUrl)) {
        const s = await connect(t.webSocketDebuggerUrl)
        try { if (await s.evaluate("!!document.querySelector('.sidebar') && !!window.__TAURI_INTERNALS__")) return s } catch {}
        s.close()
      }
    } catch {}
    await sleep(500)
  }
  throw new Error('no main window')
}
async function invoke(cmd, args = {}) {
  const expr = `window.__TAURI_INTERNALS__.invoke(${JSON.stringify(cmd)}, ${JSON.stringify(args)}).then(v => ({ ok: v === undefined ? null : v }), e => ({ err: e }))`
  const r = await cdp.evaluate(expr)
  if ('err' in r) throw Object.assign(new Error(`${cmd}: ${JSON.stringify(r.err)}`), { bridge: r.err })
  return r.ok
}

// ── resources (Phase 28) ───────────────────────────────────────────────────
// The app process itself: working set, private bytes, handles, threads, CPU
// seconds, TCP sockets it owns, and its direct child processes.
const resources = []
function sampleResources(label) {
  if (!app) return
  const ps = `$p = Get-Process -Id ${app.pid} -ErrorAction Stop; ` +
    `$tcp = @(Get-NetTCPConnection -OwningProcess ${app.pid} -ErrorAction SilentlyContinue).Count; ` +
    `$kids = @(Get-CimInstance Win32_Process -Filter "ParentProcessId=${app.pid}" | ForEach-Object { $_.Name }) -join ','; ` +
    `[pscustomobject]@{ ws = $p.WorkingSet64; priv = $p.PrivateMemorySize64; handles = $p.HandleCount; threads = $p.Threads.Count; cpu = [math]::Round($p.CPU, 2); tcp = $tcp; children = $kids } | ConvertTo-Json -Compress`
  try {
    const v = JSON.parse(execFileSync('powershell', ['-NoProfile', '-Command', ps], { encoding: 'utf8' }))
    // Webview pages open in the app: the main window plus any others. A
    // window that outlives its download shows up here first.
    try {
      const pages = JSON.parse(execFileSync('curl', ['-s', `http://127.0.0.1:${PORT}/json/list`], { encoding: 'utf8' }))
      v.pages = pages.filter((t) => t.type === 'page').length
    } catch {
      v.pages = null
    }
    const row = { label, at: new Date().toISOString(), ...v }
    resources.push(row)
    log(`res ${label}: ws ${(v.ws / 2 ** 20).toFixed(1)} MiB, private ${(v.priv / 2 ** 20).toFixed(1)} MiB, handles ${v.handles}, threads ${v.threads}, cpu ${v.cpu}s, tcp ${v.tcp}, pages ${v.pages}, children [${v.children}]`)
  } catch (e) {
    log(`res ${label}: ${e.message.split('\n')[0]}`)
  }
}

// ── helpers ────────────────────────────────────────────────────────────────
function request(url, dir, patch = {}) {
  return {
    url,
    destination_dir: dir,
    file_name: null,
    expected_sha256: null,
    cookie: null,
    referer: null,
    policy: { limit_bps: null, interfaces: { allowed: [], exclude_metered: false }, strict_resume: null, acceleration: null, use_metered: null, route: null },
    start_immediately: true,
    queue: null,
    category: null,
    ...patch
  }
}
async function summary(id) {
  const snap = await invoke('get_snapshot')
  return snap.downloads.find((d) => d.id === id)
}
async function waitFor(id, pred, ms, label) {
  const end = Date.now() + ms
  let s
  while (Date.now() < end) {
    s = await summary(id)
    if (s && pred(s)) return s
    if (s && (s.state === 'failed' || s.state === 'cancelled') && !pred(s)) throw new Error(`${label}: ${s.state} ${JSON.stringify(s.error)}`)
    await sleep(250)
  }
  throw new Error(`${label}: timed out in ${s?.state} (${s?.downloaded_bytes}/${s?.total_bytes}) waiting=${JSON.stringify(s?.waiting)} err=${JSON.stringify(s?.error)}`)
}
const done = (s) => s.state === 'completed'
function sha256File(p) {
  return new Promise((res, rej) => {
    const h = createHash('sha256')
    fs.createReadStream(p).on('data', (d) => h.update(d)).on('end', () => res(h.digest('hex'))).on('error', rej)
  })
}
function dirFor(name) {
  const d = path.join(OUT, name)
  fs.mkdirSync(d, { recursive: true })
  return d
}
async function checkFile(s, sc, notes) {
  const size = fs.statSync(s.destination).size
  if (sc.size != null && size !== sc.size) throw new Error(`size ${size} != ${sc.size}`)
  const h = await sha256File(s.destination)
  if (sc.sha256 && h !== sc.sha256) throw new Error(`sha256 mismatch ${h}`)
  const leftovers = fs.readdirSync(path.dirname(s.destination)).filter((f) => f.endsWith('.voltget-part'))
  if (leftovers.length) throw new Error(`partial files left: ${leftovers}`)
  notes.push(`${size} B, sha256 ok`)
}
let vite
async function scenario(name, fn) {
  if (only.length && !only.includes(name)) return
  // Every window the app opens loads its page from the dev server. Without
  // it they open onto an error page, and nothing measured after is valid.
  if (vite && vite.exitCode !== null) throw new Error('the dev server (Vite) stopped; results after this point would be invalid')
  const notes = []
  const t0 = Date.now()
  log(`── ${name}`)
  try {
    await fn(notes)
    results.push({ name, ok: true, secs: Math.round((Date.now() - t0) / 1000), notes })
    log(`PASS ${name}: ${notes.join('; ')}`)
    sampleResources(`after ${name}`)
  } catch (e) {
    results.push({ name, ok: false, secs: Math.round((Date.now() - t0) / 1000), notes, error: String(e.message || e) })
    log(`FAIL ${name}: ${e.message || e} | ${notes.join('; ')}`)
  }
}
async function simple(name, patch = {}, ms = 120000) {
  const sc = scenarios[name]
  const id = await invoke('create_download', { request: request(sc.url, dirFor(name), patch) })
  return { id, sc, s: await waitFor(id, done, ms, name) }
}

// ── main ───────────────────────────────────────────────────────────────────
async function main() {
  fs.rmSync(WORK, { recursive: true, force: true })
  fs.mkdirSync(OUT, { recursive: true })
  log(`LAN ${HOST}; scratch ${WORK}`)

  // An ASF for MMS, made by the approved FFmpeg in the dev helper cache.
  let asf = null
  const helpers = process.env.VOLTGET_DEV_HELPERS
  const ffmpeg = helpers && execFileSync('cmd', ['/c', 'dir', '/s', '/b', path.join(helpers, 'ffmpeg.exe')], { encoding: 'utf8' }).split(/\r?\n/)[0]
  if (ffmpeg && fs.existsSync(ffmpeg)) {
    asf = path.join(WORK, 'source.asf')
    execFileSync(ffmpeg, ['-nostdin', '-hide_banner', '-loglevel', 'error', '-y', '-f', 'lavfi', '-i', 'testsrc=duration=3:size=160x120:rate=10', '-f', 'lavfi', '-i', 'sine=duration=3', '-c:v', 'wmv2', '-c:a', 'wmav2', '-f', 'asf', asf])
  }

  vite = await startVite()
  await startScenarios(asf)
  log(`scenarios: ${Object.keys(scenarios).join(', ')}`)
  await startApp()
  log('app up; main window found')
  await sleep(5000)
  sampleResources('idle after start')
  const settings = (await invoke('get_snapshot')).settings
  log(`retry policy ${JSON.stringify(settings.retry ?? settings.retry_policy ?? null)}`)

  await scenario('known', async (n) => {
    const { s, sc } = await simple('known')
    await checkFile(s, sc, n)
    const st = await scen.ask('stats known')
    n.push(`${st.requests} requests, ${st.ranged} ranged, peak ${st.peak} connections`)
    if (st.ranged < 2) throw new Error('expected a segmented download')
  })

  await scenario('unknown', async (n) => {
    const { s, sc } = await simple('unknown')
    await checkFile(s, sc, n)
    n.push(`total_bytes now ${s.total_bytes}`)
  })

  await scenario('noranges', async (n) => {
    const sc = scenarios.noranges
    const id = await invoke('create_download', { request: request(sc.url, dirFor('noranges')) })
    await waitFor(id, (s) => s.downloaded_bytes > 3 * 1024 * 1024, 60000, 'noranges progress')
    await invoke('pause_download', { id })
    await waitFor(id, (s) => s.state === 'paused', 10000, 'noranges pause')
    await invoke('resume_download', { id })
    const s = await waitFor(id, done, 120000, 'noranges')
    await checkFile(s, sc, n)
    const st = await scen.ask('stats noranges')
    n.push(`${st.requests} requests, ${st.ranged} ranged, ${st.sent} bytes sent for ${sc.size} (the pause restarts from 0)`)
    if (st.ranged !== 0) throw new Error('a range was sent to an origin that refuses them')
  })

  await scenario('resume across restart', async (n) => {
    const sc = scenarios.resume
    const id = await invoke('create_download', { request: request(sc.url, dirFor('resume')) })
    const mid = await waitFor(id, (s) => s.downloaded_bytes > 12 * 1024 * 1024, 90000, 'resume progress')
    n.push(`killed the app at ${mid.downloaded_bytes} B`)
    await stopApp(true)
    await startApp()
    const back = await summary(id)
    n.push(`after restart: ${back?.state} at ${back?.downloaded_bytes} B`)
    if (!back) throw new Error('the download was lost across the restart')
    if (back.state !== 'downloading' && back.state !== 'queued') await invoke('resume_download', { id })
    const s = await waitFor(id, done, 180000, 'resume')
    await checkFile(s, sc, n)
    const st = await scen.ask('stats resume')
    n.push(`${st.sent} bytes sent for ${sc.size} (${(st.sent / sc.size).toFixed(2)}x; ranges promised ${st.bytes}); ${st.abandoned} responses cut short`)
    if (st.sent > sc.size * 1.5) throw new Error('resume re-downloaded most of the file')
  })

  await scenario('outage', async (n) => {
    const sc = scenarios.outage
    const id = await invoke('create_download', { request: request(sc.url, dirFor('outage')) })
    await waitFor(id, (s) => s.downloaded_bytes > 4 * 1024 * 1024, 60000, 'outage progress')
    await scen.ask('outage outage on')
    const w = await waitFor(id, (s) => !!s.retry || s.waiting === 'retrying' || s.retrying, 60000, 'outage retry')
    n.push(`during the outage: ${w.state}, waiting=${JSON.stringify(w.waiting)}, retry=${JSON.stringify(w.retry)}`)
    await sleep(3000)
    await scen.ask('outage outage off')
    const s = await waitFor(id, done, 180000, 'outage')
    await checkFile(s, sc, n)
  })

  for (const code of ['s429', 's503']) {
    await scenario(code, async (n) => {
      const sc = scenarios[code]
      const id = await invoke('create_download', { request: request(sc.url, dirFor(code)) })
      const w = await waitFor(id, (s) => !!s.retry || s.waiting === 'retrying' || s.retrying, 30000, `${code} retry`)
      n.push(`waiting: ${JSON.stringify(w.waiting)}, retry=${JSON.stringify(w.retry)}, error=${w.error?.code ?? w.error?.kind}`)
      await sleep(1000)
      await scen.ask(`status ${code} 0`)
      const s = await waitFor(id, done, 120000, code)
      await checkFile(s, sc, n)
    })
  }

  await scenario('basic auth', async (n) => {
    const sc = scenarios.basic
    const { s } = await simple('basic', { login: { username: sc.user, password: sc.pass } })
    await checkFile(s, sc, n)
    const st = await scen.ask('stats basic')
    n.push(`${st.auth_challenges} challenges, ${st.requests} requests`)
  })

  await scenario('digest auth', async (n) => {
    const sc = scenarios.digest
    const { s } = await simple('digest', { login: { username: sc.user, password: sc.pass } })
    await checkFile(s, sc, n)
    const st = await scen.ask('stats digest')
    n.push(`${st.auth_challenges} challenges, ${st.requests} requests`)
  })

  await scenario('wrong login', async (n) => {
    // A refused login waits for a login (A+B A8): never re-sent, never
    // failed, and goes again by itself with the right one.
    const sc = scenarios.basic
    const id = await invoke('create_download', { request: request(sc.url, dirFor('wrong-login'), { login: { username: sc.user, password: 'wrong' } }) })
    const s = await waitFor(id, (s) => s.waiting === 'credentials' || s.state === 'failed', 30000, 'wrong login')
    const before = await scen.ask('stats basic')
    n.push(`${s.state}/${s.waiting}: ${s.error?.code ?? s.error?.kind} (${s.error?.message ?? ''}); origin saw ${before.requests} requests, ${before.auth_challenges} challenges`)
    if (s.waiting !== 'credentials') throw new Error('a refused login did not wait for a login')
    await sleep(1500)
    const after = await scen.ask('stats basic')
    if (after.requests !== before.requests) throw new Error('the wrong login was sent again')
    await invoke('set_download_login', { id, login: { username: sc.user, password: sc.pass } })
    const done = await waitFor(id, (s) => s.state === 'completed', 60000, 'login given')
    await checkFile(done, sc, n)
    n.push('the right login, given to the waiting download, finished it')
    await invoke('remove_download', { id, deleteFile: true })
  })

  await scenario('cookie', async (n) => {
    const sc = scenarios.cookie
    const { s } = await simple('cookie', { cookie: sc.cookie })
    await checkFile(s, sc, n)
    const st = await scen.ask('stats cookie')
    n.push(`${st.requests} requests, ${st.ranged} ranged, all carried the cookie (origin refuses otherwise)`)
  })

  await scenario('redirect', async (n) => {
    const { s, sc } = await simple('redirect')
    await checkFile(s, sc, n)
    const st = await scen.ask('stats redirect-target')
    n.push(`target served ${st.requests} requests (${st.ranged} ranged)`)
  })

  for (const kind of ['http', 'socks5']) {
    await scenario(`proxy ${kind}`, async (n) => {
      const p = scenarios.proxy
      const [host, port] = p[kind].split(':')
      await invoke('set_proxy', { proxy: { kind, host, port: Number(port), username: p.user, password: p.pass } })
      const before = await scen.ask('stats proxy')
      const sc = scenarios.known
      const id = await invoke('create_download', { request: request(sc.url, dirFor(`proxy-${kind}`)) })
      const s = await waitFor(id, done, 120000, `proxy ${kind}`)
      await checkFile(s, sc, n)
      const after = await scen.ask('stats proxy')
      const k = `${kind}_clients`
      n.push(`${after[k] - before[k]} proxy connections`)
      await invoke('set_proxy', { proxy: null })
      if (after[k] - before[k] < 1) throw new Error('the download did not go through the proxy')
    })
  }

  await scenario('large offsets (5 GiB)', async (n) => {
    const end = Date.now() + 180000
    while (!scenarios.large.sha256 && Date.now() < end) await sleep(1000)
    const sc = scenarios.large
    const id = await invoke('create_download', { request: request(sc.url, dirFor('large'), { expected_sha256: sc.sha256 }) })
    const mid = await waitFor(id, (s) => s.downloaded_bytes > 4.3 * 2 ** 30 || done(s), 600000, 'large progress')
    if (!done(mid)) {
      await invoke('pause_download', { id })
      await waitFor(id, (s) => s.state === 'paused', 20000, 'large pause')
      n.push(`paused past 4 GiB at ${mid.downloaded_bytes} B`)
      await invoke('resume_download', { id })
    }
    const s = await waitFor(id, done, 600000, 'large')
    await checkFile(s, sc, n)
    fs.rmSync(s.destination, { force: true })
  })

  await scenario('ftp', async (n) => {
    const { s, sc } = await simple('ftp')
    await checkFile(s, sc, n)
    const st = await scen.ask('stats ftp')
    n.push(`REST offsets ${JSON.stringify(st.rest)} (the first data connection was dropped at 3 MiB)`)
  })

  if (scenarios.mms)
    await scenario('mms', async (n) => {
      const sc = scenarios.mms
      const id = await invoke('create_download', { request: request(sc.url, dirFor('mms')) })
      const s = await waitFor(id, done, 120000, 'mms')
      const size = fs.statSync(s.destination).size
      n.push(`${path.basename(s.destination)} ${size} B`)
      const st = await scen.ask('stats mms')
      n.push(`${st.requests} requests, ${st.plays} plays`)
      if (size < 10000) throw new Error('recording too small')
    })

  for (const [label, size, byMagnet] of [['torrent file', '6000000', false], ['magnet link', '5000000', true]])
  await scenario(label, async (n) => {
    if (!fs.existsSync(SEED_EXE)) throw new Error('qa_seed_torrent not built')
    const seedDir = path.join(WORK, `seed-${size}`)
    const seed = start(SEED_EXE, [seedDir, size, ...(byMagnet ? ['--tracker-on', HOST] : [])])
    const lines = readline.createInterface({ input: seed.stdout })
    const got = {}
    lines.on('line', (l) => {
      const m = l.match(/(magnet:\S+)/)
      if (m) got.magnet = m[1]
      const t = l.match(/^torrent file : (.+)$/)
      if (t) got.torrent = t[1].trim()
      const d = l.match(/^data\s+: (.+)$/)
      if (d) got.data = d[1].trim()
    })
    seed.stderr.on('data', () => {})
    const end = Date.now() + 60000
    while ((!got.magnet || !got.torrent) && Date.now() < end) await sleep(300)
    if (!got.torrent) throw new Error('seeder printed no .torrent')
    const id = await invoke('create_torrent_download', { create: { source: byMagnet ? { magnet: got.magnet } : { path: got.torrent }, files: null, destination_dir: dirFor(`torrent-${size}`), queue: null, category: null, route: null, start: true } })
    const s = await waitFor(id, done, 240000, 'torrent')
    // Seeding stops after completion by default.
    await sleep(3000)
    const after = await summary(id)
    n.push(`completed: ${s.downloaded_bytes} B; 3 s later phase ${after.torrent?.phase}, uploaded ${after.torrent?.uploaded_bytes ?? 0} B`)
    if (after.torrent?.phase === 'seeding') throw new Error('seeding by default')
    const files = execFileSync('cmd', ['/c', 'dir', '/s', '/b', '/a-d', dirFor(`torrent-${size}`)], { encoding: 'utf8' }).trim().split(/\r?\n/)
    const seeded = execFileSync('cmd', ['/c', 'dir', '/s', '/b', '/a-d', got.data], { encoding: 'utf8' }).trim().split(/\r?\n/)
    let compared = 0
    for (const f of files) {
      const twin = seeded.find((x) => path.basename(x) === path.basename(f))
      if (!twin) continue
      if ((await sha256File(twin)) !== (await sha256File(f))) throw new Error(`content differs: ${f}`)
      compared++
    }
    n.push(`${compared}/${files.length} files identical to the seed`)
    if (compared === 0) throw new Error('nothing to compare')
    seed.kill()
  })

  // A Progress window whose page is gone (it never loaded, or it crashed)
  // cannot close itself. The shell must close it when its download goes.
  await scenario('orphaned window', async (n) => {
    const sc = scenarios.resume
    const id = await invoke('create_download', { request: request(sc.url, dirFor('orphan')) })
    // What Download Now in the Add window does: watch it, so its Progress
    // window opens once it transfers.
    await invoke('lifecycle_watch', { id })
    await waitFor(id, (s) => s.state === 'downloading', 30000, 'orphan start')
    let target
    for (let i = 0; i < 40 && !target; i++) {
      const list = await (await fetch(`http://127.0.0.1:${PORT}/json/list`)).json()
      for (const t of list.filter((t) => t.type === 'page' && t.webSocketDebuggerUrl)) {
        const s = await connect(t.webSocketDebuggerUrl)
        try {
          // The download's Progress window: made for it (`progress-<id>`), or a pre-warmed spare
          // (`progress-s<n>`) it was given, whose page records the download it shows (native.ts).
          const w = await s.evaluate('({ label: window.__TAURI_INTERNALS__?.metadata?.currentWindow?.label, download: window.__VOLTGET_WINDOW__?.download ?? null })')
          if (w?.label === `progress-${id}` || (w?.label?.startsWith('progress-') && w.download === id)) {
            // Take its page away, as a failed load or a crashed renderer would.
            await s.send('Page.navigate', { url: 'about:blank' })
            target = t.id
          }
        } catch {}
        s.close()
        if (target) break
      }
      if (!target) await sleep(250)
    }
    if (!target) throw new Error('no Progress window opened')
    n.push('Progress window opened; its page replaced by about:blank')
    await invoke('remove_download', { id, deleteFile: true })
    for (let i = 0; i < 40; i++) {
      const list = await (await fetch(`http://127.0.0.1:${PORT}/json/list`)).json()
      if (!list.some((t) => t.id === target)) {
        n.push(`closed by the shell ${i * 250} ms after the download was removed`)
        return
      }
      await sleep(250)
    }
    throw new Error('the window outlived its download')
  })

  await scenario('many at once', async (n) => {
    const sc = scenarios.known
    const ids = []
    for (let i = 0; i < 20; i++) ids.push(await invoke('create_download', { request: request(sc.url, dirFor(`many/${i}`)) }))
    await sleep(4000)
    sampleResources('20 downloads running')
    const snap = await invoke('get_snapshot')
    const active = snap.downloads.filter((d) => ids.includes(d.id) && d.state === 'downloading').length
    const waiting = snap.downloads.filter((d) => ids.includes(d.id) && d.waiting).map((d) => d.waiting)
    n.push(`${active} downloading at once, ${waiting.length} waiting (${[...new Set(waiting)]})`)
    for (const id of ids) {
      const s = await waitFor(id, done, 300000, `many ${id}`)
      const h = await sha256File(s.destination)
      if (h !== sc.sha256) throw new Error(`many ${id}: sha256 mismatch`)
    }
    n.push('20/20 complete, sha256 ok')
  })

  // Soak: rounds of ten downloads, forgotten and deleted after each, with an
  // idle sample between rounds. Handles and memory must level off.
  const rounds = Number(argv.includes('--soak') ? argv[argv.indexOf('--soak') + 1] : 0)
  if (rounds)
    await scenario('soak', async (n) => {
      const sc = scenarios.known
      const idle = []
      for (let r = 1; r <= rounds; r++) {
        if (vite.exitCode !== null) throw new Error(`the dev server stopped before round ${r}`)
        const dir = dirFor(`soak/${r}`)
        const ids = []
        for (let i = 0; i < 10; i++) ids.push(await invoke('create_download', { request: request(sc.url, dir, { file_name: `soak-${r}-${i}.bin` }) }))
        for (const id of ids) {
          const s = await waitFor(id, done, 300000, `soak ${r}`)
          if ((await sha256File(s.destination)) !== sc.sha256) throw new Error(`soak ${r}: sha256 mismatch`)
        }
        await invoke('remove_completed')
        fs.rmSync(dir, { recursive: true, force: true })
        await sleep(10000)
        sampleResources(`soak round ${r} idle`)
        idle.push(resources[resources.length - 1])
      }
      const h = idle.map((x) => x.handles)
      const w = idle.map((x) => Math.round(x.priv / 2 ** 20))
      n.push(`${rounds * 10} downloads; idle handles by round ${h.join(' ')}; private MiB ${w.join(' ')}`)
    })

  // Settle, then compare with the idle sample after start.
  await invoke('remove_completed')
  await sleep(30000)
  sampleResources('idle at the end')

  // Idle for a while (retry ticker, schedules, update checks, the webview
  // left alone), sampling every two minutes. Nothing should grow.
  const idleMinutes = Number(argv.includes('--idle') ? argv[argv.indexOf('--idle') + 1] : 0)
  for (let m = 2; m <= idleMinutes; m += 2) {
    await sleep(120000)
    sampleResources(`idle +${m} min`)
  }

  // Nothing of the app's must have gone to the real app data.
  const snap = await invoke('get_snapshot')
  log(`jobs in the scratch store: ${snap.downloads.length}`)
  await stopApp(false)

  const pass = results.filter((r) => r.ok).length
  console.log(`\nfull-app QA: ${pass} passed, ${results.length - pass} failed`)
  fs.writeFileSync(path.join(HERE, 'results.json'), JSON.stringify({ host: HOST, results, resources, timings }, null, 2))
  for (const t of timings) log(`timing ${t.what}: ${t.ms} ms`)
  cleanup()
  process.exit(results.every((r) => r.ok) ? 0 : 1)
}

main().catch((e) => {
  console.error('ABORT', e)
  cleanup()
  process.exit(2)
})
