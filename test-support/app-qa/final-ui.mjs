// SPDX-License-Identifier: AGPL-3.0-only
// The desktop UI, measured and photographed in the running app (Windows).
//
//   node test-support/app-qa/final-ui.mjs <mode> [options]
//
// Modes:
//   latency     opens a download's Progress window the way the user does (a
//               double-click on its row, and Downloads ▸ Show Progress) and
//               reports, per run, the time from the click to each step: the
//               command dispatched, the web view built or a spare adopted,
//               the window shown, its first frame, the first frame with the
//               download's state, with its recorded history, and after a live
//               sample; also an already-open window brought forward, and the
//               app's memory. `--runs N` (8), `--no-spare`. Written to
//               %TEMP%\voltget-latency-{spare,nospare}.json.
//   shots       the main window (default size and minimum, both themes,
//               selected, German, Arabic, Japanese), then the Progress window
//               (two networks, display scales, one network, paused) and a
//               completion window.
//   shots-main  the main window part of `shots` alone.
//   shots-pw    the Progress window's states: the source refreshing and
//               verifying, one network, its title bar's buttons (and that
//               the main window may not use them), minimum size, Pause and
//               Resume from its own buttons; two networks with `--ubuntu`.
//   shots-size  the Progress window at its default (760 × 420) in English,
//               German and Arabic, at its minimum (760 × 400), German at
//               800 × 480 and roomy (960 × 600), the speed limit's menu, a
//               limit holding, Details, and one network; each with
//               measurements taken in the page (scrollbars, clipped or
//               wrapped text, overlaps, section heights).
//   shots-heights  the Progress window at 760 × 400, 420 and 450 with the
//               same transfer, then German, Arabic, a speed limit on and one
//               network at 400 and 420, each measured the same way.
//
// Options:
//   --ubuntu         use the official Ubuntu image as the two-network source
//                    (a real 6 GB download from releases.ubuntu.com: opt-in;
//                    cancelled and its partial file deleted after the shots).
//                    Without it, the QA origin serves every transfer.
//   --history S      seconds the graph gathers before a two-network shot (40).
//   --host IP        the LAN address the QA origin listens on (the first).
//   --exe PATH       the app to run (src-tauri/target/debug/VoltGet.exe).
//   --vite           serve the renderer from a Vite dev server on 5174.
//   --work NAME      the scratch folder under %TEMP% (voltget-final-ui); the
//                    screenshots go to %TEMP%\<NAME>-shots.
//   --cdp PORT       the web view's debugging port (9337).
//   --scen-port P    the QA origin's port (47700).
//   `--work`, `--cdp` and `--scen-port` let two runs share a machine (two
//   sessions, two worktrees) without sharing a folder, a port or an origin.
//
// Before a run: the QA origin (`cargo build -p voltget-testserver --example
// qa_scenarios`) and an app whose web view loads the embedded bundle
// (`vite build`, then `cargo build --features tauri/custom-protocol` in
// src-tauri), or --vite for a dev build.
//
// Everything runs on scratch data (VOLTGET_DEV_DATA, never the real app
// data; refused if it would be) against the QA origin on this PC's LAN
// address: the app binds each connection to a real adapter, so every network
// that reaches it carries a transfer. Nothing is connected, repaired or
// signed in to. Development only.
import { spawn, execFileSync } from 'node:child_process'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import readline from 'node:readline'
import { fileURLToPath } from 'node:url'

const HERE = path.dirname(fileURLToPath(import.meta.url))
const REPO = path.resolve(HERE, '..', '..')
const DESKTOP = path.join(REPO, 'apps/desktop')
const argv = process.argv.slice(2)
const mode = argv[0]
const opt = (name, dflt) => (argv.includes(name) ? argv[argv.indexOf(name) + 1] : dflt)
const APP_EXE = opt('--exe', path.join(DESKTOP, 'src-tauri/target/debug/VoltGet.exe'))
const SCEN_EXE = path.join(REPO, 'target/debug/examples/qa_scenarios.exe')
// `--work`, `--cdp` and `--scen-port` let two runs (two sessions) share a
// machine without sharing a scratch folder, a debugging port or an origin.
const WORK_NAME = opt('--work', 'voltget-final-ui')
const WORK = path.join(os.tmpdir(), WORK_NAME)
const DATA = path.join(WORK, 'appdata')
const OUT = path.join(WORK, 'downloads')
// Beside the scratch folder, not in it: each launch empties that.
const SHOTS_OUT = path.join(os.tmpdir(), `${WORK_NAME}-shots`)
const PORT = Number(opt('--cdp', '9337'))
const RUNS = Number(opt('--runs', '8'))
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
const log = (...a) => console.log(new Date().toISOString().slice(11, 19), ...a)

const REAL = path.join(process.env.APPDATA, 'com.voltget.desktop')
if (path.resolve(DATA).toLowerCase().startsWith(path.resolve(REAL).toLowerCase())) throw new Error('refusing: scratch data inside the real app data')

const children = []
function start(cmd, args, opts = {}) {
  const p = spawn(cmd, args, { stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true, ...opts })
  p.stderr.on('data', () => {})
  children.push(p)
  return p
}
// The whole tree (the app's web view processes too), so a scratch folder is
// never left locked by a run that ended early.
process.on('exit', () => {
  for (const c of children) try { execFileSync('taskkill', ['/PID', String(c.pid), '/T', '/F'], { stdio: 'ignore' }) } catch {}
  // A run that ended early leaves no partial download behind (a real one
  // can be gigabytes): the scratch app's staging goes with it.
  try { fs.rmSync(path.join(DATA, 'state', 'staging'), { recursive: true, force: true }) } catch {}
})
process.on('SIGINT', () => process.exit(130))
process.on('SIGTERM', () => process.exit(143))

async function waitHttp(url, ms) {
  const end = Date.now() + ms
  while (Date.now() < end) {
    try { if ((await fetch(url)).ok) return } catch {}
    await sleep(200)
  }
  throw new Error(`not reachable: ${url}`)
}

// ── CDP ─────────────────────────────────────────────────────────────────────
class Session {
  constructor(ws, id) {
    this.ws = ws
    this.targetId = id
    this.id = 0
    this.pending = new Map()
    ws.onmessage = (e) => {
      const m = JSON.parse(e.data)
      const p = this.pending.get(m.id)
      if (p) { this.pending.delete(m.id); m.error ? p.reject(new Error(JSON.stringify(m.error))) : p.resolve(m.result) }
    }
  }
  send(method, params = {}, ms = 10000) {
    const id = ++this.id
    try { this.ws.send(JSON.stringify({ id, method, params })) } catch (e) { return Promise.reject(e) }
    // A window that closes mid-call never answers: time out rather than hang.
    return new Promise((resolve, reject) => {
      const h = setTimeout(() => { this.pending.delete(id); reject(new Error(`${method}: no answer`)) }, ms)
      this.pending.set(id, { resolve: (v) => { clearTimeout(h); resolve(v) }, reject: (e) => { clearTimeout(h); reject(e) } })
    })
  }
  async evaluate(expression) {
    const r = await this.send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true })
    if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description ?? 'threw')
    return r.result.value
  }
  close() { try { this.ws.close() } catch {} }
}
async function connect(t) {
  const ws = new WebSocket(t.webSocketDebuggerUrl)
  await new Promise((res, rej) => { ws.onopen = res; ws.onerror = rej })
  return new Session(ws, t.id)
}
async function targets() {
  return (await (await fetch(`http://127.0.0.1:${PORT}/json/list`)).json()).filter((t) => t.type === 'page' && t.webSocketDebuggerUrl)
}
/** A session on the window whose descriptor matches (`main` has none). */
async function windowOf(kind, { ms = 15000, download = null, poll = 100 } = {}) {
  const end = Date.now() + ms
  while (Date.now() < end) {
    for (const t of await targets()) {
      let s
      try {
        s = await connect(t)
        const k = await s.evaluate('window.__VOLTGET_WINDOW__?.kind ?? (document.querySelector(".sidebar") ? "main" : null)')
        const d = await s.evaluate('window.__VOLTGET_WINDOW__?.download ?? null')
        if (k === kind && (download === null || d === download)) return s
      } catch {}
      s?.close()
    }
    await sleep(poll)
  }
  throw new Error(`no ${kind} window`)
}
let main
async function invoke(cmd, args = {}) {
  const r = await main.evaluate(`window.__TAURI_INTERNALS__.invoke(${JSON.stringify(cmd)}, ${JSON.stringify(args)}).then(v => ({ ok: v === undefined ? null : v }), e => ({ err: e }))`)
  if ('err' in r) throw new Error(`${cmd}: ${JSON.stringify(r.err)}`)
  return r.ok
}
function request(url, dir, patch = {}) {
  return {
    url, destination_dir: dir, file_name: null, expected_sha256: null, cookie: null, referer: null,
    policy: { limit_bps: null, interfaces: { allowed: [], exclude_metered: false }, strict_resume: null, acceleration: null, use_metered: null, route: null },
    start_immediately: true, queue: null, category: null, ...patch
  }
}
async function state(id) {
  return (await invoke('get_snapshot')).downloads.find((d) => d.id === id)
}
async function until(id, pred, ms = 60000) {
  const end = Date.now() + ms
  let s
  while (Date.now() < end) {
    s = await state(id)
    if (s && pred(s)) return s
    await sleep(250)
  }
  throw new Error(`download ${id} never reached the state wanted: ${s?.state} waiting=${JSON.stringify(s?.waiting)} retry=${JSON.stringify(s?.retry)} error=${JSON.stringify(s?.error)} done=${s?.downloaded_bytes}`)
}

// ── the app ─────────────────────────────────────────────────────────────────
const sc = {}
let scen
let app

/** This PC's IPv4 adapter addresses (the networks a transfer can use). */
function adapters() {
  const out = []
  for (const list of Object.values(os.networkInterfaces()))
    for (const a of list) if (a.family === 'IPv4' && !a.internal && !a.address.startsWith('169.254.')) out.push(a.address)
  return out
}
// The QA origin listens on one of this PC's LAN addresses (`--host`, else
// the first); every adapter reaches it, each at its own capped rate.
const HOST = opt('--host', adapters()[0])
const SOURCES = adapters()

async function launch({ prefs = {}, env = {} } = {}) {
  fs.rmSync(WORK, { recursive: true, force: true })
  for (const d of [DATA, OUT]) fs.mkdirSync(d, { recursive: true })
  if (argv.includes('--vite')) {
    if (await fetch('http://127.0.0.1:5174/').then(() => true, () => false)) throw new Error('port 5174 is already served; stop that dev server first')
    const vite = start(process.execPath, [path.join(DESKTOP, 'node_modules', 'vite', 'bin', 'vite.js'), '--port', '5174', '--strictPort'], { cwd: DESKTOP })
    vite.stdout.on('data', () => {})
    await waitHttp('http://localhost:5174/', 60000)
  }
  scen = start(SCEN_EXE, ['--host', HOST, '--port', opt('--scen-port', '47700'), '--sources', SOURCES.join(',')])
  readline.createInterface({ input: scen.stdout }).on('line', (l) => { try { const v = JSON.parse(l); if (v.name) sc[v.name] = { ...(sc[v.name] || {}), ...v } } catch {} })
  scen.ask = (c) => scen.stdin.write(c + '\n')
  while (!sc.bound) await sleep(100)
  app = start(APP_EXE, [], {
    env: { ...process.env, VOLTGET_DEV_DATA: DATA, VOLTGET_DEV_TRACE: '1', VOLTGET_DEV_NOTICES_IGNORE_QUIET: '1', WEBVIEW2_USER_DATA_FOLDER: path.join(WORK, 'webview'), WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${PORT}`, ...env }
  })
  app.stdout.on('data', () => {})
  await waitHttp(`http://127.0.0.1:${PORT}/json/version`, 60000)
  main = await windowOf('main', { ms: 60000 })
  await invoke('set_download_dir', { dir: OUT })
  await invoke('ui_prefs_set', { patch: { theme: 'dark', language: 'en', showProgressWindow: true, showCompletionWindow: true, ...prefs } })
}

/** Unix-ms marks → milliseconds after the click. */
const rel = (t0, v) => (v === undefined || v === null ? null : Math.round(v - t0))

const dblclick = (id) => `(() => { const row = document.querySelector('[id^="cell-${id}-"]').closest('[role=row]'); const t = Date.now(); row.dispatchEvent(new MouseEvent('dblclick', { bubbles: true })); return t })()`
// Downloads ▸ Show Progress, clicked in the real menu. The row is selected
// first; the clock starts at the menu item's click.
const command = (id) => `(async () => {
  const row = document.querySelector('[id^="cell-${id}-"]').closest('[role=row]')
  row.dispatchEvent(new MouseEvent('mousedown', { bubbles: true, button: 0 }))
  row.dispatchEvent(new MouseEvent('mouseup', { bubbles: true, button: 0 }))
  await new Promise((r) => setTimeout(r, 120))
  // The menu bar opens on mouse down, as Windows menus do.
  document.querySelector('.mb-item[aria-label="Downloads"]').dispatchEvent(new MouseEvent('mousedown', { bubbles: true, button: 0 }))
  await new Promise((r) => setTimeout(r, 250))
  const item = [...document.querySelectorAll('.menu-item')].find((m) => m.querySelector('.menu-text')?.textContent === 'Show Progress')
  window.__VOLTGET_TRACE__ = {}
  const t = Date.now()
  item.click()
  return t
})()`

async function openAndTrace(id, how) {
  await main.evaluate('window.__VOLTGET_TRACE__ = {}')
  const t0 = await main.evaluate(how === 'dblclick' ? dblclick(id) : command(id))
  const win = await windowOf('progress', { download: id, poll: 15 })
  const end = Date.now() + 8000
  let marks = {}
  while (Date.now() < end) {
    marks = (await win.evaluate('window.__VOLTGET_TRACE__ ?? {}')) || {}
    if (marks.live && marks.history) break
    await sleep(25)
  }
  const label = await win.evaluate('window.__TAURI_INTERNALS__.metadata.currentWindow.label')
  const shell = (await invoke('dev_window_trace', { label })) || {}
  const mainMarks = (await main.evaluate('window.__VOLTGET_TRACE__ ?? {}')) || {}
  const adopted = shell.adopted !== undefined
  const r = {
    path: adopted ? 'spare' : 'new',
    dispatch: rel(t0, mainMarks.dispatch),
    built: adopted ? null : rel(t0, shell.built),
    shown: rel(t0, shell.adopted ?? shell.shown),
    // A spare's page started long before the click.
    script: adopted ? null : rel(t0, marks.script),
    booted: adopted ? null : rel(t0, marks.booted),
    firstFrame: rel(t0, marks.shell),
    state: rel(t0, marks.state),
    history: rel(t0, marks.history),
    live: rel(t0, marks.live)
  }
  return { r, win, label }
}

async function closeWindow(win) {
  const id = win.targetId
  // Not awaited in the page: the page goes with the window.
  await win.send('Runtime.evaluate', { expression: `setTimeout(() => window.__TAURI_INTERNALS__.invoke('plugin:window|close', { label: window.__TAURI_INTERNALS__.metadata.currentWindow.label }), 0); 1`, returnByValue: true }, 3000).catch(() => {})
  win.close()
  const end = Date.now() + 5000
  while (Date.now() < end && (await targets()).some((t) => t.id === id)) await sleep(100)
}

function stats(list, key) {
  const v = list.map((x) => x[key]).filter((x) => x !== null && x !== undefined).sort((a, b) => a - b)
  if (!v.length) return null
  return { median: v[Math.floor((v.length - 1) / 2)], worst: v[v.length - 1], n: v.length }
}

/** Private memory of the app and its web view processes, in MB. */
function memory() {
  const out = execFileSync('powershell', ['-NoProfile', '-Command',
    `$root = ${app.pid}; $all = Get-CimInstance Win32_Process; $ids = @($root); do { $n = $ids.Count; $ids = @($all | Where-Object { $ids -contains $_.ProcessId -or $ids -contains $_.ParentProcessId } | ForEach-Object ProcessId | Sort-Object -Unique) } while ($ids.Count -ne $n); $p = $all | Where-Object { $ids -contains $_.ProcessId }; '{0} {1}' -f $p.Count, [math]::Round((($p | Measure-Object PrivatePageCount -Sum).Sum) / 1MB, 1)`]).toString().trim()
  const [count, mb] = out.split(' ')
  return { processes: Number(count), privateMB: Number(mb) }
}

/** A transfer over every adapter, capped per adapter by the origin. */
async function multiWan(name = 'linux-desktop-amd64.iso', patch = {}) {
  const id = await invoke('create_download', { request: request(sc.multi.url, OUT, { file_name: name, ...patch }) })
  await until(id, (s) => s.downloaded_bytes > 8 * 1024 * 1024, 30000)
  return id
}

async function latency() {
  const noSpare = argv.includes('--no-spare')
  await launch({ env: noSpare ? { VOLTGET_DEV_NO_SPARE: '1' } : {} })
  const memIdle = memory()
  const big = await multiWan()
  // A moment after the transfer starts, as a user would find it.
  await sleep(5000)
  const memBefore = memory()
  const results = { first: [], again: [], command: [], focus: [] }
  for (let i = 0; i < RUNS; i++) {
    const { r, win } = await openAndTrace(big, 'dblclick')
    ;(i === 0 ? results.first : results.again).push(r)
    log(i === 0 ? 'first' : 'again', JSON.stringify(r))
    if (i === 0) results.memOpen = memory()
    // Already open, behind the main window: brought forward.
    await main.evaluate('window.focus()')
    await sleep(300)
    await main.evaluate('window.__VOLTGET_TRACE__ = {}')
    const label = await win.evaluate('window.__TAURI_INTERNALS__.metadata.currentWindow.label')
    await invoke('dev_window_trace', { label })
    const t0 = await main.evaluate(dblclick(big))
    await sleep(250)
    const shell = (await invoke('dev_window_trace', { label })) || {}
    const m = (await main.evaluate('window.__VOLTGET_TRACE__ ?? {}')) || {}
    results.focus.push({ focused: rel(t0, shell.focused), invoked: rel(t0, m.invoked) })
    await closeWindow(win)
    // Time for the next spare, as between a user's clicks.
    await sleep(2500)
  }
  for (let i = 0; i < Math.min(4, RUNS); i++) {
    const { r, win } = await openAndTrace(big, 'command')
    results.command.push(r)
    log('command', JSON.stringify(r))
    await closeWindow(win)
    await sleep(2500)
  }
  results.memAfter = memory()
  const summary = { path: noSpare ? 'ordinary window each time (spares off)' : 'spare' }
  for (const k of ['first', 'again', 'command']) {
    summary[k] = {}
    for (const key of ['dispatch', 'built', 'shown', 'script', 'booted', 'firstFrame', 'state', 'history', 'live']) summary[k][key] = stats(results[k], key)
    summary[k].paths = results[k].map((r) => r.path)
  }
  summary.focus = { focused: stats(results.focus, 'focused'), invoked: stats(results.focus, 'invoked') }
  summary.memory = { idleNoTransfer: memIdle, transferring: memBefore, oneOpen: results.memOpen, after: results.memAfter }
  const file = path.join(os.tmpdir(), `voltget-latency-${noSpare ? 'nospare' : 'spare'}.json`)
  fs.writeFileSync(file, JSON.stringify({ results, summary }, null, 2))
  console.log(JSON.stringify(summary, null, 2))
  log(`written ${file}`)
}

// ── screenshots ─────────────────────────────────────────────────────────────
function winshot(title, name, exact = false) {
  fs.mkdirSync(SHOTS_OUT, { recursive: true })
  const file = path.join(SHOTS_OUT, `${name}.png`)
  const args = ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', path.join(HERE, 'winshot.ps1'), '-ProcessId', String(app.pid), '-Title', title, '-Out', file]
  if (exact) args.push('-Exact')
  const out = execFileSync('powershell', args).toString().trim()
  log(`shot ${name} ${out}`)
}
function winsize(title, w, h, exact = false) {
  const args = ['-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', path.join(HERE, 'winsize.ps1'), '-ProcessId', String(app.pid), '-Title', title, '-Width', String(w), '-Height', String(h)]
  if (exact) args.push('-Exact')
  return execFileSync('powershell', args).toString().trim()
}
/** A page's own screenshot at a simulated display scale (content only). */
async function cdpShot(s, name, metrics) {
  fs.mkdirSync(SHOTS_OUT, { recursive: true })
  if (metrics) await s.send('Emulation.setDeviceMetricsOverride', { mobile: false, ...metrics })
  await sleep(700)
  const { data } = await s.send('Page.captureScreenshot', { format: 'png' })
  fs.writeFileSync(path.join(SHOTS_OUT, `${name}.png`), Buffer.from(data, 'base64'))
  if (metrics) await s.send('Emulation.clearDeviceMetricsOverride')
  log(`cdp ${name}`)
}
const prefs = (patch) => invoke('ui_prefs_set', { patch }).then(() => sleep(900))
const progressTitle = (name) => `${name} — VoltGet`

async function openProgress(id) {
  await main.evaluate(dblclick(id))
  const win = await windowOf('progress', { download: id })
  await sleep(1800)
  return win
}

// The official Ubuntu image (approved for these captures): a real source on
// the internet that both of this PC's networks reach. Cancelled, and its
// partial file deleted, as soon as the captures are done.
const UBUNTU = 'https://releases.ubuntu.com/24.04/ubuntu-24.04.5.1-desktop-amd64.iso'

const carrying = async (id) => ((await invoke('get_download', { id }))?.volt_boost?.interfaces ?? []).filter((l) => l.useful_bps > 0).length

/**
 * The transfer for a two-network shot: with `--ubuntu` the Ubuntu image,
 * else the QA origin over every adapter (as many networks as reach this
 * PC's LAN address). `match` is what its window's title holds (the title
 * starts with the live percentage).
 */
async function twoNetworks() {
  if (!argv.includes('--ubuntu')) return { id: await multiWan(), match: 'linux-desktop-amd64' }
  const id = await invoke('create_download', { request: request(UBUNTU, OUT) })
  for (let i = 0; i < 80 && (await carrying(id)) < 2; i++) await sleep(500)
  log('networks carrying:', await carrying(id))
  return { id, match: 'ubuntu-24.04.5.1' }
}
/** Done with it: cancelled, and its partial file deleted. */
async function discard(id) {
  await invoke('remove_download', { id, deleteFile: true })
  log(`download ${id} removed with its partial file`)
}

async function shots({ mainOnly = false } = {}) {
  await launch()
  // A library in several states: the QA origin's files, and the real one.
  const done = await invoke('create_download', { request: request(sc.redirect.url, OUT, { file_name: 'Quarterly report 2026.pdf' }) })
  await until(done, (s) => s.state === 'completed')
  const paused = await invoke('create_download', { request: request(sc.known.url, OUT, { file_name: 'design-assets-v4.zip', policy: { ...request('', '').policy, limit_bps: 1024 * 1024 } }) })
  await until(paused, (s) => s.downloaded_bytes > 2 * 1024 * 1024)
  await invoke('pause_download', { id: paused })
  for (const n of ['podcast-episode-212.mp3', 'source-archive.tar.gz']) await invoke('create_download', { request: request(sc.resume.url, OUT, { file_name: n, start_immediately: false }) })
  const two = await twoNetworks()
  // The first-run browser card (scratch profile): put away with its own
  // "later" button; nothing is connected or repaired.
  await main.evaluate(`document.querySelector('.bs-card .icon-btn')?.click()`)
  await sleep(8000)

  // ── the main window: default size, both themes, languages ──
  await main.evaluate('document.activeElement?.blur?.()')
  winshot('VoltGet', 'main-dark-default', true)
  await prefs({ theme: 'light' })
  winshot('VoltGet', 'main-light-default', true)
  // Selected: the details pane with its actions.
  await main.evaluate(`document.querySelector('[id^="cell-${two.id}-"]').closest('[role=row]').dispatchEvent(new MouseEvent('mousedown', { bubbles: true, button: 0 }))`)
  await sleep(600)
  winshot('VoltGet', 'main-light-selected', true)
  await prefs({ theme: 'dark' })
  winshot('VoltGet', 'main-dark-selected', true)
  for (const lang of ['de', 'ar', 'ja']) {
    await prefs({ language: lang })
    winshot('VoltGet', `main-dark-${lang}`, true)
  }
  await prefs({ language: 'en' })
  // Minimum size: exactly the smallest a user can drag it to (960 × 560 of
  // content; Windows enforces that floor on dragging, not on SetWindowPos).
  log('main min', winsize('VoltGet', 960 + 16, 560 + 39, true))
  await sleep(800)
  winshot('VoltGet', 'main-dark-minimum', true)
  await prefs({ theme: 'light' })
  winshot('VoltGet', 'main-light-minimum', true)
  await prefs({ language: 'de' })
  winshot('VoltGet', 'main-light-minimum-de', true)
  await prefs({ language: 'en', theme: 'dark' })
  log('main default', winsize('VoltGet', 1220 + 16, 720 + 39, true))
  await sleep(600)
  if (mainOnly) return discard(two.id)

  // ── the Progress window, two networks ──
  let win = await openProgress(two.id)
  await sleep(2500)
  winshot(two.match, 'progress-dark-two')
  await prefs({ theme: 'light' })
  winshot(two.match, 'progress-light-two')
  await prefs({ language: 'ar' })
  winshot(two.match, 'progress-light-two-ar')
  await prefs({ language: 'de', theme: 'dark' })
  winshot(two.match, 'progress-dark-two-de')
  await prefs({ language: 'en' })
  // Display scale: the default window's page (760 × 420 of window) at
  // 125–200 % (content, simulated).
  for (const scale of [1.25, 1.5, 1.75, 2]) await cdpShot(win, `progress-dark-scale-${scale}`, { width: 758, height: 418, deviceScaleFactor: scale })
  await closeWindow(win)
  await discard(two.id)
  await sleep(2500)

  // One network: a transfer on Ethernet alone (the QA origin, which only
  // Ethernet reaches here).
  const single = await multiWan('fedora-workstation-live-x86_64.iso')
  await sleep(4000)
  win = await openProgress(single)
  winshot('fedora-workstation', 'progress-dark-single')

  // A network getting a new link: the origin turns Ethernet away as a file
  // host does an address its link was not issued to, and holds new
  // responses long enough to see the engine ask for a new link.
  scen.ask('delay multi 4000')
  scen.ask(`refuse multi ${SOURCES[0]} 302`)
  const refreshing = async () => ((await invoke('get_download', { id: single }))?.volt_boost?.interfaces ?? []).some((l) => l.source === 'refreshing' || l.source === 'verifying')
  let seen = false
  for (let i = 0; i < 80 && !seen; i++) {
    seen = await refreshing()
    if (!seen) await sleep(200)
  }
  await sleep(250)
  winshot('fedora-workstation', seen ? 'progress-dark-refreshing' : 'progress-dark-refreshing-missed')
  scen.ask(`refuse multi ${SOURCES[0]} 0`)
  scen.ask('delay multi 0')
  await sleep(4000)
  await closeWindow(win)

  // Paused.
  await invoke('pause_download', { id: single })
  await sleep(1500)
  win = await openProgress(single)
  winshot('fedora-workstation', 'progress-dark-paused')
  await closeWindow(win)
  // Completed: a download started by itself opens its Progress window as it
  // transfers, and that window becomes the completion window when it ends.
  const finishing = await invoke('create_download', { request: request(sc.known.url, OUT, { file_name: 'VoltGet-Setup-1.0.exe' }) })
  await invoke('lifecycle_watch', { id: finishing })
  await until(finishing, (s) => s.state === 'completed', 60000)
  await sleep(1500)
  winshot('VoltGet-Setup-1.0', 'progress-dark-completed')
  log(`screenshots in ${SHOTS_OUT}`)
}

/** In the page of window `win`: click the element matching `sel`. */
const click = (win, sel) => win.evaluate(`(() => { const e = document.querySelector(${JSON.stringify(sel)}); if (!e) return false; e.click(); return true })()`)
const winState = (win) => win.evaluate(`(async () => { const i = window.__TAURI_INTERNALS__; const label = i.metadata.currentWindow.label; return { max: await i.invoke('plugin:window|is_maximized', { label }), min: await i.invoke('plugin:window|is_minimized', { label }), w: innerWidth, h: innerHeight } })()`)

/**
 * The Progress window's own screenshots, from the running app: one
 * network, the source being verified, paused; with `--ubuntu`, the design's
 * two networks (the official Ubuntu image, a source both of this PC's
 * networks reach — cancelled and its partial file deleted straight after).
 * Also works the title bar's own buttons and reads back what they did.
 */
async function shotsPw() {
  await launch()
  await main.evaluate(`document.querySelector('.bs-card .icon-btn')?.click()`)
  const ifaces = await invoke('list_interfaces')
  const eth = ifaces.find((i) => i.ipv4.includes(SOURCES[0]))
  const ethOnly = { policy: { ...request('', '').policy, interfaces: { allowed: [eth.id], exclude_metered: false } } }

  // A network getting a new link, then having it checked: the host that
  // issues a link per network (`bound`), its Ethernet link expired while
  // the transfer runs, and new answers held long enough to be seen.
  const bound = await invoke('create_download', { request: request(sc.bound.url, OUT, { file_name: 'photo-denoise-suite-3.7.2-x64.zip', ...ethOnly }) })
  await until(bound, (s) => s.downloaded_bytes > 6 * 1024 * 1024, 30000)
  let win = await openProgress(bound)
  await sleep(4000)
  scen.ask('delay bound 5000')
  await sleep(200)
  scen.ask(`expire bound ${SOURCES[0]}`)
  const seen = {}
  for (let i = 0; i < 150 && !(seen.refreshing && seen.verifying); i++) {
    const d = await invoke('get_download', { id: bound })
    const links = d?.volt_boost?.interfaces ?? []
    const health = d?.source_view?.health
    const now = links.find((l) => l.source === 'refreshing' || l.source === 'verifying')?.source ?? (health === 'refreshing' || health === 'verifying' ? health : null)
    if (i % 5 === 0) log('bound', d?.state, health, JSON.stringify(links.map((l) => [l.name, l.useful_bps, l.state, l.source])))
    if (now && !seen[now]) {
      seen[now] = true
      await sleep(250)
      winshot('photo-denoise-suite', `progress-dark-${now}`)
      if (now === 'refreshing') scen.ask('delay bound 3000')
    }
    await sleep(200)
  }
  log('source states seen', JSON.stringify(seen))
  scen.ask('delay bound 0')
  await closeWindow(win)
  await invoke('remove_download', { id: bound, deleteFile: true })

  // One network: Ethernet alone.
  const single = await multiWan('fedora-workstation-live-x86_64.iso', ethOnly)
  await sleep(3000)
  win = await openProgress(single)
  await sleep(6000)
  winshot('fedora-workstation', 'progress-dark-single')

  // The title bar's buttons, clicked in the page, and what the window did.
  log('caption before', JSON.stringify(await winState(win)))
  await click(win, '.pw-caption.is-maximize')
  await sleep(900)
  const maxed = await winState(win)
  log('after maximize', JSON.stringify(maxed))
  winshot('fedora-workstation', 'progress-dark-single-maximized')
  await click(win, '.pw-caption.is-restore')
  await sleep(900)
  log('after restore', JSON.stringify(await winState(win)))
  await click(win, '.pw-caption.is-minimize')
  await sleep(900)
  log('after minimize', JSON.stringify(await winState(win)))
  log('restored by the shell', winsize('fedora-workstation', 760 + 14, 420 + 7))
  await sleep(900)
  // What the header's drag region calls on a press (the move itself is the
  // system's), and what its double-click calls: allowed, and it maximizes.
  log('start_dragging', await win.evaluate(`window.__TAURI_INTERNALS__.invoke('plugin:window|start_dragging', { label: window.__TAURI_INTERNALS__.metadata.currentWindow.label }).then(() => 'allowed', (e) => 'refused: ' + e)`))
  log('title double-click', await win.evaluate(`window.__TAURI_INTERNALS__.invoke('plugin:window|internal_toggle_maximize', { label: window.__TAURI_INTERNALS__.metadata.currentWindow.label }).then(() => 'allowed', (e) => 'refused: ' + e)`))
  await sleep(900)
  log('after double-click', JSON.stringify(await winState(win)))
  await win.evaluate(`window.__TAURI_INTERNALS__.invoke('plugin:window|internal_toggle_maximize', { label: window.__TAURI_INTERNALS__.metadata.currentWindow.label })`)
  await sleep(900)
  log('after second double-click', JSON.stringify(await winState(win)))
  // Another window may not do what the title bar does: the main window has no such permission.
  log('main window minimize', await main.evaluate(`window.__TAURI_INTERNALS__.invoke('plugin:window|minimize', { label: 'main' }).then(() => 'allowed', (e) => 'refused: ' + e)`))
  // The smallest it may be made (760 × 400 of window, plus the invisible
  // resize borders), then its default again.
  log('min drag', winsize('fedora-workstation', 760 + 14, 400 + 7))
  await sleep(900)
  winshot('fedora-workstation', 'progress-dark-single-minimum')
  log('back', winsize('fedora-workstation', 760 + 14, 420 + 7))
  await sleep(900)

  // Pause and Resume from the window's own button: acknowledged at once,
  // settled by the Core's state.
  const primary = () => win.evaluate(`(() => { const b = document.querySelector('.pw-primary'); return b && { text: b.textContent.trim(), busy: b.getAttribute('aria-busy'), disabled: b.disabled } })()`)
  log('before pause', JSON.stringify(await primary()), (await state(single)).state)
  await click(win, '.pw-primary')
  log('pause clicked', JSON.stringify(await primary()))
  await until(single, (s) => s.state === 'paused', 15000)
  await sleep(1200)
  log('paused', JSON.stringify(await primary()))
  winshot('fedora-workstation', 'progress-dark-paused')
  await click(win, '.pw-primary')
  await until(single, (s) => s.state === 'downloading' && s.speed_bps > 0, 30000)
  await sleep(1500)
  log('resumed', JSON.stringify(await primary()))
  winshot('fedora-workstation', 'progress-dark-resumed')
  await closeWindow(win)
  await discard(single)

  if (argv.includes('--ubuntu')) {
    const two = await twoNetworks()
    win = await openProgress(two.id)
    // Let the graph gather its real history across the window.
    await sleep(Number(opt('--history', '40')) * 1000)
    winshot(two.match, 'progress-dark-two')
    await prefs({ theme: 'light' })
    await sleep(2000)
    winshot(two.match, 'progress-light-two')
    await prefs({ theme: 'dark', language: 'ar' })
    await sleep(1500)
    winshot(two.match, 'progress-dark-two-ar')
    await prefs({ language: 'en' })
    await sleep(1500)
    // Hovering the close button, as a user reaching for it would see it.
    const close = await win.evaluate(`(() => { const r = document.querySelector('.pw-caption.is-close').getBoundingClientRect(); return { x: r.left + r.width / 2, y: r.top + r.height / 2 } })()`)
    await win.send('Input.dispatchMouseEvent', { type: 'mouseMoved', ...close })
    await sleep(400)
    winshot(two.match, 'progress-dark-two-hover-close')
    await win.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: 400, y: 240 })
    await sleep(400)
    await closeWindow(win)
    await discard(two.id)
    await sleep(1500)
  }
  log(`screenshots in ${SHOTS_OUT}`)
}

// What a look cannot be trusted to judge, measured in a Progress window's page.
const PW_CHECKS = `(() => {
  const q = (s) => document.querySelector(s), all = (s) => [...document.querySelectorAll(s)]
  const box = (e) => e && e.getBoundingClientRect()
  const clipped = (e) => !!e && e.scrollWidth > e.clientWidth + 1
  const body = q('.pw2 .tool-body')
  const pct = q('.pw-pct'), base = q('.pw-gridline.is-base'), range = q('.pw-range'), cards = q('.pw-cards'), sum = q('.pw-sum')
  const r = document.createRange(); r.selectNodeContents(pct); const digits = r.getBoundingClientRect()
  const legend = all('.pw-legend li'), lastLegend = legend.length ? box(legend[legend.length - 1]) : null
  const metrics = all('.pw-cards .pw-metric')
  const lines = (e) => { const b = box(e), lh = parseFloat(getComputedStyle(e).lineHeight) || parseFloat(getComputedStyle(e).fontSize) * 1.3; return Math.round(b.height / lh) }
  return {
    page: innerWidth + 'x' + innerHeight,
    vScroll: body.scrollHeight > body.clientHeight + 1 || document.documentElement.scrollHeight > innerHeight + 1,
    hScroll: document.documentElement.scrollWidth > innerWidth + 1,
    boostTruncated: clipped(q('.pw-boostline span')),
    nameEllipsed: clipped(q('.pw2 .pw-name')), headerH: Math.round(box(q('.pw-chrome')).height),
    // What is shown: a compact state word replaces the full one, which stays
    // only as a visually hidden copy for screen readers (not a clip).
    sourceText: (() => { const s = q('.src-metric .src').cloneNode(true), short = s.classList.contains('use-short'); s.querySelectorAll(short ? '.src-h-full' : '.src-h-short').forEach((e) => e.remove()); return s.textContent + (short ? ' (compact)' : '') })(),
    sourceClipped: all('.src-metric dd, .src-metric dd *').filter((e) => !e.matches('.src.use-short .src-h-full')).some(clipped), sourceLines: lines(q('.src-metric dd')),
    metricsOneRow: new Set(metrics.map((m) => Math.round(box(m).top))).size === 1,
    metricLabelsClipped: all('.pw-cards dt').filter(clipped).map((e) => e.textContent),
    metricLabelsShown: all('.pw-cards dt').map((e) => (e.classList.contains('use-short') ? e.querySelector('.dt-short').textContent + ' (compact)' : e.textContent)),
    metricValuesClipped: all('.pw-cards dd').filter(clipped).map((e) => e.textContent),
    buttonsVisible: all('.pw2 .tool-buttons .btn').every((b) => { const x = box(b); return x.left >= 0 && x.right <= innerWidth && x.bottom <= innerHeight }),
    buttonLabelsClipped: all('.pw2 .tool-buttons .btn').filter(clipped).map((e) => e.textContent),
    activityBars: all('.pw-bars').map((b) => Math.round(box(b).width)),
    heights: { hero: Math.round(box(q('.pw-hero')).height), graph: Math.round(box(q('.pw-graph')).height), range: Math.round(box(range).height), metrics: Math.round(box(cards).height), buttons: Math.round(box(q('.pw2 .tool-buttons')).height) },
    pctPx: parseFloat(getComputedStyle(pct).fontSize),
    pctBelowGraphBase: Math.round(digits.top - box(base).top),
    legendRows: new Set(legend.map((l) => Math.round(box(l).top))).size,
    legendToDigits: lastLegend ? Math.round(document.dir === 'rtl' ? lastLegend.left - digits.right : digits.left - lastLegend.right) : null,
    rangeGapAbove: Math.round(box(range).top - box(sum).bottom), metricsGapAbove: Math.round(box(cards).top - box(range).bottom),
    netLinesClipped: all('.pw-net-line, .pw-net-name').filter(clipped).map((e) => e.textContent),
    progressClipped: all('.pw-of, .pw-eta').filter(clipped).map((e) => e.textContent),
    metricIcons: all('.pw-metric-icon').filter((e) => getComputedStyle(e).display !== 'none').length,
    limiter: (() => { const l = q('.pw-limit'); if (!l) return null; const b = box(l); return { size: Math.round(b.width) + 'x' + Math.round(b.height), inside: b.left >= 0 && b.right <= innerWidth && b.bottom <= innerHeight, on: l.classList.contains('is-on'), label: l.getAttribute('aria-label') } })(),
    // Anything drawn over what it should not be: the Volt Boost line over a
    // network, a network over the V, the progress over the range bar.
    overlaps: (() => {
      const hit = (a, b) => a && b && a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
      const out = [], line = box(q('.pw-boostline')), v = box(q('.pw-anchor'))
      const axis = all('.pw-axis-label').map(box)
      for (const n of all('.pw-net')) { const b = box(n); if (hit(b, line)) out.push('boost/net'); if (hit(b, v)) out.push('V/net'); if (axis.some((a) => hit(a, b))) out.push('axis/net') }
      if (box(sum).bottom > box(range).top + 1) out.push('progress/range')
      return out
    })()
  }
})()`

/** Resize the window (its visible size; the invisible borders are added), then measure and photograph it. */
async function sized(win, match, w, h, name) {
  log(`size ${w}x${h}`, winsize(match, w + 14, h + 7))
  await sleep(1500)
  const m = await win.evaluate(PW_CHECKS)
  log(name, JSON.stringify(m))
  winshot(match, name)
  return m
}

/**
 * The Progress window's sizes, measured in the page and photographed: its
 * default (760 × 420) in English, German and Arabic; its minimum (760 × 400);
 * German at 800 × 480 (a wider compact window must lay out no worse) and
 * roomy (960 × 600, the figures' icons back); the speed limit's menu open,
 * a limit holding, and Details with its Speed Limit row. Two networks with
 * `--ubuntu` (cancelled and deleted after), then one network from the QA
 * origin, whose source reads "Direct HTTP", in English and German at 800.
 */
async function shotsSize() {
  await launch()
  await main.evaluate(`document.querySelector('.bs-card .icon-btn')?.click()`)
  const two = await twoNetworks()
  let win = await openProgress(two.id)
  log('opened at', JSON.stringify(await win.evaluate('({ page: innerWidth + "x" + innerHeight })')))
  await sleep(Number(opt('--history', '40')) * 1000)
  const size = (w, h, name, on = win, match = two.match) => sized(on, match, w, h, name)
  await size(760, 420, 'final-760x420-en')
  await size(760, 400, 'final-760x400-en-minimum')
  await prefs({ language: 'de' })
  await size(760, 420, 'final-760x420-de')
  await size(800, 480, 'final-800x480-de')
  await size(960, 600, 'final-960x600-de-roomy')
  await prefs({ language: 'ar' })
  await size(760, 420, 'final-760x420-ar')
  await prefs({ language: 'en' })
  await size(760, 420, 'final-760x420-en-again')
  // The limit's menu, from the micro-control.
  await click(win, '.pw-limit')
  await sleep(700)
  log('limiter menu', JSON.stringify(await win.evaluate(`(() => { const m = document.querySelector('[role=menu]'); if (!m) return null; const b = m.getBoundingClientRect(); return { items: m.querySelectorAll('[role^=menuitem]').length, inside: b.top >= 0 && b.bottom <= innerHeight && b.left >= 0 && b.right <= innerWidth } })()`)))
  winshot(two.match, 'final-760x420-limiter-open')
  await win.send('Input.dispatchKeyEvent', { type: 'keyDown', key: 'Escape', code: 'Escape', windowsVirtualKeyCode: 27 })
  await sleep(400)
  // A limit holding.
  await invoke('set_download_limit', { id: two.id, bytesPerSec: 20 * 1024 * 1024 })
  await sleep(2500)
  await size(760, 420, 'final-760x420-limited')
  // Details, with the same limit as a row.
  await click(win, '.pw-details-toggle')
  await sleep(900)
  log('details', JSON.stringify(await win.evaluate(`(() => { const r = document.querySelector('.pw-limit-row'); const box = document.querySelector('.pw-details-box'); if (!r) return null; const b = r.getBoundingClientRect(); return { row: r.textContent, rowVisible: b.bottom <= box.getBoundingClientRect().bottom, boxScrolls: box.scrollHeight > box.clientHeight + 1, pageScroll: document.documentElement.scrollHeight > innerHeight + 1 } })()`)))
  winshot(two.match, 'final-760x420-details')
  await click(win, '.pw-details-toggle')
  await closeWindow(win)
  await discard(two.id)
  // One network, from the QA origin: its source reads "Direct HTTP".
  const ifaces = await invoke('list_interfaces')
  const eth = ifaces.find((i) => i.ipv4.includes(SOURCES[0]))
  const one = await multiWan('fedora-workstation-live-x86_64.iso', { policy: { ...request('', '').policy, interfaces: { allowed: [eth.id], exclude_metered: false } } })
  win = await openProgress(one)
  await sleep(8000)
  await size(760, 420, 'final-760x420-one', win, 'fedora-workstation')
  await prefs({ language: 'de' })
  await size(800, 480, 'final-800x480-de-direct', win, 'fedora-workstation')
  await prefs({ language: 'en' })
  await closeWindow(win)
  await discard(one)
}

/**
 * Heights at a fixed 760 px width: 400, 420 and 450, one two-network
 * transfer (`--ubuntu`) in quick succession so the three show the same
 * state; then German and Arabic at 400 and 420, the speed limit on, and one
 * network (Ethernet alone, the QA origin) at 400 and 420.
 */
async function shotsHeights() {
  await launch()
  await main.evaluate(`document.querySelector('.bs-card .icon-btn')?.click()`)
  const two = await twoNetworks()
  let win = await openProgress(two.id)
  await sleep(Number(opt('--history', '40')) * 1000)
  for (const h of [400, 420, 450]) await sized(win, two.match, 760, h, `h-760x${h}-en`)
  for (const lang of ['de', 'ar']) {
    await prefs({ language: lang })
    for (const h of [400, 420]) await sized(win, two.match, 760, h, `h-760x${h}-${lang}`)
  }
  await prefs({ language: 'en' })
  // A limit holding: the micro-control in Volt yellow, and what it says.
  await invoke('set_download_limit', { id: two.id, bytesPerSec: 20 * 1024 * 1024 })
  await sleep(1500)
  for (const h of [400, 420]) await sized(win, two.match, 760, h, `h-760x${h}-limited`)
  await closeWindow(win)
  await discard(two.id)
  // One network.
  const ifaces = await invoke('list_interfaces')
  const eth = ifaces.find((i) => i.ipv4.includes(SOURCES[0]))
  const one = await multiWan('fedora-workstation-live-x86_64.iso', { policy: { ...request('', '').policy, interfaces: { allowed: [eth.id], exclude_metered: false } } })
  win = await openProgress(one)
  await sleep(8000)
  for (const h of [400, 420]) await sized(win, 'fedora-workstation', 760, h, `h-760x${h}-one`)
  // The limit's popover, opened from the micro-control, then closed again.
  await click(win, '.pw-limit')
  await sleep(700)
  log('limiter menu', JSON.stringify(await win.evaluate(`(() => { const m = document.querySelector('[role=menu]'); if (!m) return null; const b = m.getBoundingClientRect(); return { items: m.querySelectorAll('[role^=menuitem]').length, inside: b.top >= 0 && b.bottom <= innerHeight && b.left >= 0 && b.right <= innerWidth, expanded: document.querySelector('.pw-limit').getAttribute('aria-expanded') } })()`)))
  winshot('fedora-workstation', 'h-760x420-limiter-open')
  await win.send('Input.dispatchKeyEvent', { type: 'keyDown', key: 'Escape', code: 'Escape', windowsVirtualKeyCode: 27 })
  await sleep(400)
  log('limiter menu after Escape', await win.evaluate(`!!document.querySelector('[role=menu]')`))
  await closeWindow(win)
  await discard(one)
}

const MODES = { latency, shots, 'shots-main': () => shots({ mainOnly: true }), 'shots-pw': shotsPw, 'shots-size': shotsSize, 'shots-heights': shotsHeights }
if (!MODES[mode]) {
  console.error(`usage: final-ui.mjs ${Object.keys(MODES).join('|')} [options]  (see the top of this file)`)
  process.exit(64)
}
MODES[mode]().then(() => process.exit(0), (e) => { console.error('ABORT', e); process.exit(2) })
