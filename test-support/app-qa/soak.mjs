// SPDX-License-Identifier: AGPL-3.0-only
// MP3 Phase 0: desktop soak + Progress-window lifecycle through the real app.
//
//   node soak.mjs --exe <VoltGet.exe> [--vite] [--rounds 60] [--mode plain|watched|nowindows]
//                 [--per 10] [--tag name] [--scen-exe <qa_scenarios.exe>] [--idle-minutes 60]
//
// plain:     create_download x per (bulk: no Progress window; completion
//            windows open, as in MP2's soak).
// watched:   every download is watched (lifecycle_watch), so its Progress
//            window opens: the spare-adoption path. Each must become visible
//            showing its own download, then completes into the completion
//            view; the harness closes them.
// nowindows: showProgressWindow/showCompletionWindow off: no download window
//            at all, isolating the Core + shell without WebViews.
// restart:   MP3 Phase N-OS-01. --rounds cycles of --per downloads of the
//            slow ranged scenario: quit the app gracefully mid-transfer,
//            start it again, resume, finish; hash, bytes sent, state.
// kill:      N-OS-02. The same with `taskkill /F` instead of a quit.
// storm:     N-OS-03. One download paused and resumed --rounds times, 0.5-3 s
//            apart, then cancelled and added again --per times; hash, bytes
//            counted, bytes sent, handles.
//
// Own work dir, CDP port and Vite port (5274), never the real app data.
import { spawn, execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import readline from 'node:readline'
import { fileURLToPath } from 'node:url'

const HERE = path.dirname(fileURLToPath(import.meta.url))
const REPO = path.resolve(HERE, '..', '..')
const DESKTOP = process.argv.includes('--desktop') ? process.argv[process.argv.indexOf('--desktop') + 1] : path.join(REPO, 'apps/desktop')
const SCEN_EXE = process.argv.includes('--scen-exe') ? process.argv[process.argv.indexOf('--scen-exe') + 1] : path.join(REPO, 'target/debug/examples/qa_scenarios.exe')
const argv = process.argv.slice(2)
const arg = (k, d) => (argv.includes(k) ? argv[argv.indexOf(k) + 1] : d)
const APP_EXE = arg('--exe')
const ROUNDS = Number(arg('--rounds', 60))
const PER = Number(arg('--per', 10))
const MODE = arg('--mode', 'plain')
const SPACE = Number(arg('--space', 2500))
const TAG = arg('--tag', `${MODE}-${ROUNDS}`)
const USE_VITE = argv.includes('--vite')
const IDLE_MIN = Number(arg('--idle-minutes', 0))
const DEBUG = !/release/i.test(APP_EXE ?? '')
const WORK = path.join(os.tmpdir(), `voltget-mp3-soak-${process.pid}`)
const DATA = path.join(WORK, 'appdata')
const OUT = path.join(WORK, 'downloads')
const PORT = 9474
const VITE_PORT = 5274
const CENSUS = path.join(HERE, 'handles.ps1')
// Results go to --out, never into the repository. The default is beside the
// work folder, which is emptied between rounds.
const RESULTS = arg('--out', path.join(os.tmpdir(), 'voltget-mp3-soak-results'))
const LOG = path.join(RESULTS, `soak-${TAG}.log`)
const JSONL = path.join(RESULTS, `soak-${TAG}.jsonl`)

const REAL = path.join(process.env.APPDATA, 'com.voltget.desktop')
if (path.resolve(DATA).toLowerCase().startsWith(path.resolve(REAL).toLowerCase())) throw new Error('refusing: real app data')
if (!APP_EXE || !fs.existsSync(APP_EXE)) throw new Error(`--exe ${APP_EXE} not found`)

const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
fs.mkdirSync(RESULTS, { recursive: true })
fs.writeFileSync(LOG, '')
fs.writeFileSync(JSONL, '')
const log = (...a) => {
  const l = `${new Date().toISOString().slice(11, 19)} ${a.join(' ')}`
  console.log(l)
  fs.appendFileSync(LOG, l + '\n')
}

function lanAddress() {
  for (const list of Object.values(os.networkInterfaces()))
    for (const a of list) if (a.family === 'IPv4' && !a.internal && !a.address.startsWith('169.254.')) return a.address
  throw new Error('no LAN address')
}
const HOST = lanAddress()

const children = []
function start(cmd, args, opts = {}) {
  const p = spawn(cmd, args, { stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true, ...opts })
  children.push(p)
  return p
}
function cleanup() {
  for (const c of children) try { execFileSync('taskkill', ['/F', '/T', '/PID', String(c.pid)], { stdio: 'ignore' }) } catch {}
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

let vite
async function startVite() {
  try {
    await fetch(`http://127.0.0.1:${VITE_PORT}/`)
    throw new Error(`port ${VITE_PORT} is already served`)
  } catch (e) {
    if (e.message.startsWith('port')) throw e
  }
  vite = start(process.execPath, [path.join(DESKTOP, 'node_modules', 'vite', 'bin', 'vite.js'), '--port', String(VITE_PORT), '--strictPort'], { cwd: DESKTOP })
  vite.stdout.on('data', () => {})
  vite.stderr.on('data', () => {})
  await waitHttp(`http://localhost:${VITE_PORT}/`, 60000)
}

let scen
const scenarios = {}
async function startScenarios() {
  scen = start(SCEN_EXE, ['--host', HOST])
  // Answers to `ask` come in order; a scenario line (a late `large` digest)
  // is never taken for one.
  const waiters = []
  readline.createInterface({ input: scen.stdout }).on('line', (l) => {
    let v
    try { v = JSON.parse(l) } catch { return }
    if (v.name && !v.error && !('requests' in v)) scenarios[v.name] = { ...(scenarios[v.name] || {}), ...v }
    else if (!v.ready) waiters.shift()?.(v)
  })
  scen.ask = (cmd) => new Promise((res) => { waiters.push(res); scen.stdin.write(cmd + '\n') })
  scen.stderr.on('data', () => {})
  const end = Date.now() + 30000
  while (!scenarios.known) {
    if (Date.now() > end) throw new Error('scenario origin did not start')
    await sleep(200)
  }
}

// â”€â”€ CDP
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
    ws.onclose = () => { for (const p of this.pending.values()) p.reject(new Error('closed')); this.pending.clear() }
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
  close() { try { this.ws.close() } catch {} }
}
async function connect(url) {
  const ws = new WebSocket(url)
  await new Promise((res, rej) => { ws.onopen = res; ws.onerror = rej })
  return new Session(ws)
}
const pages = async () => (await (await fetch(`http://127.0.0.1:${PORT}/json/list`)).json()).filter((t) => t.type === 'page' && t.webSocketDebuggerUrl)
let cdp
async function mainWindow(ms) {
  const end = Date.now() + ms
  while (Date.now() < end) {
    try {
      for (const t of await pages()) {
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
  const r = await cdp.evaluate(`window.__TAURI_INTERNALS__.invoke(${JSON.stringify(cmd)}, ${JSON.stringify(args)}).then(v => ({ ok: v === undefined ? null : v }), e => ({ err: e }))`)
  if ('err' in r) throw new Error(`${cmd}: ${JSON.stringify(r.err)}`)
  return r.ok
}
// Every page but the main one: its descriptor and whether it is on screen.
async function windowStates() {
  const out = []
  for (const t of await pages()) {
    let s
    try {
      s = await connect(t.webSocketDebuggerUrl)
      const v = await Promise.race([
        s.evaluate('(async () => { const raf = await Promise.race([new Promise((r) => requestAnimationFrame(() => r(true))), new Promise((r) => setTimeout(() => r(false), 1500))]); return JSON.stringify({ raf, label: window.__TAURI_INTERNALS__?.metadata?.currentWindow?.label ?? null, d: window.__VOLTGET_WINDOW__ ?? null, vis: document.visibilityState, spareFrame: !!document.querySelector(".pw-spare"), text: (document.body?.innerText || "").slice(0, 60) }) })()'),
        sleep(5000).then(() => null)
      ])
      if (v) {
        const x = JSON.parse(v)
        if (x.d) out.push(x)
      }
    } catch {} finally { s?.close() }
  }
  return out
}

// â”€â”€ app
let app
async function startApp() {
  fs.mkdirSync(DATA, { recursive: true })
  app = start(APP_EXE, [], {
    env: { ...process.env, VOLTGET_DEV_DATA: DATA, VOLTGET_DEV_NOTICES_IGNORE_QUIET: '1', VOLTGET_DEV_TRACE: '1', WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${PORT}` }
  })
  const appLog = fs.createWriteStream(path.join(WORK, 'app.log'), { flags: 'a' })
  app.stdout.pipe(appLog)
  app.stderr.pipe(appLog)
  await waitHttp(`http://127.0.0.1:${PORT}/json/version`, 90000)
  cdp = await mainWindow(90000)
}
async function stopApp() {
  if (!app) return
  try { cdp.evaluate("window.__TAURI_INTERNALS__.invoke('app_exit')").catch(() => {}) } catch {}
  cdp?.close()
  for (let i = 0; i < 100 && app.exitCode === null; i++) await sleep(100)
  if (app.exitCode === null) try { execFileSync('taskkill', ['/F', '/T', '/PID', String(app.pid)], { stdio: 'ignore' }) } catch {}
}

function census(pid) {
  try { return JSON.parse(execFileSync('powershell', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', CENSUS, '-ProcessId', String(pid)], { encoding: 'utf8' })) } catch (e) { return { error: e.message.split('\n')[0] } }
}
function proc(pid) {
  const ps = `$p = Get-Process -Id ${pid}; $tcp = @(Get-NetTCPConnection -OwningProcess ${pid} -ErrorAction SilentlyContinue).Count; $udp = @(Get-NetUDPEndpoint -OwningProcess ${pid} -ErrorAction SilentlyContinue).Count; ` +
    `$kids = @(Get-CimInstance Win32_Process -Filter "ParentProcessId=${pid}"); ` +
    `$wv = @(Get-CimInstance Win32_Process | Where-Object { $_.Name -eq 'msedgewebview2.exe' -and $_.CommandLine -like '*${DATA.replace(/'/g, "''")}*' }); ` +
    `$wvh = 0; foreach ($w in $wv) { try { $wvh += (Get-Process -Id $w.ProcessId).HandleCount } catch {} }; ` +
    `[pscustomobject]@{ priv = $p.PrivateMemorySize64; ws = $p.WorkingSet64; handles = $p.HandleCount; threads = $p.Threads.Count; cpu = [math]::Round($p.CPU, 2); tcp = $tcp; udp = $udp; kids = $kids.Count; wvProcs = $wv.Count; wvHandles = $wvh } | ConvertTo-Json -Compress`
  try { return JSON.parse(execFileSync('powershell', ['-NoProfile', '-Command', ps], { encoding: 'utf8' })) } catch (e) { return { error: e.message.split('\n')[0] } }
}

function sha256File(p) {
  return new Promise((res, rej) => {
    const h = createHash('sha256')
    fs.createReadStream(p).on('data', (d) => h.update(d)).on('end', () => res(h.digest('hex'))).on('error', rej)
  })
}
function request(url, dir, file_name) {
  return {
    url, destination_dir: dir, file_name, expected_sha256: null, cookie: null, referer: null,
    policy: { limit_bps: null, interfaces: { allowed: [], exclude_metered: false }, strict_resume: null, acceleration: null, use_metered: null, route: null },
    start_immediately: true, queue: null, category: null
  }
}
async function snapshotOf(id) {
  return (await invoke('get_snapshot')).downloads.find((d) => d.id === id)
}

// ── lifecycle cases (Phase 0.5)
const results = []
async function check(name, fn) {
  try {
    const note = await fn()
    results.push({ name, ok: true })
    log(`PASS ${name}${note ? ': ' + note : ''}`)
  } catch (e) {
    results.push({ name, ok: false })
    log(`FAIL ${name}: ${e.message}`)
  }
}
const windowsOf = async (id) => (await windowStates()).filter((x) => x.d.download === id)
// What Windows itself shows: the app's visible top-level windows' titles.
const visibleTitles = () => JSON.parse(execFileSync('powershell', ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', path.join(HERE, 'winlist.ps1'), '-ProcessId', String(app.pid)], { encoding: 'utf8' }) || '[]')
async function onScreen(id, file) {
  const w = await oneWindow(id, 'on screen')
  // The page names its window after its file once it knows the download.
  let titles = []
  for (let k = 0; k < 20; k++) {
    titles = [].concat(visibleTitles())
    if (titles.some((t) => t.includes(file))) return w
    await sleep(250)
  }
  throw new Error(`no visible window titled for ${file}: ${JSON.stringify(titles)}`)
}
const stamps = async (label) => (DEBUG ? await invoke('dev_window_trace', { label }).catch(() => null) : null)
async function oneWindow(id, what) {
  const w = await windowsOf(id)
  if (w.length !== 1 || w[0].spareFrame) throw new Error(`${what}: download ${id} windows ${JSON.stringify(w.map((x) => ({ label: x.label, empty: x.spareFrame, text: x.text })))}`)
  return w[0]
}
async function startWatched(sc, dir, name) {
  const r = await cdp.evaluate(`(async () => { const inv = window.__TAURI_INTERNALS__.invoke; const id = await inv('create_download', { request: ${JSON.stringify(request(sc.url, dir, name))} }); await inv('lifecycle_watch', { id }); return id })().then(v => ({ ok: v }), e => ({ err: String(e) }))`)
  if (r.err) throw new Error(r.err)
  return r.ok
}
async function waitState(id, states, ms = 120000) {
  const end = Date.now() + ms
  let s
  while (Date.now() < end) {
    s = await snapshotOf(id)
    if (s && states.includes(s.state)) return s
    await sleep(200)
  }
  throw new Error(`download ${id} never reached ${states} (is ${s?.state})`)
}
async function evalIn(label, expr) {
  for (const t of await pages()) {
    const s = await connect(t.webSocketDebuggerUrl)
    try {
      if ((await s.evaluate('window.__TAURI_INTERNALS__?.metadata?.currentWindow?.label')) === label) return await s.evaluate(expr)
    } finally { s.close() }
  }
  throw new Error(`no window ${label}`)
}
const readySpare = async () => {
  const end = Date.now() + 20000
  while (Date.now() < end) {
    if ((await windowStates()).some((x) => x.d.spare && x.d.download === null && x.spareFrame)) return await sleep(1500)
    await sleep(500)
  }
  throw new Error('no spare made')
}

async function cases() {
  const slow = scenarios.resume // 48 MiB, ranged, slow
  const one = scenarios.noranges // 16 MiB, one connection, ~8 s
  const dir = path.join(OUT, 'cases')
  fs.mkdirSync(dir, { recursive: true })
  let n = 0
  const name = () => `case-${++n}.bin`

  // Something wants a spare (a transfer); then the first window takes it.
  const warm = await startWatched(one, dir, name())
  await check('first Progress window (no spare yet)', async () => (await oneWindow(warm, 'first')).label)
  await readySpare()

  await check('a spare taken by a download shows that download, and only it', async () => {
    const file = name()
    const id = await startWatched(one, dir, file)
    await sleep(1500)
    const w = await onScreen(id, file)
    if (!/^progress-s/.test(w.label)) throw new Error(`not a former spare: ${w.label}`)
    if (w.spareFrame || !w.text.includes(file)) throw new Error(`the page does not show ${file}: ${w.text}`)
    const st = await stamps(w.label)
    if (DEBUG && !(st && ['spare', 'ready', 'open', 'adopted'].every((k) => k in st) && st.spare <= st.ready && st.ready <= st.open && st.open <= st.adopted)) throw new Error(`lifecycle stamps ${JSON.stringify(st)}`)
    // Still alive and on the same download a little later.
    await sleep(1500)
    const again = await onScreen(id, file)
    if (again.label !== w.label) throw new Error(`window changed ${w.label} -> ${again.label}`)
    return `${w.label}${st ? ' spare→ready→open→adopted ' + JSON.stringify(Object.fromEntries(Object.entries(st).map(([k, v]) => [k, Math.round(v - st.spare)]))) : ''}; visible "${visibleTitles().find((t) => t.includes(file))}"`
  })

  await readySpare()
  await check('several started at once: one window each, none empty, none shared', async () => {
    const r = await cdp.evaluate(`(async () => { const inv = window.__TAURI_INTERNALS__.invoke; const ids = []; for (const f of ${JSON.stringify([name(), name(), name(), name()])}) { const id = await inv('create_download', { request: { ...${JSON.stringify(request(one.url, dir, 'x'))}, file_name: f } }); await inv('lifecycle_watch', { id }); ids.push(id) } return ids })()`)
    await sleep(2000)
    const labels = []
    for (const id of r) {
      const st = (await snapshotOf(id)).state
      if (st === 'queued') { if ((await windowsOf(id)).length) throw new Error(`queued ${id} has a window`); labels.push(`(${id} queued, no window yet)`); continue }
      labels.push((await oneWindow(id, `concurrent (${st})`)).label)
    }
    if (new Set(labels).size !== r.length) throw new Error(`shared windows ${labels}`)
    return labels.join(' ')
  })

  await readySpare()
  await check('pause and resume keep the same window on the same download', async () => {
    const id = await startWatched(slow, dir, name())
    await waitState(id, ['downloading'])
    const before = (await oneWindow(id, 'running')).label
    await invoke('pause_download', { id })
    await waitState(id, ['paused'])
    await sleep(800)
    const paused = (await oneWindow(id, 'paused')).label
    await invoke('resume_download', { id })
    await waitState(id, ['downloading', 'probing'])
    await sleep(800)
    const resumed = (await oneWindow(id, 'resumed')).label
    if (new Set([before, paused, resumed]).size !== 1) throw new Error(`window changed ${before} ${paused} ${resumed}`)
    await invoke('cancel_download', { id })
    return before
  })

  await sleep(3500)
  await readySpare()
  await check('cancel: the window says so and closes; the next download gets its own window', async () => {
    const id = await startWatched(slow, dir, name())
    await waitState(id, ['downloading'])
    const w = await oneWindow(id, 'running')
    await invoke('cancel_download', { id })
    await waitState(id, ['cancelled'])
    await sleep(3500)
    if ((await windowsOf(id)).length) throw new Error('the cancelled download still has a window')
    await readySpare()
    const next = await startWatched(one, dir, name())
    await sleep(1500)
    return `${w.label} closed; next ${(await oneWindow(next, 'next')).label}`
  })

  await readySpare()
  await check('completion: the same window becomes the completion view', async () => {
    const id = await startWatched(one, dir, name())
    await sleep(1500)
    const w = await oneWindow(id, 'running')
    await waitState(id, ['completed'])
    await sleep(1200)
    const after = await oneWindow(id, 'completed')
    if (after.label !== w.label) throw new Error(`window changed ${w.label} -> ${after.label}`)
    if (!/Download complete/.test(after.text)) throw new Error(`not the completion view: ${after.text}`)
    return w.label
  })

  await readySpare()
  await check('closing a Progress window closes only the view; completion opens one window', async () => {
    const id = await startWatched(one, dir, name())
    await sleep(1500)
    const w = await oneWindow(id, 'running')
    await evalIn(w.label, "window.__TAURI_INTERNALS__.invoke('plugin:window|close', { label: window.__TAURI_INTERNALS__.metadata.currentWindow.label }).catch(String)").catch((e) => { if (e.message !== 'closed') throw e })
    await sleep(1000)
    if ((await windowsOf(id)).length) throw new Error('window still open')
    const s = await snapshotOf(id)
    if (!['downloading', 'probing', 'completed'].includes(s.state)) throw new Error(`download ${s.state} after closing its window`)
    await waitState(id, ['completed'])
    await sleep(2000)
    const c = await oneWindow(id, 'completion')
    return `${w.label} closed while ${s.state}; completion ${c.label}`
  })

  await check('restart: after the app restarts, a spare is made and taken again', async () => {
    await stopApp()
    await sleep(2000)
    await startApp()
    const a = await startWatched(one, dir, name())
    await sleep(1500)
    await oneWindow(a, 'first after restart')
    await readySpare()
    const b = await startWatched(one, dir, name())
    await sleep(1500)
    const w = await oneWindow(b, 'adopted after restart')
    if (!/^progress-s/.test(w.label)) throw new Error(`not a former spare: ${w.label}`)
    return w.label
  })

  const failed = results.filter((r) => !r.ok).length
  log(`cases: ${results.length - failed} passed, ${failed} failed`)
  return failed
}

// ── visual: the Progress window's percentage, V and range bar agree
async function pageOf(pred) {
  for (const t of await pages()) {
    const s = await connect(t.webSocketDebuggerUrl)
    try { if (await s.evaluate(pred)) return s } catch {}
    s.close()
  }
  return null
}
async function shot(sess, file) {
  const r = await sess.send('Page.captureScreenshot', { format: 'png' })
  fs.writeFileSync(path.join(HERE, 'shots-mp3', file), Buffer.from(r.data, 'base64'))
}
async function visual() {
  fs.mkdirSync(path.join(HERE, 'shots-mp3'), { recursive: true })
  const sc = scenarios.resume // 48 MiB, ranged, 1 MiB/s a connection
  const dir = path.join(OUT, 'visual')
  fs.mkdirSync(dir, { recursive: true })
  const probe = `(() => {
    const pct = document.querySelector('.pw-pct')?.textContent ?? null
    const v = document.querySelector('.pw-volt')
    const fill = v ? Number(v.getAttribute('data-fill')) : null
    const segs = [...document.querySelectorAll('.seg-window .s')]
    const area = segs.length ? segs.reduce((a, s) => a + (s.classList.contains('full') ? 1 : s.classList.contains('part') ? parseFloat(s.style.getPropertyValue('--f')) / 100 : 0), 0) / segs.length : null
    const live = segs.filter((s) => s.classList.contains('live')).length
    const liveFilled = segs.filter((s) => s.classList.contains('live') && getComputedStyle(s).backgroundColor === getComputedStyle(document.querySelector('.seg-window .s.full') ?? s).backgroundColor && !s.classList.contains('full') && !s.classList.contains('part')).length
    return JSON.stringify({ pct, fill, area, segs: segs.length, live, liveFilled })
  })()`
  for (const theme of ['dark', 'light']) {
    await invoke('ui_prefs_set', { patch: { theme } })
    await sleep(800)
    const id = await startWatched(sc, dir, `visual-${theme}.bin`)
    let w = null
    for (let k = 0; k < 40 && !w; k++) { w = await pageOf(`window.__VOLTGET_WINDOW__?.download === ${id} && !!document.querySelector('.pw-volt')`); if (!w) await sleep(250) }
    if (!w) throw new Error('no Progress window')
    const main = await pageOf("!!document.querySelector('.sidebar')")
    for (const at of [1200, 2400, 3600]) {
      await sleep(at === 1200 ? 1200 : 1200)
      const p = JSON.parse(await w.evaluate(probe))
      const s = await snapshotOf(id)
      const core = s.total_bytes ? s.downloaded_bytes / s.total_bytes : null
      const ok = p.fill !== null && core !== null && Math.abs(p.fill - core) < 0.06 && (p.area === null || Math.abs(p.area - p.fill) < 0.03) && p.liveFilled === 0
      log(`${ok ? 'PASS' : 'FAIL'} ${theme} t+${at}ms: percent ${p.pct}, V fill ${p.fill?.toFixed(3)}, bar area ${p.area?.toFixed(3)} (${p.segs} segments, ${p.live} live, ${p.liveFilled} live drawn as committed), Core ${core?.toFixed(3)} (state ${s.state})`)
      await shot(w, `progress-${theme}-${at}.png`)
      if (main) await shot(main, `main-${theme}-${at}.png`)
    }
    // Finished: the same window is the completion view, the main row 100 %.
    for (let k = 0; k < 120; k++) { const s = await snapshotOf(id); if (s?.state === 'completed') break; await sleep(250) }
    await sleep(1500)
    if (main) await shot(main, `main-${theme}-done.png`)
    w.close()
    main?.close()
    await invoke('remove_completed')
    for (const x of await windowStates()) if (x.d.download === id && x.label) await invoke('plugin:window|close', { label: x.label }).catch(() => {})
    await sleep(1000)
  }
}

// ── probe: which action leaves kernel objects behind
async function probe() {
  const N = Number(arg('--n', 20))
  const types = ['Semaphore', 'Event', 'Thread', 'Process', 'total']
  const count = () => {
    const c = census(app.pid)
    return Object.fromEntries(types.map((t) => [t, t === 'total' ? c.total : c.types?.[t] ?? 0]))
  }
  const settle = async () => { await sleep(4000) }
  const measure = async (name, action) => {
    await settle()
    const a = count()
    for (let i = 0; i < N; i++) await action(i)
    await settle()
    await sleep(4000)
    const b = count()
    const per = Object.fromEntries(types.map((t) => [t, ((b[t] - a[t]) / N).toFixed(2)]))
    log(`PROBE ${name} x${N}: per action ${JSON.stringify(per)} (before ${JSON.stringify(a)})`)
  }
  const sc = scenarios.known
  const dir = path.join(OUT, 'probe')
  fs.mkdirSync(dir, { recursive: true })
  const closeWin = async (label) => {
    await invoke('plugin:window|close', { label }).catch(() => {})
  }
  await measure('idle (nothing)', async () => { await sleep(1000) })
  await measure('a desktop notice (toast when registered), same id', async () => {
    await invoke('notice_show', { notice: { id: 'mp3-probe', title: 'VoltGet probe', body: 'test', detail: '', kind: 'info', actions: [], timeout_ms: null } })
    await sleep(500)
  })
  await measure('a desktop notice, a new id each time', async (i) => {
    await invoke('notice_show', { notice: { id: `mp3-probe-${i}`, title: 'VoltGet probe', body: 'test', detail: '', kind: 'info', actions: [], timeout_ms: null } })
    await sleep(500)
  })
  if (argv.includes('--only-notices')) return
  await measure('open and close the About window', async () => {
    await invoke('open_window', { request: { kind: 'about', title: 'About', download: null, args: null } })
    await sleep(1500)
    await closeWin('about')
    await sleep(800)
  })
  await invoke('ui_prefs_set', { patch: { showProgressWindow: false, showCompletionWindow: false } })
  await measure('a download with no window (windows off)', async (i) => {
    const id = await invoke('create_download', { request: request(sc.url, dir, `p-${i}.bin`) })
    for (let k = 0; k < 600; k++) { const s = await snapshotOf(id); if (s?.state === 'completed') break; await sleep(100) }
    await invoke('remove_completed')
  })
  await invoke('ui_prefs_set', { patch: { showProgressWindow: true, showCompletionWindow: true } })
  await measure('a download whose completion window opens, then is dismissed', async (i) => {
    const id = await invoke('create_download', { request: request(sc.url, dir, `c-${i}.bin`) })
    for (let k = 0; k < 600; k++) { const s = await snapshotOf(id); if (s?.state === 'completed') break; await sleep(100) }
    await sleep(1500)
    await closeWin(`progress-${id}`)
    for (const w of await windowStates()) if (w.d.download === id && w.label) await closeWin(w.label)
    await sleep(500)
    await invoke('remove_completed')
  })
}

// ── options: the HTTP/3 toggle (MP3 Phase D) in the real app
async function optionsCheck() {
  fs.mkdirSync(path.join(HERE, 'shots-mp3'), { recursive: true })
  let failed = 0
  const http3 = async () => (await invoke('get_snapshot')).settings.http3 ?? false
  for (const [theme, language] of [['dark', 'en'], ['light', 'en'], ['dark', 'ar']]) {
    await invoke('ui_prefs_set', { patch: { theme, language, detailLevel: 'advanced' } })
    await sleep(800)
    await invoke('open_window', { request: { kind: 'options', title: 'Options', download: null, args: { focus: 'connections' } } })
    let w = null
    for (let k = 0; k < 40 && !w; k++) { w = await pageOf("!!document.querySelector('input[type=checkbox]') && /HTTP\\/3/.test(document.body.innerText)"); if (!w) await sleep(250) }
    if (!w) { log(`FAIL ${theme}/${language}: no Options window with the HTTP/3 toggle`); failed++; continue }
    const find = `[...document.querySelectorAll('label.check-row')].find((l) => /HTTP\\/3/.test(l.textContent))`
    const state = async () => JSON.parse(await w.evaluate(`(() => { const l = ${find}; const b = l?.querySelector('input'); l?.scrollIntoView({ block: 'center' }); return JSON.stringify({ found: !!b, checked: b?.checked ?? null, label: l?.textContent ?? null, dir: document.documentElement.dir, help: l?.nextElementSibling?.textContent ?? null }) })()`))
    const s0 = await state()
    await sleep(300)
    await shot(w, `options-http3-${theme}-${language}-off.png`)
    const core0 = await http3()
    await w.evaluate(`(${find})?.querySelector('input')?.click()`)
    await sleep(800)
    const s1 = await state()
    const core1 = await http3()
    await shot(w, `options-http3-${theme}-${language}-on.png`)
    // Off again from the keyboard: focus and Space.
    await w.evaluate(`(${find})?.querySelector('input')?.focus()`)
    await w.send('Input.dispatchKeyEvent', { type: 'keyDown', key: ' ', code: 'Space', windowsVirtualKeyCode: 32 })
    await w.send('Input.dispatchKeyEvent', { type: 'keyUp', key: ' ', code: 'Space', windowsVirtualKeyCode: 32 })
    await sleep(800)
    const s2 = await state()
    const core2 = await http3()
    const ok = s0.found && s0.checked === false && core0 === false && s1.checked === true && core1 === true && s2.checked === false && core2 === false
    if (!ok) failed++
    log(`${ok ? 'PASS' : 'FAIL'} ${theme}/${language} (dir ${s0.dir}): off ${s0.checked}/${core0} -> click ${s1.checked}/${core1} -> Space ${s2.checked}/${core2}; label "${s0.label}"; help "${s0.help}"`)
    await invoke('plugin:window|close', { label: 'options' }).catch(() => {})
    await sleep(800)
  }
  await invoke('ui_prefs_set', { patch: { language: 'en', theme: 'dark' } })
  return failed
}

// ── N-OS-01 / N-OS-02 / N-OS-03 (MP3 Phase N)
const MIB = 1024 * 1024
async function progressed(id, bytes, ms = 120000) {
  const end = Date.now() + ms
  let s
  while (Date.now() < end) {
    s = await snapshotOf(id)
    if (s && s.downloaded_bytes >= bytes) return s
    if (s && ['failed', 'cancelled', 'completed'].includes(s.state)) throw new Error(`download ${id} ${s.state} before ${bytes} B`)
    await sleep(100)
  }
  throw new Error(`download ${id} never reached ${bytes} B (at ${s?.downloaded_bytes})`)
}
async function finished(id, sc, label) {
  const s = await waitState(id, ['completed', 'failed', 'cancelled'], 600000)
  if (s.state !== 'completed') throw new Error(`${label}: ${id} ${s.state} ${JSON.stringify(s.error)}`)
  if (s.downloaded_bytes !== sc.size) throw new Error(`${label}: ${id} counts ${s.downloaded_bytes} of ${sc.size}`)
  if ((await sha256File(s.destination)) !== sc.sha256) throw new Error(`${label}: ${id} sha256 mismatch`)
  return s
}

// Quit (or kill) mid-transfer, start again, resume, finish. What a cycle
// lost is what the app counted before the stop and no longer counts after.
async function restarts(hard) {
  const sc = scenarios.resume
  let failed = 0
  // All of a cycle's downloads at once: the main queue runs 4 by default,
  // and the rest would wait their turn and finish before the stop.
  await invoke('set_max_active_downloads', { max: Math.max(PER, 8) })
  await invoke('set_queue_max_active', { id: 1, maxActive: PER })
  for (let c = 1; c <= ROUNDS; c++) {
    try {
      const dir = path.join(OUT, `c${c}`)
      fs.mkdirSync(dir, { recursive: true })
      const sent0 = (await scen.ask('stats resume')).sent
      const ids = []
      for (let i = 0; i < PER; i++) ids.push(await invoke('create_download', { request: request(sc.url, dir, `cycle-${c}-${i}.bin`) }))
      // Held to 2 MiB/s each until the stop, so the stop lands mid-transfer:
      // unlimited, the release build finished the rest of the file while
      // the app was still quitting.
      for (const id of ids) await invoke('set_download_limit', { id, bytesPerSec: 2 * MIB })
      // Somewhere in the middle, different each cycle.
      const at = (4 + ((c * 7) % 13)) * MIB
      for (const id of ids) await progressed(id, at)
      const before = {}
      const atStop = []
      for (const id of ids) {
        const s = await snapshotOf(id)
        before[id] = s.downloaded_bytes
        atStop.push(`${s.state}:${(s.downloaded_bytes / MIB).toFixed(1)}`)
      }
      log(`cycle ${c} at the stop: ${atStop.join(' ')}`)
      const t0 = Date.now()
      if (hard) {
        try { execFileSync('taskkill', ['/F', '/T', '/PID', String(app.pid)], { stdio: 'ignore' }) } catch {}
        cdp?.close()
        for (let i = 0; i < 100 && app.exitCode === null; i++) await sleep(100)
      } else await stopApp()
      await startApp()
      // Every download as the restarted app restored it, before anything
      // is asked of it; then the paused ones resumed, then the caps lifted.
      const back = []
      for (const id of ids) {
        const s = await snapshotOf(id)
        if (!s) throw new Error(`download ${id} lost across the restart`)
        if (s.downloaded_bytes > sc.size) throw new Error(`${id} counts ${s.downloaded_bytes} > ${sc.size}`)
        back.push({ id, state: s.state, before: before[id], after: s.downloaded_bytes })
      }
      log(`cycle ${c} restored: ${back.map((b) => `${b.state}:${(b.after / MIB).toFixed(1)}`).join(' ')}`)
      for (const b of back) if (b.state === 'paused') await invoke('resume_download', { id: b.id })
      for (const id of ids) await invoke('set_download_limit', { id, bytesPerSec: null })
      const gap = Date.now() - t0
      for (const id of ids) await finished(id, sc, `cycle ${c}`)
      const sent = (await scen.ask('stats resume')).sent - sent0
      const extra = sent - PER * sc.size
      const lost = back.reduce((a, b) => a + Math.max(0, b.before - b.after), 0)
      const row = { cycle: c, hard, gap, states: back.map((b) => b.state), lost, extra, ...proc(app.pid) }
      fs.appendFileSync(JSONL, JSON.stringify(row) + '\n')
      log(`PASS cycle ${c}: restored ${row.states.join(',')} after ${gap} ms; counted-then-lost ${(lost / MIB).toFixed(2)} MiB; sent ${(extra / MIB).toFixed(2)} MiB beyond ${PER} x ${sc.size}; handles ${row.handles}, tcp ${row.tcp}, udp ${row.udp}`)
      await invoke('remove_completed')
      fs.rmSync(dir, { recursive: true, force: true })
    } catch (e) {
      failed++
      log(`FAIL cycle ${c}: ${e.message}`)
    }
  }
  return failed
}

// Pause and resume, again and again, then cancel and add again.
async function storm() {
  const sc = scenarios.resume
  const dir = path.join(OUT, 'storm')
  fs.mkdirSync(dir, { recursive: true })
  let failed = 0
  const sent0 = (await scen.ask('stats resume')).sent
  const id = await invoke('create_download', { request: request(sc.url, dir, 'storm.bin') })
  // Slow enough to outlast the storm.
  await invoke('set_download_limit', { id, bytesPerSec: 96 * 1024 })
  let rnd = 0x2545f491
  const next = () => ((rnd = (Math.imul(rnd, 1103515245) + 12345) >>> 0) % 2500) + 500
  for (let i = 1; i <= ROUNDS; i++) {
    await invoke('pause_download', { id })
    await sleep(next())
    await invoke('resume_download', { id })
    await sleep(next())
    if (i % 20 === 0) {
      const s = await snapshotOf(id)
      const row = { storm: i, state: s.state, counted: s.downloaded_bytes, ...proc(app.pid), census: census(app.pid) }
      fs.appendFileSync(JSONL, JSON.stringify(row) + '\n')
      log(`storm ${i}: ${s.state} at ${(s.downloaded_bytes / MIB).toFixed(2)} MiB; handles ${row.handles}, threads ${row.threads}, tcp ${row.tcp}`)
      if (s.downloaded_bytes > sc.size) { failed++; log(`FAIL storm ${i}: counts ${s.downloaded_bytes} > ${sc.size}`) }
    }
  }
  await invoke('set_download_limit', { id, bytesPerSec: null })
  try {
    await finished(id, sc, 'storm')
    const extra = (await scen.ask('stats resume')).sent - sent0 - sc.size
    log(`PASS storm: ${ROUNDS} pause/resume pairs; exact; sent ${(extra / MIB).toFixed(2)} MiB beyond the file`)
  } catch (e) {
    failed++
    log(`FAIL storm: ${e.message}`)
  }
  await invoke('remove_completed')
  // Cancel and add again: each new download of the same name stands alone.
  for (let k = 1; k <= PER; k++) {
    try {
      const a = await invoke('create_download', { request: request(sc.url, dir, `again-${k}.bin`) })
      await progressed(a, 2 * MIB)
      await invoke('cancel_download', { id: a })
      await waitState(a, ['cancelled'], 30000)
      await invoke('remove_download', { id: a, deleteFile: true })
      const b = await invoke('create_download', { request: request(sc.url, dir, `again-${k}.bin`) })
      await finished(b, sc, `again ${k}`)
      await invoke('remove_completed')
    } catch (e) {
      failed++
      log(`FAIL again ${k}: ${e.message}`)
    }
  }
  const row = { storm: 'end', ...proc(app.pid), census: census(app.pid) }
  fs.appendFileSync(JSONL, JSON.stringify(row) + '\n')
  log(`storm end: handles ${row.handles}, threads ${row.threads}, priv ${(row.priv / MIB).toFixed(1)} MiB, tcp ${row.tcp}, udp ${row.udp}`)
  return failed
}

async function main() {
  fs.rmSync(WORK, { recursive: true, force: true })
  fs.mkdirSync(OUT, { recursive: true })
  log(`mode ${MODE}, rounds ${ROUNDS} x ${PER}, exe ${APP_EXE}, vite ${USE_VITE}, LAN ${HOST}, work ${WORK}`)
  if (USE_VITE) await startVite()
  await startScenarios()
  await startApp()
  if (MODE === 'nowindows') {
    await invoke('ui_prefs_set', { patch: { showProgressWindow: false, showCompletionWindow: false } })
  }
  await sleep(8000)
  if (MODE === 'options') {
    const failed = await optionsCheck()
    await stopApp()
    cleanup()
    fs.rmSync(WORK, { recursive: true, force: true })
    process.exit(failed ? 1 : 0)
  }
  if (MODE === 'visual') {
    await visual()
    await stopApp()
    cleanup()
    fs.rmSync(WORK, { recursive: true, force: true })
    process.exit(0)
  }
  if (MODE === 'probe') {
    await probe()
    await stopApp()
    cleanup()
    fs.rmSync(WORK, { recursive: true, force: true })
    process.exit(0)
  }
  if (MODE === 'restart' || MODE === 'kill' || MODE === 'storm') {
    const base = { round: 0, ...proc(app.pid), census: census(app.pid) }
    fs.appendFileSync(JSONL, JSON.stringify(base) + '\n')
    log(`start: handles ${base.handles}, threads ${base.threads}, priv ${(base.priv / 2 ** 20).toFixed(1)} MiB, tcp ${base.tcp}, udp ${base.udp}`)
    const failed = MODE === 'storm' ? await storm() : await restarts(MODE === 'kill')
    log(`${MODE}: ${failed} failed`)
    await stopApp()
    cleanup()
    fs.rmSync(WORK, { recursive: true, force: true })
    process.exit(failed ? 1 : 0)
  }
  if (MODE === 'cases') {
    const failed = await cases()
    await stopApp()
    cleanup()
    fs.rmSync(WORK, { recursive: true, force: true })
    process.exit(failed ? 1 : 0)
  }
  const base ={ round: 0, ...proc(app.pid), census: census(app.pid) }
  fs.appendFileSync(JSONL, JSON.stringify(base) + '\n')
  log(`start: handles ${base.handles}, threads ${base.threads}, priv ${(base.priv / 2 ** 20).toFixed(1)} MiB, webview procs ${base.wvProcs} (${base.wvHandles} handles)`)
  const sc = scenarios[arg('--scenario', 'known')]
  let lifecycleFailures = 0
  let windowsSeen = 0
  let adopted = 0
  let midOk = 0
  for (let r = 1; r <= ROUNDS; r++) {
    if (vite && vite.exitCode !== null) throw new Error('vite stopped')
    const dir = path.join(OUT, `r${r}`)
    fs.mkdirSync(dir, { recursive: true })
    const ids = []
    for (let i = 0; i < PER; i++) {
      if (MODE === 'watched') {
        // As Add Download does it: create, then watch, in one page, with no
        // round trip between (a spare is ready by now: one per download).
        await sleep(SPACE)
        const r2 = await cdp.evaluate(`(async () => { const inv = window.__TAURI_INTERNALS__.invoke; const id = await inv('create_download', { request: ${JSON.stringify(request(sc.url, dir, `soak-${r}-${i}.bin`))} }); await inv('lifecycle_watch', { id }); return id })().then(v => ({ ok: v }), e => ({ err: String(e) }))`)
        if (r2.err) throw new Error(r2.err)
        ids.push(r2.ok)
        // While it transfers: its own window, on screen, showing it.
        await sleep(1500)
        const mid = (await windowStates()).filter((x) => x.d.download === r2.ok)
        const st = (await snapshotOf(r2.ok))?.state
        if (!(mid.length === 1 && !mid[0].spareFrame)) {
          lifecycleFailures++
          log(`MID round ${r} download ${r2.ok} (${st}): ${JSON.stringify(mid.map((x) => ({ label: x.label, empty: x.spareFrame })))}`)
        } else midOk++
      } else ids.push(await invoke('create_download', { request: request(sc.url, dir, `soak-${r}-${i}.bin`) }))
    }
    for (const id of ids) {
      const end = Date.now() + 300000
      let s
      while (Date.now() < end) {
        s = await snapshotOf(id)
        if (s?.state === 'completed') break
        if (s && (s.state === 'failed' || s.state === 'cancelled')) throw new Error(`round ${r}: ${id} ${s.state}`)
        await sleep(200)
      }
      if (s?.state !== 'completed') throw new Error(`round ${r}: ${id} timed out in ${s?.state}`)
      if ((await sha256File(s.destination)) !== sc.sha256) throw new Error(`round ${r}: sha256 mismatch`)
    }
    let ws = []
    if (MODE === 'watched') {
      // Every watched download's window must be on screen showing it: never
      // a missing window, an empty spare frame or another download.
      await sleep(1500)
      ws = await windowStates()
      for (const id of ids) {
        const w = ws.filter((x) => x.d.download === id)
        const ok = w.length === 1 && w[0].vis === 'visible' && !w[0].spareFrame
        if (!ok) {
          lifecycleFailures++
          log(`LIFECYCLE round ${r} download ${id}: ${JSON.stringify(w)}`)
        }
      }
      windowsSeen += ws.filter((x) => x.d.download !== null).length
      adopted += ws.filter((x) => x.d.download !== null && /^progress-s/.test(x.label ?? '')).length
      log(`round ${r} windows: ${ws.map((x) => `[${x.label}] ${x.d.download}${x.spareFrame ? ' EMPTY' : ''} raf=${x.raf}`).join(' ')}`)
      for (const x of ws.filter((x) => /^progress-s/.test(x.label ?? ''))) log(`trace ${x.label}: ${JSON.stringify(await invoke('dev_window_trace', { label: x.label }).catch((e) => e.message))}`)
    }
    await invoke('remove_completed')
    fs.rmSync(dir, { recursive: true, force: true })
    await sleep(8000)
    const after = await windowStates().catch(() => [])
    const row = { round: r, ...proc(app.pid), census: census(app.pid), windows: after.map((x) => ({ k: x.d.kind, d: x.d.download, spare: !!x.d.spare, vis: x.vis })) }
    fs.appendFileSync(JSONL, JSON.stringify(row) + '\n')
    log(`round ${r}: handles ${row.handles} (Î” ${row.handles - base.handles}), threads ${row.threads}, priv ${(row.priv / 2 ** 20).toFixed(1)} MiB, tcp ${row.tcp}, wv ${row.wvProcs}/${row.wvHandles}h, windows after: ${row.windows.map((w) => `${w.k}${w.spare ? '(spare)' : ''}:${w.d}:${w.vis}`).join(' ') || 'none'}`)
  }
  log(`lifecycle failures: ${lifecycleFailures}; download windows seen on screen: ${windowsSeen}, of them former spares: ${adopted}; checked while transferring: ${midOk} ok`)
  // Idle tail: does the count settle? With --idle-minutes (N-RES-02), a
  // sample every 2 minutes for that long, CPU included.
  const marks = IDLE_MIN ? Array.from({ length: Math.floor(IDLE_MIN / 2) }, (_, i) => 2 * (i + 1)) : [1, 3, 6]
  let prevMark = 0
  let prevCpu = proc(app.pid).cpu
  for (const m of marks) {
    await sleep((m - prevMark) * 60000)
    const row = { round: `idle+${m}m`, ...proc(app.pid), census: census(app.pid) }
    const cpuPct = ((row.cpu - prevCpu) / ((m - prevMark) * 60)) * 100
    ;[prevMark, prevCpu] = [m, row.cpu]
    fs.appendFileSync(JSONL, JSON.stringify({ ...row, cpuPctOfCore: cpuPct }) + '\n')
    log(`idle +${m} min: handles ${row.handles}, threads ${row.threads}, priv ${(row.priv / 2 ** 20).toFixed(1)} MiB, tcp ${row.tcp}, udp ${row.udp}, cpu ${cpuPct.toFixed(2)} % of a core`)
  }
  await stopApp()
  cleanup()
  fs.rmSync(WORK, { recursive: true, force: true })
  process.exit(lifecycleFailures ? 1 : 0)
}

main().catch(async (e) => {
  log('ABORT', e.stack || e)
  await stopApp().catch(() => {})
  cleanup()
  process.exit(2)
})





