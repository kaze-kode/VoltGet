// SPDX-License-Identifier: AGPL-3.0-only
// Visual QA: the running desktop app with a realistic library, photographed
// in each theme, in Arabic (right to left), with forced colours (High
// Contrast), in a small window, and every tool window.
//
//   node test-support/app-qa/visual.mjs [--keep]
//
// Needs the same builds as full-app.mjs. Screenshots go to
// %TEMP%\voltget-visual\. The app runs on scratch data; --keep leaves it
// running afterwards for a closer look (close it with its own Exit).
import { spawn } from 'node:child_process'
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
const WORK = path.join(os.tmpdir(), 'voltget-visual')
const DATA = path.join(WORK, 'appdata')
const OUT = path.join(WORK, 'downloads')
const SHOTS = path.join(WORK, 'shots')
const PORT = 9335
const keep = process.argv.includes('--keep')
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
const log = (...a) => console.log(new Date().toISOString().slice(11, 19), ...a)

const REAL = path.join(process.env.APPDATA, 'com.voltget.desktop')
if (path.resolve(DATA).toLowerCase().startsWith(path.resolve(REAL).toLowerCase())) throw new Error('refusing: scratch data inside the real app data')

function lanAddress() {
  for (const list of Object.values(os.networkInterfaces()))
    for (const a of list) if (a.family === 'IPv4' && !a.internal && !a.address.startsWith('169.254.')) return a.address
  throw new Error('no LAN address')
}
const HOST = lanAddress()

const children = []
function start(cmd, args, opts = {}) {
  const p = spawn(cmd, args, { stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true, ...opts })
  p.stderr.on('data', () => {})
  children.push(p)
  return p
}
process.on('exit', () => { for (const c of children) if (!(keep && c === app)) try { c.kill() } catch {} })

async function waitHttp(url, ms) {
  const end = Date.now() + ms
  while (Date.now() < end) {
    try { if ((await fetch(url)).ok) return } catch {}
    await sleep(300)
  }
  throw new Error(`not reachable: ${url}`)
}

// ── CDP ─────────────────────────────────────────────────────────────────────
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
    if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description ?? 'threw')
    return r.result.value
  }
  close() { this.ws.close() }
}
async function connect(url) {
  const ws = new WebSocket(url)
  await new Promise((res, rej) => { ws.onopen = res; ws.onerror = rej })
  return new Session(ws)
}
/** A session on the window whose descriptor matches, or the main window. */
async function windowOf(kind, ms = 15000, download = null) {
  const end = Date.now() + ms
  while (Date.now() < end) {
    const list = await (await fetch(`http://127.0.0.1:${PORT}/json/list`)).json()
    for (const t of list.filter((t) => t.type === 'page' && t.webSocketDebuggerUrl)) {
      const s = await connect(t.webSocketDebuggerUrl)
      try {
        const k = await s.evaluate('window.__VOLTGET_WINDOW__?.kind ?? (document.querySelector(".sidebar") ? "main" : null)')
        const d = await s.evaluate('window.__VOLTGET_WINDOW__?.download ?? null')
        if (k === kind && (download === null || d === download)) return s
      } catch {}
      s.close()
    }
    await sleep(300)
  }
  throw new Error(`no ${kind} window`)
}
let main
async function invoke(cmd, args = {}) {
  const r = await main.evaluate(`window.__TAURI_INTERNALS__.invoke(${JSON.stringify(cmd)}, ${JSON.stringify(args)}).then(v => ({ ok: v === undefined ? null : v }), e => ({ err: e }))`)
  if ('err' in r) throw new Error(`${cmd}: ${JSON.stringify(r.err)}`)
  return r.ok
}
async function shot(s, name) {
  await sleep(700)
  const { data } = await s.send('Page.captureScreenshot', { format: 'png', captureBeyondViewport: false })
  fs.writeFileSync(path.join(SHOTS, `${name}.png`), Buffer.from(data, 'base64'))
  log(`shot ${name}`)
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
  throw new Error(`download ${id} never reached the state wanted: ${s?.state} waiting=${JSON.stringify(s?.waiting)} retry=${JSON.stringify(s?.retry)} error=${JSON.stringify(s?.error)}`)
}

let app
async function main_() {
  fs.rmSync(WORK, { recursive: true, force: true })
  for (const d of [DATA, OUT, SHOTS]) fs.mkdirSync(d, { recursive: true })
  if (await fetch('http://127.0.0.1:5174/').then(() => true, () => false)) throw new Error('port 5174 is already served; stop that dev server first')
  const vite = start(process.execPath, [path.join(DESKTOP, 'node_modules', 'vite', 'bin', 'vite.js'), '--port', '5174', '--strictPort'], { cwd: DESKTOP })
  vite.stdout.on('data', () => {})
  await waitHttp('http://localhost:5174/', 60000)

  const sc = {}
  const sp = start(SCEN_EXE, ['--host', HOST, '--port', '47600'])
  readline.createInterface({ input: sp.stdout }).on('line', (l) => { try { const v = JSON.parse(l); if (v.name) sc[v.name] = { ...(sc[v.name] || {}), ...v } } catch {} })
  sp.ask = (c) => sp.stdin.write(c + '\n')
  while (!sc.ftp) await sleep(200)

  app = start(APP_EXE, [], { env: { ...process.env, VOLTGET_DEV_DATA: DATA, VOLTGET_DEV_NOTICES_IGNORE_QUIET: '1', WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${PORT}` } })
  app.stdout.on('data', () => {})
  await waitHttp(`http://127.0.0.1:${PORT}/json/version`, 60000)
  main = await windowOf('main', 60000)
  await invoke('set_download_dir', { dir: OUT })
  await invoke('ui_prefs_set', { patch: { theme: 'light', language: 'en' } })

  // A library in every state.
  const deep = path.join(OUT, 'Projects', 'Client Deliverables 2026', 'Quarter Three', 'Engineering Review Materials', 'Recordings')
  fs.mkdirSync(deep, { recursive: true })
  const running = await invoke('create_download', { request: request(sc.resume.url, deep, { file_name: 'Annual-Engineering-All-Hands-Recording-2026-Session-Three-Final-Edited-Version-With-Captions.mp4' }) })
  await invoke('lifecycle_watch', { id: running })
  const done = await invoke('create_download', { request: request(sc['redirect'].url, OUT, { file_name: 'Quarterly report 2026.pdf' }) })
  await until(done, (s) => s.state === 'completed')
  const paused = await invoke('create_download', { request: request(sc.known.url, OUT, { file_name: 'ubuntu-24.04.2-desktop-amd64.iso', policy: { ...request('', '').policy, limit_bps: 1024 * 1024 } }) })
  await until(paused, (s) => s.downloaded_bytes > 2 * 1024 * 1024)
  await invoke('pause_download', { id: paused })
  // A refused login waits for a login (A+B A8).
  const failed = await invoke('create_download', { request: request(sc.basic.url, OUT, { file_name: 'members-only-dataset.csv', login: { username: 'qa-user', password: 'wrong' } }) })
  await until(failed, (s) => s.waiting === 'credentials')
  // A data quota with some use, and a watched address (A8).
  await invoke('add_quota', { quota: { scope: { kind: 'all' }, period: { kind: 'monthly', reset_day: 1 }, limit_bytes: 50 * 1024 ** 3, enabled: true } })
  await invoke('add_watch', { watch: { url: sc.known.url, folder: null, file_name: 'weekly-dataset.bin', every_minutes: 24 * 60, policy: { kind: 'keep_last', count: 3 }, queue: null, enabled: true } })
  sp.ask('outage outage on')
  const retrying = await invoke('create_download', { request: request(sc.outage.url, OUT, { file_name: 'holiday-video-4k.mkv' }) })
  for (const n of ['podcast-episode-212.mp3', 'source-archive.tar.gz', 'VoltGetSetup-test.exe']) {
    await invoke('create_download', { request: request(sc.unknown.url, OUT, { file_name: n, start_immediately: false }) })
  }
  if (fs.existsSync(SEED_EXE)) {
    const seed = start(SEED_EXE, [path.join(WORK, 'seed'), '4000000', '--tracker-on', HOST])
    const got = {}
    readline.createInterface({ input: seed.stdout }).on('line', (l) => { const m = l.match(/^magnet\s+: (.+)$/); if (m) got.magnet = m[1].trim() })
    while (!got.magnet) await sleep(200)
    const t = await invoke('create_torrent_download', { create: { source: { magnet: got.magnet }, files: null, destination_dir: OUT, queue: null, category: null, route: null, start: true } })
    await until(t, (s) => s.state === 'completed', 120000).catch(() => log('torrent did not finish; photographed as is'))
  }
  await until(retrying, (s) => !!s.retry || s.waiting === 'retrying', 60000).catch(() => {})
  await sleep(2000)

  // The main window, in each look.
  await shot(main, 'main-light')
  await invoke('ui_prefs_set', { patch: { theme: 'dark' } })
  await shot(main, 'main-dark')
  await invoke('ui_prefs_set', { patch: { theme: 'light', language: 'ar' } })
  await sleep(800)
  await shot(main, 'main-ar')
  await invoke('ui_prefs_set', { patch: { language: 'en' } })
  await main.send('Emulation.setEmulatedMedia', { features: [{ name: 'forced-colors', value: 'active' }, { name: 'prefers-color-scheme', value: 'dark' }] })
  await shot(main, 'main-forced-colors')
  await main.send('Emulation.setEmulatedMedia', { features: [] })
  // A 1366 × 768 display at 150 %: about 900 × 480 CSS pixels of window.
  await main.send('Emulation.setDeviceMetricsOverride', { width: 900, height: 480, deviceScaleFactor: 1.5, mobile: false })
  await shot(main, 'main-small-150')
  await main.send('Emulation.clearDeviceMetricsOverride')

  // Every tool window, and a download's own windows.
  const progress = await windowOf('progress', 20000).catch(() => null)
  if (progress) await shot(progress, 'progress')
  for (const kind of ['network', 'queues', 'options', 'scheduler', 'browser', 'batch', 'add', 'about', 'watch', 'insights']) {
    await invoke('open_window', { request: { kind, title: kind, download: null, args: null } })
    const s = await windowOf(kind)
    await shot(s, `window-${kind}`)
    s.close()
  }
  await invoke('open_window', { request: { kind: 'options', title: 'options', download: null, args: { focus: 'quotas' } } })
  const quotas = await windowOf('options')
  await shot(quotas, 'window-options-quotas')
  await invoke('ui_prefs_set', { patch: { language: 'ar' } })
  await sleep(800)
  await shot(quotas, 'window-options-quotas-ar')
  await invoke('ui_prefs_set', { patch: { language: 'en' } })
  quotas.close()
  // The Vault's pages (Stage B), each asked for by name.
  for (const focus of ['rules', 'organization', 'providers', 'data', 'localApi']) {
    await invoke('open_window', { request: { kind: 'options', title: 'options', download: null, args: { focus } } })
    const page = await windowOf('options')
    await sleep(600)
    await shot(page, `window-options-${focus}`)
    page.close()
  }
  for (const [name, id] of [['properties-running', running], ['properties-login', failed]]) {
    await invoke('open_window', { request: { kind: 'properties', title: name, download: id, args: null } })
    const s = await windowOf('properties', 15000, id)
    await shot(s, name)
    s.close()
  }
  log(`screenshots in ${SHOTS}`)
  if (!keep) process.exit(0)
}
main_().catch((e) => { console.error('ABORT', e); process.exit(2) })
