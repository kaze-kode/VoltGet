// SPDX-License-Identifier: AGPL-3.0-only
// Phase 25, browsers: the real extension, in real headed Chrome, Edge, Brave
// and Firefox, handing downloads to the real desktop shell (the debug Tauri
// app with scratch app data) through the real native host.
//
//   node test-support/app-qa/browser-shell.mjs [chrome,edge,brave,firefox]
//
// Needs the debug app and qa_scenarios built (see full-app.mjs). Results go
// to %TEMP%\voltget-app-qa-browser\results-browser.json.
//
// The native host is registered with the app's own command and removed again
// at the end, however the run ends. Browser profiles are throwaway folders.
import { spawn, execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import readline from 'node:readline'
import { fileURLToPath, pathToFileURL } from 'node:url'

// RETIRED (owner, ENG-081 R3, 2026-10-22): a debug shell cannot serve a browser
// pipe (ENG-081), so this run cannot pass; real browsers are driven only
// against the W3-QA release build (R2, test-support/e2e/README.md). Kept in
// the tree until it is removed on purpose; it refuses to start.
console.error('browser-shell.mjs is retired (ENG-081 R3): real-browser runs use the W3-QA release build, see test-support/e2e/README.md')
process.exit(2)

const REPO = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..', '..')
const { Browser } = await import(pathToFileURL(path.join(REPO, 'test-support/e2e/cdp.mjs')).href)
const { Firefox } = await import(pathToFileURL(path.join(REPO, 'test-support/e2e/bidi.mjs')).href)
const EXTENSION = path.join(REPO, 'extensions/browser')
const DESKTOP = path.join(REPO, 'apps/desktop')
const APP_EXE = path.join(DESKTOP, 'src-tauri/target/debug/VoltGet.exe')
const SCEN_EXE = path.join(REPO, 'target/debug/examples/qa_scenarios.exe')
const WORK = path.join(os.tmpdir(), 'voltget-app-qa-browser')
const HERE = WORK
const DATA = path.join(WORK, 'appdata')
const OUT = path.join(WORK, 'downloads')
const PORT = 9334
const NM_DIR = path.join(process.env.LOCALAPPDATA, 'com.voltget.desktop', 'native-messaging')
const NM_EXISTED = fs.existsSync(NM_DIR)
const EXES = {
  chrome: 'C:/Program Files/Google/Chrome/Application/chrome.exe',
  edge: 'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe',
  brave: 'C:/Program Files/BraveSoftware/Brave-Browser/Application/brave.exe',
  firefox: 'C:/Program Files/Mozilla Firefox/firefox.exe'
}
const FF_ID = 'voltget@voltget.app'
const FF_UUID = '6c7b1f0e-3a52-4c1b-9d4e-2f8a7b6c5d4e'

const which = (process.argv[2] || 'chrome,edge,brave,firefox').split(',')
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
const log = (...a) => console.log(new Date().toISOString().slice(11, 19), ...a)
const results = []

function lanAddress() {
  for (const list of Object.values(os.networkInterfaces()))
    for (const a of list) if (a.family === 'IPv4' && !a.internal && !a.address.startsWith('169.254.')) return a.address
  throw new Error('no LAN address')
}
const HOST = lanAddress()

const children = []
const start = (cmd, args, opts = {}) => {
  const p = spawn(cmd, args, { stdio: ['pipe', 'pipe', 'pipe'], windowsHide: true, ...opts })
  p.stdout?.on('data', () => {})
  p.stderr?.on('data', () => {})
  children.push(p)
  return p
}
let registered = []
function cleanup() {
  for (const c of children) try { c.kill() } catch {}
  // Whatever happened: no VoltGet host left registered in any browser.
  const host = path.join(DESKTOP, 'src-tauri/target/debug/voltget-nm-host.exe')
  for (const b of registered) try { execFileSync(host, ['--unregister', b], { stdio: 'ignore' }) } catch {}
  if (!NM_EXISTED) try { fs.rmSync(NM_DIR, { recursive: true, force: true }) } catch {}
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

// ── the app, over CDP ──────────────────────────────────────────────────────
let cdp
async function mainWindow(ms) {
  const end = Date.now() + ms
  while (Date.now() < end) {
    try {
      const list = await (await fetch(`http://127.0.0.1:${PORT}/json/list`)).json()
      for (const t of list.filter((t) => t.type === 'page' && t.webSocketDebuggerUrl)) {
        const ws = new WebSocket(t.webSocketDebuggerUrl)
        await new Promise((res, rej) => { ws.onopen = res; ws.onerror = rej })
        let id = 0
        const pending = new Map()
        ws.onmessage = (e) => {
          const m = JSON.parse(e.data)
          const p = pending.get(m.id)
          if (p) { pending.delete(m.id); m.error ? p.reject(new Error(JSON.stringify(m.error))) : p.resolve(m.result) }
        }
        const evaluate = async (expression) => {
          const i = ++id
          ws.send(JSON.stringify({ id: i, method: 'Runtime.evaluate', params: { expression, awaitPromise: true, returnByValue: true } }))
          const r = await new Promise((resolve, reject) => pending.set(i, { resolve, reject }))
          if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description ?? 'threw')
          return r.result.value
        }
        try { if (await evaluate("!!document.querySelector('.sidebar') && !!window.__TAURI_INTERNALS__")) return { evaluate, close: () => ws.close() } } catch {}
        ws.close()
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
async function byUrl(url, since) {
  const snap = await invoke('get_snapshot')
  return snap.downloads.filter((d) => d.url === url && d.id > since)
}
async function lastId() {
  const snap = await invoke('get_snapshot')
  return snap.downloads.reduce((m, d) => Math.max(m, d.id), 0)
}
function sha256File(p) {
  return createHash('sha256').update(fs.readFileSync(p)).digest('hex')
}

// ── browsers: one small adapter each ───────────────────────────────────────
async function chromium(name, profile, downloads, origins) {
  fs.mkdirSync(path.join(profile, 'Default'), { recursive: true })
  fs.writeFileSync(path.join(profile, 'Default', 'Preferences'), JSON.stringify({
    download: { default_directory: downloads, prompt_for_download: false, directory_upgrade: true },
    savefile: { default_directory: downloads },
    browser: { has_seen_welcome_page: true },
    profile: { default_content_setting_values: { automatic_downloads: 1 } }
  }))
  const args = [`--user-data-dir=${profile}`, `--unsafely-treat-insecure-origin-as-secure=${origins.join(',')}`, '--remote-debugging-pipe', '--enable-unsafe-extension-debugging', '--no-first-run', '--no-default-browser-check', '--disable-search-engine-choice-screen', '--window-size=1100,800', 'about:blank']
  const b = name === 'edge' ? await Browser.launchOverPort(EXES[name], args, profile) : Browser.launch(EXES[name], args)
  await b.send('Target.setDiscoverTargets', { discover: true })
  const { id } = await b.send('Extensions.loadUnpacked', { path: EXTENSION })
  const target = await b.waitFor(async () => {
    const { targetInfos } = await b.send('Target.getTargets')
    return targetInfos.find((t) => t.type === 'service_worker' && t.url.startsWith(`chrome-extension://${id}/`))
  }, 20000, 'extension service worker')
  const sw = await b.attach(target.targetId)
  return {
    bg: (expr) => sw.eval(expr),
    open: async (url) => { await b.send('Target.createTarget', { url }) },
    browserItems: (url) => sw.eval(`chrome.downloads.search({ url: ${JSON.stringify(url)} })`),
    close: () => b.close()
  }
}

async function firefox(profile, downloads) {
  fs.mkdirSync(profile, { recursive: true })
  const prefs = {
    'extensions.webextensions.uuids': JSON.stringify({ [FF_ID]: FF_UUID }),
    'browser.download.dir': downloads,
    'browser.download.folderList': 2,
    'browser.download.useDownloadDir': true,
    'browser.download.always_ask_before_handling_new_types': false,
    'browser.download.alwaysOpenPanel': false,
    'browser.shell.checkDefaultBrowser': false,
    'browser.aboutwelcome.enabled': false,
    'datareporting.policy.dataSubmissionEnabled': false,
    'app.update.auto': false,
    'app.update.disabledForTesting': true
  }
  fs.writeFileSync(path.join(profile, 'user.js'), Object.entries(prefs).map(([k, v]) => `user_pref(${JSON.stringify(k)}, ${JSON.stringify(v)});`).join('\n') + '\n')
  const ff = await Firefox.launch(EXES.firefox, profile, { headless: false })
  await ff.send('webExtension.install', { extensionData: { type: 'path', path: EXTENSION } })
  let ext = null
  const extPage = async () => {
    if (ext) return ext
    const { context } = await ff.send('browsingContext.create', { type: 'tab', background: true })
    await ff.send('browsingContext.navigate', { context, url: `moz-extension://${FF_UUID}/popup.html`, wait: 'complete' })
    return (ext = context)
  }
  const bg = async (expr) => ff.evalIn(await extPage(), `(async () => { const p = await browser.runtime.getBackgroundPage(); const { VG } = p; const chrome = p.browser; return await (${expr}) })()`)
  return {
    bg,
    open: async (url) => {
      const { context } = await ff.send('browsingContext.create', { type: 'tab' })
      ff.send('browsingContext.navigate', { context, url, wait: 'none' }).catch(() => {})
    },
    browserItems: (url) => bg(`chrome.downloads.search({ url: ${JSON.stringify(url)} })`),
    close: () => ff.close()
  }
}

// ── one browser, end to end ────────────────────────────────────────────────
async function runBrowser(name, scen) {
  const notes = []
  const t0 = Date.now()
  // A short path: Chrome's extension storage fails past MAX_PATH, and the
  // scratch folder alone is over 150 characters.
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), `vgqa-${name}-`))
  const downloads = path.join(dir, 'browser-downloads')
  fs.mkdirSync(downloads, { recursive: true })
  let br
  try {
    await invoke('browser_register', { browsers: [name] })
    registered.push(name)
    const status = (await invoke('browser_integration_status')).find((s) => s.browser === name)
    notes.push(`registered by the app (registered=${status?.registered}, host_installed=${status?.host_installed})`)

    const origins = [new URL(scen.known.url).origin, new URL(scen['redirect-target'].url).origin]
    br = name === 'firefox' ? await firefox(path.join(dir, 'profile'), downloads) : await chromium(name, path.join(dir, 'profile'), downloads, origins)

    const hello = await br.bg('VG.native.hello()')
    if (!hello.reachable) throw new Error('the desktop app is not reachable: ' + JSON.stringify(hello))
    notes.push(`hello: reachable, app ${hello.appVersion}`)

    // Pairing, approved in the desktop app as the user would.
    const req = await br.bg('VG.native.pairRequest()')
    if (req.type !== 'pair_pending') throw new Error('pair request: ' + req.type)
    let pend
    for (let i = 0; i < 40 && !pend; i++) {
      pend = (await invoke('browser_pending_pairings')).find((p) => p.pairing_id === req.data.pairing_id)
      if (!pend) await sleep(250)
    }
    if (!pend) throw new Error('the app never showed the pairing')
    if (pend.code !== req.data.code) throw new Error(`code ${pend.code} vs ${req.data.code}`)
    await invoke('browser_resolve_pairing', { pairingId: pend.pairing_id, approve: true })
    let poll
    for (let i = 0; i < 30; i++) {
      poll = await br.bg(`VG.native.pairPoll(${JSON.stringify(req.data.pairing_id)})`)
      if (poll.type !== 'pair_pending') break
      await sleep(300)
    }
    if (poll.type !== 'paired') throw new Error('pairing ended ' + poll.type)
    notes.push(`paired (code ${pend.code}, app saw ${pend.browser} ${pend.browser_version})`)

    // A plain-HTTP download: handed off, held for the user, then allowed.
    let since = await lastId()
    await br.open(scen.known.url)
    let job
    for (let i = 0; i < 120 && !job; i++) {
      job = (await byUrl(scen.known.url, since))[0]
      if (!job) await sleep(250)
    }
    if (!job) throw new Error('no download reached the app')
    const held = (await invoke('browser_held_downloads')).find((h) => h.download_id === job.id)
    notes.push(`handoff #${job.id}, ${held ? 'held for plain HTTP' : `not held (hold=${job.hold})`}`)
    if (held || job.hold) await invoke('browser_decide_insecure', { downloadId: job.id, decision: { action: 'download', trust_site: true } })
    let s
    for (let i = 0; i < 240; i++) {
      s = (await invoke('get_snapshot')).downloads.find((d) => d.id === job.id)
      if (s.state === 'completed' || s.state === 'failed') break
      await sleep(250)
    }
    if (s.state !== 'completed') throw new Error(`download ${s.state} ${JSON.stringify(s.error)}`)
    if (sha256File(s.destination) !== scen.known.sha256) throw new Error('sha256 mismatch')
    const items = await br.browserItems(scen.known.url)
    if (items.some((i) => i.state === 'complete')) throw new Error('the browser completed its own copy too')
    notes.push('VoltGet completed it, sha256 ok; the browser kept no copy')

    // The site is trusted now: the next download runs without a prompt.
    since = await lastId()
    await br.open(scen['redirect-target'].url)
    job = null
    for (let i = 0; i < 120 && !job; i++) {
      job = (await byUrl(scen['redirect-target'].url, since))[0]
      if (!job) await sleep(250)
    }
    if (!job) throw new Error('second download never reached the app')
    for (let i = 0; i < 240; i++) {
      s = (await invoke('get_snapshot')).downloads.find((d) => d.id === job.id)
      if (s.state === 'completed' || s.state === 'failed' || s.hold) break
      await sleep(250)
    }
    if (s.hold) throw new Error('a trusted site was held again')
    if (s.state !== 'completed' || sha256File(s.destination) !== scen['redirect-target'].sha256) throw new Error(`second: ${s.state}`)
    notes.push('trusted site: second download ran without a prompt, sha256 ok')
    await invoke('remove_completed')
    results.push({ name, ok: true, secs: Math.round((Date.now() - t0) / 1000), notes })
    log(`PASS ${name}: ${notes.join('; ')}`)
  } catch (e) {
    results.push({ name, ok: false, notes, error: String(e.message || e) })
    log(`FAIL ${name}: ${e.message || e} | ${notes.join('; ')}`)
  } finally {
    try { await br?.close() } catch {}
    try { await invoke('browser_unregister', { browsers: [name] }); registered = registered.filter((b) => b !== name) } catch (e) { log(`unregister ${name}: ${e.message}`) }
    await sleep(1500)
    try { fs.rmSync(dir, { recursive: true, force: true, maxRetries: 20, retryDelay: 250 }) } catch {}
  }
}

async function main() {
  fs.rmSync(WORK, { recursive: true, force: true })
  fs.mkdirSync(OUT, { recursive: true })
  // node itself, not `cmd /c npx`: stopping it must stop the server (see
  // full-app.mjs, startVite). A server left from another run is refused.
  if (await fetch('http://127.0.0.1:5174/').then(() => true, () => false)) throw new Error('port 5174 is already served; stop that dev server first')
  const vite = start(process.execPath, [path.join(DESKTOP, 'node_modules', 'vite', 'bin', 'vite.js'), '--port', '5174', '--strictPort'], { cwd: DESKTOP })
  await waitHttp('http://localhost:5174/', 60000)
  if (vite.exitCode !== null) throw new Error('the dev server exited on start')
  const scen = {}
  const sp = start(SCEN_EXE, ['--host', HOST, '--port', '47500'])
  readline.createInterface({ input: sp.stdout }).on('line', (l) => { try { const v = JSON.parse(l); if (v.name) scen[v.name] = { ...(scen[v.name] || {}), ...v } } catch {} })
  const end = Date.now() + 30000
  while (!scen.ftp && Date.now() < end) await sleep(200)
  scen['redirect-target'] = { url: scen.redirect.target, sha256: scen.redirect.sha256 }
  fs.mkdirSync(DATA, { recursive: true })
  start(APP_EXE, [], { env: { ...process.env, VOLTGET_DEV_DATA: DATA, VOLTGET_DEV_NOTICES_IGNORE_QUIET: '1', WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${PORT}` } })
  await waitHttp(`http://127.0.0.1:${PORT}/json/version`, 60000)
  cdp = await mainWindow(60000)
  // Downloads the browser hands over go to the scratch folder, not the user's.
  await invoke('set_download_dir', { dir: OUT })
  log(`app up; download folder ${(await invoke('get_snapshot')).default_download_dir}`)
  for (const name of which) {
    if (!fs.existsSync(EXES[name])) { results.push({ name, ok: false, error: 'not installed' }); continue }
    log(`── ${name}`)
    await runBrowser(name, scen)
  }
  const pass = results.filter((r) => r.ok).length
  console.log(`\nbrowser → desktop shell: ${pass} passed, ${results.length - pass} failed`)
  fs.writeFileSync(path.join(HERE, 'results-browser.json'), JSON.stringify(results, null, 2))
  cleanup()
  process.exit(pass === results.length ? 0 : 1)
}
main().catch((e) => { console.error('ABORT', e); cleanup(); process.exit(2) })
