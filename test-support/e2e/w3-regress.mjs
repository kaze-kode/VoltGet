// SPDX-License-Identifier: AGPL-3.0-only
// ENG-079 (protected: browser interception and durable hand-off) regression suite on the W3-QA RELEASE build: the
// scenarios of e2e-browser.mjs, their own checks kept, with the retired e2e_app replaced by w3qa-app.mjs's events shim
// (ENG-081 R2, owner 2026-10-22; S3 2026-10-22: "the existing browser suite must still pass there"). Inside the D16
// session only (fixtures.d16Host), through v2-scratch/v2-wmi-run.ps1 (D16-RUNBOOK.md). Scenarios that need what the
// W3-QA app does not offer the driver report NOT PORTED - never PASS (none left since 2026-10-22: the media
// confirmation and the review are read in VoltGet's Add Download window by UI Automation).
//
//   node test-support/e2e/w3-regress.mjs --browser chrome|edge|brave|opera|vivaldi --ip <LAN IPv4>
//        --exe <W3-QA VoltGet.exe> --sha256 <its sha256> [--only a,b]
//
// (Below, the original header of e2e-browser.mjs.)
//
// Opera and Vivaldi read the native host's registration from Chrome's key and
// load the same unpacked extension. A browser that is not installed exits
// with code 3 ("not installed"), so a gate can record it as pending rather
// than failed.
//
// Launches the browser with a throwaway profile (never the user's profiles),
// loads the unpacked extension over CDP, and drives it against the real native
// host and a real Core + bridge (the e2e_app example). Every scenario checks
// both sides: what the browser did, and what VoltGet recorded.
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { Browser } from './cdp.mjs'
import { EXTENSION, REPO, registerHost, removeWorkDir, scenarioRunner, sleep, startPages } from './fixtures.mjs'
import { startE2eOrigins } from './w3-origins.mjs'
import { VoidRun, eventsShim, ownerDownloads, sameUrl, startW3qa } from './w3qa-app.mjs'

const EXPECTED_ID = 'bfgekemdofecmkneooondlpeaonfockl'

const local = (process.env.LOCALAPPDATA || '').split(String.fromCharCode(92)).join('/')
const BROWSERS = {
  chrome: ['C:/Program Files/Google/Chrome/Application/chrome.exe'],
  edge: ['C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe'],
  brave: ['C:/Program Files/BraveSoftware/Brave-Browser/Application/brave.exe'],
  // Both install per user by default.
  opera: [`${local}/Programs/Opera/opera.exe`, 'C:/Program Files/Opera/opera.exe', `${local}/Programs/Opera GX/opera.exe`],
  vivaldi: [`${local}/Vivaldi/Application/vivaldi.exe`, 'C:/Program Files/Vivaldi/Application/vivaldi.exe']
}

const argv = process.argv.slice(2)
const opt = (name) => {
  const i = argv.indexOf(name)
  return i >= 0 ? argv[i + 1] : undefined
}
const browserName = opt('--browser') || 'chrome'
const headless = argv.includes('--headless')
const only = opt('--only')
const w3ip = opt('--ip')
const w3exe = opt('--exe')
const w3sha = opt('--sha256')
if (!w3ip || !w3exe || !w3sha) {
  console.error('missing --ip, --exe or --sha256 (the W3-QA build)')
  process.exit(2)
}
if (!BROWSERS[browserName]) {
  console.error(`unknown browser: ${browserName}`)
  process.exit(2)
}
const exe = BROWSERS[browserName].find((p) => fs.existsSync(p))
if (!exe) {
  console.error(`not installed: ${browserName} (looked in ${BROWSERS[browserName].join(', ')})`)
  process.exit(3)
}

const log = (...a) => console.log(`[${browserName}]`, ...a)
const runner = scenarioRunner(log, only)
const scenario = runner.run
const results = runner.results
/** A scenario this port cannot run on W3-QA yet: recorded as NOT PORTED (ok: null), never as a pass. */
const notPorted = async (name, why) => {
  if (only && !only.split(',').includes(name)) return
  results.push({ name, ok: null, ms: 0, detail: 'NOT PORTED to W3-QA: ' + why })
  log(`NOT PORTED ${name} — ${why}`)
}

// ── the browser ─────────────────────────────────────────────────────────────
function prepareProfile(dir, downloads) {
  fs.mkdirSync(path.join(dir, 'Default'), { recursive: true })
  const prefs = {
    download: { default_directory: downloads, prompt_for_download: false, directory_upgrade: true },
    savefile: { default_directory: downloads },
    browser: { has_seen_welcome_page: true },
    // The suite downloads many files from one test host without a user
    // gesture; without this Chrome holds every download after the first for
    // an "allow multiple downloads" prompt (1 = allow, as a user would choose).
    profile: { default_content_setting_values: { automatic_downloads: 1 } },
    brave: { new_tab_page: { show_background_image: false } }
  }
  fs.writeFileSync(path.join(dir, 'Default', 'Preferences'), JSON.stringify(prefs))
}

// Test origins are plain HTTP on the LAN address. Chrome now blocks insecure
// downloads without telling extensions (the item stays in_progress with
// danger "safe" and chrome://downloads shows "blocked"), so the throwaway
// profile treats exactly these origins as secure. Nothing else is relaxed.
let testOrigins = []

async function launch(profileDir) {
  const args = [
    `--user-data-dir=${profileDir}`,
    `--unsafely-treat-insecure-origin-as-secure=${testOrigins.join(',')}`,
    '--remote-debugging-pipe',
    '--enable-unsafe-extension-debugging',
    '--no-first-run',
    '--no-default-browser-check',
    '--disable-search-engine-choice-screen',
    '--window-size=1200,860',
    'about:blank'
  ]
  if (headless) args.unshift('--headless=new')
  // Edge's msedge.exe is a launcher that exits after starting the browser.
  const b = browserName === 'edge' || browserName === 'opera' ? await Browser.launchOverPort(exe, args, profileDir) : Browser.launch(exe, args)
  await Promise.race([
    b.send('Target.setDiscoverTargets', { discover: true }),
    new Promise((_, reject) => setTimeout(() => reject(new Error(`${browserName} did not answer on the DevTools pipe within 30 s`)), 30000))
  ])
  return b
}

async function loadExtension(b) {
  const { id } = await b.send('Extensions.loadUnpacked', { path: EXTENSION })
  return id
}

async function worker(b, id) {
  const target = await b.waitFor(
    async () => {
      const { targetInfos } = await b.send('Target.getTargets')
      return targetInfos.find((t) => t.type === 'service_worker' && t.url.startsWith(`chrome-extension://${id}/`))
    },
    20000,
    'extension service worker'
  )
  return b.attach(target.targetId)
}

/** Wake the service worker if it was stopped, and return a session on it. */
async function wakeWorker(b, id) {
  const { targetInfos } = await b.send('Target.getTargets')
  if (!targetInfos.some((t) => t.type === 'service_worker' && t.url.startsWith(`chrome-extension://${id}/`))) {
    const { targetId } = await b.send('Target.createTarget', { url: `chrome-extension://${id}/popup.html` })
    await sleep(1500)
    await b.send('Target.closeTarget', { targetId })
  }
  return worker(b, id)
}

async function openPage(b, url, { browserContextId } = {}) {
  const params = { url }
  if (browserContextId) params.browserContextId = browserContextId
  const { targetId } = await b.send('Target.createTarget', params)
  const page = await b.attach(targetId)
  return { targetId, page }
}

/** What chrome://downloads shows the user, for diagnosing held downloads. */
async function downloadsPageText(b) {
  try {
    const { targetId } = await b.send('Target.createTarget', { url: 'chrome://downloads/' })
    const p = await b.attach(targetId)
    await sleep(1500)
    const shot = await p.send('Page.captureScreenshot', { format: 'png' })
    fs.writeFileSync(path.join(os.tmpdir(), `voltget-downloads-${Date.now()}.png`), Buffer.from(shot.data, 'base64'))
    const text = await p.eval(`(() => { const m = document.querySelector('downloads-manager'); if (!m) return 'no manager'; return Array.from(m.shadowRoot.querySelectorAll('downloads-item')).map((i) => i.shadowRoot.textContent.replace(/\s+/g, ' ').trim().slice(0, 240)).join(' | ') })()`)
    await b.send('Target.closeTarget', { targetId }).catch(() => {})
    return text
  } catch (e) {
    return 'unavailable: ' + e.message
  }
}

async function main() {
  const work = fs.mkdtempSync(path.join(os.tmpdir(), `voltget-e2e-${browserName}-`))
  const profile = path.join(work, 'profile')
  const browserDownloads = path.join(work, 'browser-downloads')
  // Most test files share a name. Scenarios that let the browser keep a
  // download start from an empty throwaway folder, so the file they check is
  // the one they caused rather than an earlier scenario's.
  const clearBrowserDownloads = () => {
    for (const f of fs.readdirSync(browserDownloads, { withFileTypes: true })) {
      if (f.isFile()) fs.rmSync(path.join(browserDownloads, f.name), { force: true })
    }
  }
  fs.mkdirSync(browserDownloads, { recursive: true })
  prepareProfile(profile, browserDownloads)

  // W3-QA first: it refuses unless D16, its SHA-256, a closed VoltGet and working input provenance hold.
  // W3 fix d: VoltGet's own downloads go to the work folder; the owner's Downloads are listed before and after.
  const ownerBefore = new Set(ownerDownloads())
  const w3 = await startW3qa({ exe: w3exe, sha256: w3sha, log, downloadDir: path.join(work, 'voltget-downloads') })
  // W3 fix c: every scenario starts clean and says what it left (the worker wake-up is added further down).
  runner.beforeEach = () => w3.isolate('before', runner.current)
  runner.afterEach = () => w3.isolate('after', runner.current)
  const register = opt('--register') || browserName
  log(`registering the W3-QA native host (D16 guard) for: ${register}`)
  registerHost(register)
  const e2e = await startE2eOrigins({ ip: w3ip })
  const ready = e2e.ready
  const app = eventsShim(w3, { log })

  const pages = await startPages(ready)
  const mediaPort = pages.mediaPort
  const hopUrl = pages.hopUrl
  testOrigins = pages.origins

  // Without the plain-HTTP scenario, trust the test host up front, as a user
  // would have after answering the prompt once.
  // W3-QA has no driver command for that: one hand-off is held and answered "Don't ask again" + "Download Anyway"
  // by real clicks, after pairing (below), as a user would once.
  const trustUpFront = only && !only.split(',').includes('plain_http_warning')

  let b = await launch(profile)
  let id
  let sw

  try {
    await scenario('install_and_startup', async () => {
      id = await loadExtension(b)
      if (id !== EXPECTED_ID) throw new Error(`extension id ${id}, expected ${EXPECTED_ID}`)
      sw = await worker(b, id)
      const version = await sw.eval('VG.VERSION')
      const detected = await sw.eval('VG.detectBrowser()')
      if (detected.browser !== (browserName === 'chrome' ? 'chrome' : browserName)) {
        throw new Error(`browser detected as ${detected.browser}`)
      }
      return `id ${id}, v${version}, detected ${detected.browser} ${detected.version}`
    })

    await scenario('native_messaging_hello', async () => {
      const hello = await sw.eval('VG.native.hello()')
      if (!hello.reachable) throw new Error('VoltGet not reachable: ' + JSON.stringify(hello))
      if (hello.paired) throw new Error('fresh profile reported as paired')
      return `reachable, app ${hello.appVersion}, unpaired`
    })

    await scenario('unpaired_requests_refused', async () => {
      const r = await sw.eval(`VG.native.request({type:'status'}, {auth:false})`)
      if (r.type !== 'unauthorized') throw new Error('status without token answered ' + r.type)
      return 'status without a token → unauthorized'
    })

    await scenario('pairing', async () => {
      // W3-QA: no auto-approval. The request first, then VoltGet must show the same code, then the user's real
      // click on Allow (w3qa-app eventsShim.approvePairing), then the poll.
      const pend = await sw.eval('VG.native.pairRequest()')
      if (pend.type !== 'pair_pending') throw new Error('pair request: ' + pend.type)
      const label = { chrome: 'Chrome', edge: 'Edge', brave: 'Brave', opera: 'Opera', vivaldi: 'Vivaldi' }[browserName] || browserName
      const allow = await app.approvePairing(pend.data.code, label)
      if (!allow.ok) throw new Error('UI PATH TO CONFIRM: pairing "Allow" not found: ' + allow.why)
      const outcome = await sw.eval(`(async () => {
        for (let i = 0; i < 30; i++) {
          const p = await VG.native.pairPoll(${JSON.stringify(pend.data.pairing_id)})
          if (p.type !== 'pair_pending') return { state: p.type, code: ${JSON.stringify(pend.data.code)}, token: !!(await VG.store.token()) }
          await new Promise(r => setTimeout(r, 400))
        }
        return { state: 'timeout' }
      })()`)
      if (outcome.state !== 'paired' || !outcome.token) throw new Error(JSON.stringify(outcome))
      const req = await app.waitEvent((e) => e.event === 'pairing_requested', 5000, 'pairing event')
      if (req.code !== outcome.code) throw new Error(`code mismatch ${req.code} vs ${outcome.code}`)
      const expectedKind = browserName === 'chrome' ? 'chrome' : browserName
      if (req.browser !== expectedKind) throw new Error(`VoltGet saw browser ${req.browser}`)
      const hello = await sw.eval('VG.native.hello()')
      if (!hello.paired) throw new Error('not paired after approval')
      return `code ${outcome.code} matched, VoltGet saw ${req.browser}`
    })

    if (trustUpFront) {
      await scenario('w3_trust_test_host', async () => {
        const url = ready.file_url + '?w3=trust-once'
        const idx = app.events.length
        const { targetId } = await openPage(b, url)
        const created = await app.waitEvent((e, i) => i >= idx && e.event === 'download_created' && sameUrl(e.url, url), 30000, 'the trust hand-off')
        await app.waitEvent((e, i) => i >= idx && e.event === 'download_held' && e.id === created.id, 10000, 'it to be held')
        app.command({ cmd: 'decide_insecure', id: created.id, decision: { action: 'download', trust_site: true } })
        const dec = await app.waitEvent((e, i) => i >= idx && e.event === 'insecure_decided' && e.id === created.id, 20000, 'the decision')
        await b.send('Target.closeTarget', { targetId }).catch(() => {})
        if (!dec.ok) throw new Error(dec.error)
        return `the test host trusted once by the user's answer ("Don't ask again for ${ready.ip}" + Download Anyway)`
      })
    }

    const since = () => app.events.length
    const after = (idx, pred) => (e, i) => i >= idx && pred(e)
    const waitNew = (idx, pred, timeoutMs, what) => app.waitEvent(after(idx, pred), timeoutMs, what)

    await scenario('plain_http_warning', async () => {
      // Test origins are plain HTTP and not yet trusted. VoltGet accepts the
      // handoff (so the browser can let go of its copy) but holds it for
      // "Connection isn't secure": nothing is fetched until the user decides.
      const warnUrl = ready.file_url + '?http=warn&token=query-secret'
      let idx = since()
      const { targetId: tabA } = await openPage(b, warnUrl)
      const created = await waitNew(idx, (e) => e.event === 'download_created' && sameUrl(e.url, warnUrl), 30000, 'handoff accepted')
      const held = await waitNew(idx, (e) => e.event === 'download_held' && e.id === created.id, 10000, 'the download to be held for the user')
      if (held.host !== ready.ip) throw new Error('prompt host ' + held.host)
      if (/query-secret|\/file/.test(held.prompt)) throw new Error('prompt shows more than the host: ' + held.prompt)
      await sleep(2500)
      if (app.events.slice(idx).some((e) => e.event === 'download_completed' && e.id === created.id)) throw new Error('a held download ran')
      const pending = await sw.eval('VG.store.pending()')
      if (Object.keys(pending).length) throw new Error('browser handoff not finished: ' + JSON.stringify(pending))
      const browserItems = await sw.eval(`chrome.downloads.search({ url: ${JSON.stringify(warnUrl)} })`)
      if (browserItems.some((i) => i.state === 'complete')) throw new Error('browser completed the file itself')
      await b.send('Target.closeTarget', { targetId: tabA }).catch(() => {})
      // "Cancel": removed, never fetched.
      app.command({ cmd: 'decide_insecure', id: created.id, decision: { action: 'cancel' } })
      const cancelled = await waitNew(idx, (e) => e.event === 'insecure_decided' && e.id === created.id, 10000, 'cancel decision')
      if (!cancelled.ok) throw new Error('cancel failed: ' + cancelled.error)

      // "Download anyway", don't ask again for this site.
      const anywayUrl = ready.file_url + '?http=anyway'
      idx = since()
      const { targetId: tabB } = await openPage(b, anywayUrl)
      const created2 = await waitNew(idx, (e) => e.event === 'download_created' && sameUrl(e.url, anywayUrl), 30000, 'second handoff')
      await waitNew(idx, (e) => e.event === 'download_held' && e.id === created2.id, 10000, 'second hold')
      app.command({ cmd: 'decide_insecure', id: created2.id, decision: { action: 'download', trust_site: true } })
      const done = await waitNew(idx, (e) => (e.event === 'download_completed' || e.event === 'download_failed') && e.id === created2.id, 60000, 'download after "Download anyway"')
      await b.send('Target.closeTarget', { targetId: tabB }).catch(() => {})
      if (done.event !== 'download_completed' || done.sha256 !== ready.file_sha256) throw new Error('after confirming: ' + JSON.stringify(done))
      if (app.events.slice(0).some((e) => e.event === 'download_completed' && e.id === created.id)) throw new Error('the cancelled download ran')
      return `held with host only (${held.host}), nothing fetched; Cancel removed it; Download anyway + trust site completed it (sha256 ok)`
    })

    await scenario('durable_handoff', async () => {
      const before = app.events.length
      const { targetId } = await openPage(b, ready.file_url)
      let created
      try {
        created = await app.waitEvent((e) => e.event === 'download_created' && sameUrl(e.url, ready.file_url), 30000, 'handoff accepted by VoltGet')
      } catch (e) {
        const items = await sw.eval('chrome.downloads.search({})').catch((x) => 'search failed: ' + x.message)
        const pending = await sw.eval('VG.store.pending()').catch((x) => 'pending failed: ' + x.message)
        throw new Error(
          [
            e.message,
            '  browser downloads: ' + JSON.stringify(items),
            '  pending: ' + JSON.stringify(pending),
            '  app events: ' + JSON.stringify(app.events.slice(-5)),
            '  files: ' + fs.readdirSync(browserDownloads).join(',')
          ].join('\n')
        )
      }
      const done = await app.waitEvent((e) => e.event === 'download_completed' && e.id === created.id, 60000, 'VoltGet download completed')
      if (done.sha256 !== ready.file_sha256) throw new Error('hash mismatch')
      // Browser side: the download was cancelled and erased, and nothing landed.
      const items = await sw.eval(`chrome.downloads.search({ url: ${JSON.stringify(ready.file_url)} })`)
      const leftovers = fs.readdirSync(browserDownloads).filter((f) => f.includes('voltget-e2e'))
      const pending = await sw.eval('VG.store.pending()')
      await b.send('Target.closeTarget', { targetId }).catch(() => {})
      if (items.some((i) => i.state === 'complete')) throw new Error('browser also completed the file')
      if (leftovers.length) throw new Error('browser wrote ' + leftovers.join(','))
      if (Object.keys(pending).length) throw new Error('pending handoff records left: ' + JSON.stringify(pending))
      void before
      return `VoltGet #${created.id} sha256 ok; browser item erased (${items.length} left), no browser file, no pending records`
    })

    // Every later scenario starts from a live worker session: a stopped or
    // reloaded worker must not cascade into unrelated failures.
    runner.beforeEach = async () => {
      sw = await wakeWorker(b, id)
      await w3.isolate('before', runner.current)
    }
    const shots = path.join(REPO, 'test-support', 'e2e', 'screenshots', browserName)
    fs.mkdirSync(shots, { recursive: true })

    await scenario('cookie_authenticated_handoff', async () => {
      await sw.eval(`chrome.cookies.set({ url: ${JSON.stringify(ready.cookie_url)}, name: 'vgsession', value: 'e2e-cookie-value' })`)
      // Plus a SameSite=Strict cookie for the same URL, and the download is
      // started from a page on another site. The browser leaves the Strict
      // cookie out of that cross-site request, so VoltGet must too: the origin
      // accepts only the exact header "vgsession=e2e-cookie-value" and refuses
      // a request carrying anything more.
      await sw.eval(`chrome.cookies.set({ url: ${JSON.stringify(ready.cookie_url)}, name: 'vgstrict', value: 'strict-only', sameSite: 'strict' })`)
      const idx = since()
      const { targetId } = await openPage(b, hopUrl(ready.cookie_url))
      const created = await waitNew(idx, (e) => e.event === 'download_created' && sameUrl(e.url, ready.cookie_url), 30000, 'cookie handoff').catch(async (err) => {
        // W3 fix f (2026-10-22): D16 session 5 timed out here with NO VoltGet job at all. Record why, at the moment
        // of the timeout: VoltGet's jobs and held prompts, its windows, the browser's own item for the URL, and the
        // extension's capture settings for that host. Nothing is answered or changed.
        const jobs = (() => { try { return w3.jobs().map((j) => ({ id: j.id, state: j.state, hold: j.hold ?? null, url: j.url })) } catch (e) { return { error: e.message } } })()
        const wins = (await w3.windows().catch(() => [])).map((w) => w.title)
        const item = await sw.eval(`chrome.downloads.search({}).then((l) => l.filter((d) => (d.finalUrl || d.url || '').includes(${JSON.stringify(new URL(ready.cookie_url).pathname)})).map((d) => ({ id: d.id, state: d.state, error: d.error ?? null, byExtension: d.byExtensionId ?? null })))`).catch((e) => ({ error: e.message }))
        const rule = await sw.eval(`VG.store.siteRule ? VG.store.siteRule(${JSON.stringify(new URL(ready.cookie_url).hostname)}) : 'n/a'`).catch((e) => ({ error: e.message }))
        log('cookie handoff timed out: state at the timeout', { voltget_jobs: jobs, voltget_windows: wins, browser_items: item, site_rule: rule })
        throw err
      })
      const done = await waitNew(idx, (e) => (e.event === 'download_completed' || e.event === 'download_failed') && e.id === created.id, 60000, 'cookie download result')
      await b.send('Target.closeTarget', { targetId }).catch(() => {})
      await sw.eval(`chrome.cookies.remove({ url: ${JSON.stringify(ready.cookie_url)}, name: 'vgstrict' })`)
      if (done.event !== 'download_completed') throw new Error('VoltGet download failed (Strict cookie sent?): ' + done.message)
      if (done.sha256 !== ready.cookie_sha256) throw new Error('hash mismatch')
      return 'origin demanded exactly the session cookie; VoltGet completed with it and without the cross-site Strict cookie, sha256 ok'
    })

    await scenario('per_site_disable', async () => {
      const host = ready.ip
      await sw.eval(`VG.store.setSiteRule(${JSON.stringify(host)}, false)`)
      const idx = since()
      const url = ready.file_url + '?site=off'
      clearBrowserDownloads()
      const { targetId } = await openPage(b, url)
      let item
      try {
        item = await b.waitFor(
          async () => (await sw.eval(`chrome.downloads.search({ url: ${JSON.stringify(url)} })`)).find((i) => i.state === 'complete'),
          40000,
          'browser to complete the download itself'
        )
      } catch (e) {
        const all = await sw.eval(`chrome.downloads.search({})`)
        throw new Error(e.message + ' — items: ' + JSON.stringify(all.map((i) => ({ url: i.url, state: i.state, error: i.error, danger: i.danger, paused: i.paused, bytes: i.bytesReceived }))) + ' — downloads page: ' + (await downloadsPageText(b)))
      }
      await b.send('Target.closeTarget', { targetId }).catch(() => {})
      await sleep(1000)
      const handed = app.events.slice(idx).some((e) => e.event === 'download_created' && sameUrl(e.url, url))
      await sw.eval(`VG.store.setSiteRule(${JSON.stringify(host)}, undefined)`)
      if (handed) throw new Error('a disabled site was still handed to VoltGet')
      return `site ${host} off → browser kept and completed it (${item.filename.split(/[\\/]/).pop()}); rule cleared`
    })

    // Phase 12 capture rules: each leaves the download with the browser.
    const browserKeeps = async (url, what) => {
      clearBrowserDownloads()
      const idx = since()
      const { targetId } = await openPage(b, url)
      await b.waitFor(
        async () => (await sw.eval(`chrome.downloads.search({ url: ${JSON.stringify(url)} })`)).find((i) => i.state === 'complete'),
        40000,
        'browser to complete ' + what
      )
      await b.send('Target.closeTarget', { targetId }).catch(() => {})
      await sleep(1000)
      if (app.events.slice(idx).some((e) => e.event === 'download_created' && sameUrl(e.url, url))) throw new Error(what + ' was still handed to VoltGet')
    }

    await scenario('file_type_rule', async () => {
      await sw.eval(`VG.store.updateSettings({ ignoreTypes: ['.VGTEST'] })`)
      try {
        await browserKeeps(ready.file_url + '?type=ignored', 'an ignored file type')
      } finally {
        await sw.eval(`VG.store.updateSettings({ ignoreTypes: [] })`)
      }
      return 'ignore ".VGTEST" → the browser kept and completed it; rule cleared'
    })

    await scenario('snooze', async () => {
      await sw.eval(`VG.store.updateSettings({ snoozeUntil: Date.now() + 120000 })`)
      try {
        await browserKeeps(ready.file_url + '?snoozed=1', 'a download during a snooze')
      } finally {
        await sw.eval(`VG.store.updateSettings({ snoozeUntil: 0 })`)
      }
      return 'a two-minute break → the browser kept and completed it; capture back on'
    })

    await scenario('download_with_browser_menu', async () => {
      const url = ready.file_url + '?via=browser-menu'
      clearBrowserDownloads()
      const idx = since()
      await sw.eval(`VG.menus.onClicked({ menuItemId: 'voltget-browser-download', linkUrl: ${JSON.stringify(url)}, pageUrl: 'http://${ready.ip}/page' }, { id: 1, url: 'http://${ready.ip}/page', incognito: false })`)
      try {
        await b.waitFor(
          async () => (await sw.eval(`chrome.downloads.search({ url: ${JSON.stringify(url)} })`)).find((i) => i.state === 'complete'),
          40000,
          'browser to download the link itself'
        )
      } catch (e) {
        const all = await sw.eval(`chrome.downloads.search({})`)
        throw new Error(e.message + ' — items: ' + JSON.stringify(all.map((i) => ({ url: i.url, state: i.state, error: i.error, by: i.byExtensionId }))) + ' — voltget: ' + JSON.stringify(app.events.slice(idx).filter((x) => sameUrl(x.url, url)).map((x) => x.event)))
      }
      await sleep(1000)
      if (app.events.slice(idx).some((e) => e.event === 'download_created' && sameUrl(e.url, url))) throw new Error('"Download with the browser" went to VoltGet')
      return '"Download with the browser" → the browser downloaded it, capture left it alone'
    })

    await scenario('alt_click_force_and_bypass', async () => {
      // Real input events (trusted), as a user's clicks are.
      const forceUrl = ready.file_url + '?via=alt-click'
      const bypassUrl = ready.file_url + '?via=alt-shift-click'
      const page = `http://${ready.ip}:${mediaPort}/links-page?a=${encodeURIComponent(forceUrl)}&b=${encodeURIComponent(bypassUrl)}`
      // Capture off: Alt+click must still send the link to VoltGet.
      await sw.eval(`VG.store.updateSettings({ capture: false })`)
      clearBrowserDownloads()
      const idx = since()
      const { targetId, page: p } = await openPage(b, page)
      try {
        await sleep(1500)
        const at = async (id) => p.eval(`(() => { const r = document.getElementById(${JSON.stringify(id)}).getBoundingClientRect(); return { x: r.x + r.width / 2, y: r.y + r.height / 2 } })()`)
        const click = async (id, modifiers) => {
          const { x, y } = await at(id)
          for (const type of ['mousePressed', 'mouseReleased']) await p.send('Input.dispatchMouseEvent', { type, x, y, button: 'left', clickCount: 1, modifiers })
        }
        await click('force', 1) // Alt
        const created = await waitNew(idx, (e) => e.event === 'download_created' && sameUrl(e.url, forceUrl), 20000, 'Alt+click to reach VoltGet')
        const done = await waitNew(idx, (e) => e.event === 'download_completed' && e.id === created.id, 60000, 'Alt+click download completed')
        if (done.sha256 !== ready.file_sha256) throw new Error('hash mismatch')
        if ((await sw.eval(`chrome.downloads.search({ url: ${JSON.stringify(forceUrl)} })`)).length) throw new Error('the browser also downloaded the Alt+clicked link')

        // Capture back on: Alt+Shift+click must leave it with the browser.
        await sw.eval(`VG.store.updateSettings({ capture: true })`)
        const idx2 = since()
        await click('bypass', 9) // Alt + Shift
        await b.waitFor(
          async () => (await sw.eval(`chrome.downloads.search({ url: ${JSON.stringify(bypassUrl)} })`)).find((i) => i.state === 'complete'),
          40000,
          'browser to download the Alt+Shift+clicked link'
        )
        await sleep(1000)
        if (app.events.slice(idx2).some((e) => e.event === 'download_created' && sameUrl(e.url, bypassUrl))) throw new Error('Alt+Shift+click went to VoltGet')

        // A click the page script makes is not the user's: the shortcut does
        // not act on it. (Chrome itself may still download an Alt+clicked
        // link; with capture off that download stays in the browser, so
        // anything reaching VoltGet would have come through the shortcut.)
        await sw.eval(`VG.store.updateSettings({ capture: false })`)
        const idx3 = since()
        await p.eval(`document.getElementById('force').dispatchEvent(new MouseEvent('click', { bubbles: true, cancelable: true, altKey: true }))`)
        await sleep(1500)
        if (app.events.slice(idx3).some((e) => e.event === 'download_created')) throw new Error('a synthetic Alt+click from the page reached VoltGet')
      } finally {
        await sw.eval(`VG.store.updateSettings({ capture: true })`)
        await b.send('Target.closeTarget', { targetId }).catch(() => {})
      }
      return 'capture off, Alt+click → VoltGet completed it (sha256 ok, the browser did not); Alt+Shift+click → the browser kept it; a page-made Alt+click did nothing'
    })

    await scenario('app_features_negotiated', async () => {
      await sw.eval(`VG.native.hello({ launch: false })`)
      const ua = await sw.eval(`VG.native.supports('user_agent')`)
      const cs = await sw.eval(`VG.native.supports('client_state')`)
      if (!ua || !cs) throw new Error('the app did not offer user_agent/client_state: ' + JSON.stringify({ ua, cs }))
      if (!(await sw.eval(`VG.native.supports('more_browsers')`))) throw new Error('the app did not offer more_browsers')
      const sent = await sw.eval(`VG.userAgent()`)
      if (!sent || !/Mozilla\//.test(sent)) throw new Error('no usable User-Agent: ' + sent)
      return 'hello_ok listed user_agent and client_state; the browser User-Agent is a plain header value'
    })

    await scenario('rejected_handoff_returns_to_browser', async () => {
      // VoltGet refuses this one (a loopback address). The browser download
      // must carry on and finish in the browser, not stay paused.
      const url = pages.localFileUrl()
      clearBrowserDownloads()
      const idx = since()
      const { targetId } = await openPage(b, url)
      const item = await b.waitFor(
        async () => (await sw.eval(`chrome.downloads.search({ url: ${JSON.stringify(url)} })`)).find((i) => i.state === 'complete'),
        40000,
        'browser to finish the download VoltGet refused'
      )
      await b.send('Target.closeTarget', { targetId }).catch(() => {})
      if (app.events.slice(idx).some((e) => e.event === 'download_created')) throw new Error('VoltGet created a download for a local address')
      if (item.bytesReceived !== pages.localFileSize) throw new Error('browser file incomplete: ' + item.bytesReceived)
      if (Object.keys(await sw.eval('VG.store.pending()')).length) throw new Error('handoff record left behind')
      return `VoltGet refused the handoff (loopback); the browser resumed and completed it (${item.bytesReceived} bytes); no record left`
    })

    // Owner Override 05: the menu sends the link itself for VoltGet's Add
    // Download window to confirm; nothing is created until the user does.
    await scenario('context_menu_link', async () => {
      const idx = since()
      const url = ready.file_url + '?via=menu'
      const page = `http://${ready.ip}/page`
      if (!(await sw.eval(`VG.native.supports('review')`))) throw new Error('the app did not offer review')
      await sw.eval(`VG.menus.onClicked({ menuItemId: 'voltget-download', linkUrl: ${JSON.stringify(url)}, pageUrl: ${JSON.stringify(page)} }, { id: 1, url: ${JSON.stringify(page)}, incognito: false })`)
      // W3-QA: the review opens VoltGet's Add Download window; its link field is read through UI Automation
      // (ValuePattern, read-only). The referrer is not shown there: extensions/tests/menus.test.js (items[0].referrer
      // === PAGE) covers it. (e2e_app reported both from the bridge event.)
      const add = await w3.waitWindow((w) => /^Add Download/.test(w.title), 20000, 'the Add Download window for the menu link')
      const field = await w3.getValue(add.hwnd, { aid: 'add-url' }, 5000)
      if (!field.ok || !sameUrl(String(field.value ?? ''), url)) throw new Error('UI PATH TO CONFIRM or wrong link: the Add window\'s link field (aid add-url) is ' + JSON.stringify(field))
      await sleep(2000)
      if (app.events.slice(idx).some((e) => e.event === 'download_created' && sameUrl(e.url, url))) throw new Error('created before the user confirmed')
      await w3.closeWindow(add.hwnd)
      return 'Download with VoltGet on a link → VoltGet\'s Add Download window holds the link (not the page; read by UIA); nothing created (referrer: menus.test.js)'
    })

    await scenario('private_window', async () => {
      // Allow the extension in private windows, as a user would.
      const { targetId: extPage } = await b.send('Target.createTarget', { url: 'chrome://extensions/' })
      const ext = await b.attach(extPage)
      await sleep(1500)
      await ext.eval(`new Promise((res, rej) => chrome.developerPrivate.updateExtensionConfiguration({ extensionId: ${JSON.stringify(id)}, incognitoAccess: true }, () => chrome.runtime.lastError ? rej(new Error(chrome.runtime.lastError.message)) : res(true)))`)
      await sleep(1500)
      // Changing the setting leaves a DevTools-loaded extension disabled
      // rather than reloading it; re-enable it the way the extensions page
      // does. Its storage is keyed by its fixed id, so pairing carries over.
      await ext.eval(`new Promise((res, rej) => chrome.management.setEnabled(${JSON.stringify(id)}, true, () => chrome.runtime.lastError ? rej(new Error(chrome.runtime.lastError.message)) : res(true)))`)
      await b.send('Target.closeTarget', { targetId: extPage }).catch(() => {})
      await sleep(1500)
      try {
        sw = await wakeWorker(b, id)
      } catch (e) {
        const { targetInfos } = await b.send('Target.getTargets')
        const { targetId: probe } = await b.send('Target.createTarget', { url: 'chrome://extensions/' })
        const pp = await b.attach(probe)
        await sleep(1500)
        const info = await pp.eval(`new Promise((res) => chrome.developerPrivate.getExtensionInfo(${JSON.stringify(id)}, (i) => res(i ? { state: i.state, incognito: i.incognitoAccess, errors: (i.runtimeErrors || []).map((x) => x.message), manifestErrors: (i.manifestErrors || []).map((x) => x.message) } : chrome.runtime.lastError && chrome.runtime.lastError.message)))`).catch((x) => x.message)
        throw new Error(e.message + ' — ' + JSON.stringify(info) + ' — targets: ' + JSON.stringify(targetInfos.map((t) => [t.type, t.url])))
      }
      if (!(await sw.eval('chrome.extension.isAllowedIncognitoAccess()'))) throw new Error('incognito access not granted')
      if (!(await sw.eval('VG.native.hello()')).paired) throw new Error('pairing lost across the reload')

      // Capture in private windows is off by default: the browser keeps it.
      const offUrl = ready.isolated_url + '?private=off'
      clearBrowserDownloads()
      const idxOff = since()
      let win = await sw.eval(`chrome.windows.create({ incognito: true, url: 'about:blank' })`)
      await sw.eval(`chrome.tabs.update(${win.tabs[0].id}, { url: ${JSON.stringify(offUrl)} })`)
      // What this proves is the extension's behaviour: with private capture
      // off it leaves the download entirely to the browser. Whether Chrome
      // then finishes it is Chrome's business: after a regular-window
      // download Chrome 153.0.8010.53 held an Incognito one at full size
      // behind its own save UI, and headless 153.0.8010.54 cancels it at 0
      // bytes itself (USER_CANCELED); Edge and Brave finish it. So the check
      // is that the browser has it, VoltGet never got it, no handoff record
      // exists, and the extension did not pause, cancel or erase it. The
      // extension cancels a browser download in one place only, after
      // VoltGet has accepted it (handoff.js `accepted`), and then erases it
      // too; an item that is still there, never handed over, with no record,
      // was cancelled by the browser.
      const offItem = await b
        .waitFor(
          async () => (await sw.eval(`chrome.downloads.search({ url: ${JSON.stringify(offUrl)} })`)).find((i) => i.bytesReceived > 0 || i.state === 'interrupted'),
          30000,
          'private download kept by the browser'
        )
        .catch(async (e) => {
          const items = await sw.eval(`chrome.downloads.search({ url: ${JSON.stringify(offUrl)} })`).catch(() => [])
          const seen = items.map((i) => ({ state: i.state, paused: i.paused, bytes: i.bytesReceived, error: i.error, incognito: i.incognito }))
          throw new Error(`${e.message}; browser items: ${JSON.stringify(seen)}; ${await sw.eval('navigator.userAgent')}`)
        })
      await sleep(8000)
      const [offNow] = await sw.eval(`chrome.downloads.search({ id: ${offItem.id} })`)
      if (!offNow || !offNow.incognito) throw new Error('download was not in the private window')
      if (Object.keys(await sw.eval('VG.store.pending()')).length) throw new Error('a handoff record exists for a private download with private capture off')
      if (app.events.slice(idxOff).some((e) => e.event === 'download_created' && sameUrl(e.url, offUrl))) {
        throw new Error('a private download was handed over with private capture off')
      }
      const browserCancelled = offNow.state === 'interrupted' && offNow.error === 'USER_CANCELED' && offNow.bytesReceived === 0
      if (offNow.paused || (offNow.state === 'interrupted' && !browserCancelled)) {
        throw new Error('private download was paused or cancelled: ' + JSON.stringify({ state: offNow.state, paused: offNow.paused, error: offNow.error }))
      }
      const offState = offNow.state
      // Leave no browser save UI behind for the next step.
      await sw.eval(`chrome.downloads.cancel(${offItem.id}).catch(() => {})`)
      await sw.eval(`chrome.downloads.erase({ id: ${offItem.id} })`).catch(() => {})
      await sw.eval(`chrome.windows.remove(${win.id})`).catch(() => {})

      // Turn it on. The origin accepts exactly the private-window cookie; a
      // normal-profile cookie for the same host would make it refuse.
      await sw.eval(`VG.store.updateSettings({ capturePrivate: true })`)
      // The incognito cookie store exists only while a private window is open.
      win = await sw.eval(`chrome.windows.create({ incognito: true, url: 'about:blank' })`)
      await sw.eval(`chrome.cookies.set({ url: ${JSON.stringify(ready.private_url)}, name: 'vgnormal', value: 'must-not-leak' })`)
      await sw.eval(`chrome.cookies.set({ url: ${JSON.stringify(ready.private_url)}, name: 'vgprivate', value: 'only-in-private', storeId: '1' })`)
      const idx = since()
      await sw.eval(`chrome.tabs.update(${win.tabs[0].id}, { url: ${JSON.stringify(ready.private_url)} })`)
      const created = await waitNew(idx, (e) => e.event === 'download_created' && sameUrl(e.url, ready.private_url), 30000, 'private handoff')
      const done = await waitNew(idx, (e) => (e.event === 'download_completed' || e.event === 'download_failed') && e.id === created.id, 60000, 'private download result')
      await sw.eval(`chrome.windows.remove(${win.id})`).catch(() => {})
      await sw.eval(`VG.store.updateSettings({ capturePrivate: false })`)
      if (done.event !== 'download_completed') throw new Error('private download failed (cookie leak or missing): ' + done.message)
      return `off by default → left to the browser (${offState}${offState === 'interrupted' ? ', cancelled by the browser itself' : ''}, no handoff); on → handed over with only the incognito cookie store (normal cookie not sent)`
    })

    const stopWorker = async () => {
      const { targetInfos } = await b.send('Target.getTargets')
      const t = targetInfos.find((x) => x.type === 'service_worker' && x.url.startsWith(`chrome-extension://${id}/`))
      if (!t) return
      // Closing a worker target over DevTools terminates the worker, which is
      // what the browser does to an idle MV3 worker. The native port closes
      // with it, exactly as in a real idle stop.
      await b.send('Target.closeTarget', { targetId: t.targetId })
      await b.waitFor(
        async () => !(await b.send('Target.getTargets')).targetInfos.some((x) => x.type === 'service_worker' && x.url.startsWith(`chrome-extension://${id}/`)),
        15000,
        'service worker to stop'
      )
    }

    const startSlowPaused = async (url) => {
      await sw.eval(`VG.store.updateSettings({ capture: false })`)
      const { targetId } = await openPage(b, url)
      const item = await b.waitFor(
        async () => (await sw.eval(`chrome.downloads.search({ url: ${JSON.stringify(url)} })`)).find((i) => i.state === 'in_progress' && i.bytesReceived > 0),
        30000,
        'slow browser download to start'
      )
      await sw.eval(`chrome.downloads.pause(${item.id})`)
      await sw.eval(`VG.store.updateSettings({ capture: true })`)
      await b.send('Target.closeTarget', { targetId }).catch(() => {})
      return item.id
    }

    await scenario('sw_restart_accepted_not_cancelled', async () => {
      // VoltGet accepted the handoff, then the worker died before cancelling
      // the browser's copy. The next start must finish the job.
      const itemId = await startSlowPaused(ready.slow_a_url)
      const handoffId = await sw.eval('crypto.randomUUID()')
      const idx = since()
      const answer = await sw.eval(`VG.native.request({ type: 'handoff', data: { handoff_id: ${JSON.stringify(handoffId)}, url: ${JSON.stringify(ready.slow_a_url)}, referrer: null, file_name: null, mime: null, total_bytes: null, private: false, cookies: [] } })`)
      if (answer.type !== 'handoff_accepted') throw new Error('setup handoff: ' + answer.type)
      await sw.eval(`VG.store.putPending({ handoffId: ${JSON.stringify(handoffId)}, downloadId: ${itemId}, stage: 'sent', createdAt: Date.now(), pausedByUs: true })`)
      await stopWorker()
      sw = await wakeWorker(b, id)
      await b.waitFor(async () => Object.keys(await sw.eval('VG.store.pending()')).length === 0, 20000, 'reconcile to clear the record')
      const items = await sw.eval(`chrome.downloads.search({ id: ${itemId} })`)
      // Cancelled, not merely paused (Firefox reports a paused download as interrupted too).
      if (items.length && (items[0].state !== 'interrupted' || items[0].paused)) throw new Error('browser copy not cancelled: ' + JSON.stringify({ state: items[0].state, paused: items[0].paused }))
      await waitNew(idx, (e) => e.event === 'download_created' && sameUrl(e.url, ready.slow_a_url), 5000, 'VoltGet job')
      return `worker stopped after acceptance → on restart the browser copy was cancelled/erased (${items.length ? items[0].state : 'erased'}) and the record cleared`
    })

    await scenario('sw_restart_never_accepted', async () => {
      // The worker died after pausing but before sending: VoltGet never heard
      // of it. The browser download must be resumed, not left paused.
      const itemId = await startSlowPaused(ready.slow_b_url)
      const idx = since()
      const handoffId = await sw.eval('crypto.randomUUID()')
      await sw.eval(`VG.store.putPending({ handoffId: ${JSON.stringify(handoffId)}, downloadId: ${itemId}, stage: 'pausing', createdAt: Date.now() })`)
      await stopWorker()
      sw = await wakeWorker(b, id)
      await b.waitFor(async () => Object.keys(await sw.eval('VG.store.pending()')).length === 0, 20000, 'reconcile to clear the record')
      const [item] = await sw.eval(`chrome.downloads.search({ id: ${itemId} })`)
      if (!item || item.paused) throw new Error('browser download left paused: ' + JSON.stringify(item))
      if (app.events.slice(idx).some((e) => e.event === 'download_created' && sameUrl(e.url, ready.slow_b_url))) throw new Error('VoltGet created a download it never accepted')
      await sw.eval(`chrome.downloads.cancel(${itemId})`).catch(() => {})
      return `unknown to VoltGet → browser download resumed (state ${item.state}, paused ${item.paused}), no VoltGet job`
    })

    await scenario('media_detection', async () => {
      const page = `http://${ready.ip}:${mediaPort}/media-page`
      const { targetId } = await openPage(b, page)
      const [tab] = await b.waitFor(async () => {
        const t = await sw.eval(`chrome.tabs.query({ url: ${JSON.stringify(page)} })`)
        return t.length ? t : null
      }, 10000, 'media tab')
      const media = await b.waitFor(async () => {
        const list = await sw.eval(`VG.store.media(${tab.id})`)
        const kinds = new Set(list.map((m) => m.kind))
        return kinds.has('hls') && kinds.has('dash') && kinds.has('video') ? list : null
      }, 20000, 'HLS, DASH and direct media to be detected')
      await b.send('Target.closeTarget', { targetId }).catch(() => {})
      if (media.some((m) => /\.ts(\?|$)/.test(m.url))) throw new Error('a stream segment was listed')
      return media.map((m) => `${m.kind}${m.size ? ' ' + m.size + 'B' : ''}`).join(', ') + '; .ts segment ignored'
    })

    await scenario('floating_grabber', async () => {
      const page = `http://${ready.ip}:${mediaPort}/grabber-page?src=${encodeURIComponent(ready.file_url + '?via=grabber')}`
      const { targetId, page: p } = await openPage(b, page)
      await sleep(2500)
      const box = await p.eval(`(() => { const r = document.querySelector('video').getBoundingClientRect(); return { x: r.x, y: r.y, w: r.width, h: r.height, vw: innerWidth } })()`)
      await p.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: box.x + box.w / 2, y: box.y + box.h / 2 })
      await sleep(600)
      const present = await p.eval(`!!document.querySelector('voltget-grabber')`)
      if (!present) throw new Error('grabber did not appear over the video')
      const shot1 = await p.send('Page.captureScreenshot', { format: 'png' })
      fs.writeFileSync(path.join(shots, 'grabber-button.png'), Buffer.from(shot1.data, 'base64'))
      // media_v2 split button at the video's top-right, 10px inset, 30px tall:
      // Download (the recommended choice) and, at its end, the choices caret.
      const cx = box.x + box.w - 10 - 14
      const by = box.y + 10 + 15
      const idx = since()
      for (const type of ['mousePressed', 'mouseReleased']) await p.send('Input.dispatchMouseEvent', { type, x: cx, y: by, button: 'left', clickCount: 1 })
      // The menu is VoltGet's own analysis (media_analyze), the recommended choice focused first.
      await sleep(2500)
      const shot2 = await p.send('Page.captureScreenshot', { format: 'png' })
      fs.writeFileSync(path.join(shots, 'grabber-menu.png'), Buffer.from(shot2.data, 'base64'))
      await p.send('Input.dispatchKeyEvent', { type: 'keyDown', key: 'Enter', code: 'Enter', windowsVirtualKeyCode: 13, text: '\r' })
      await p.send('Input.dispatchKeyEvent', { type: 'keyUp', key: 'Enter', code: 'Enter', windowsVirtualKeyCode: 13 })
      // VoltGet confirms a media choice before anything exists.
      // W3-QA: the confirmation is VoltGet's Add Download window (read by UIA: its host and the choice it names).
      const shown = await app.awaitMediaConfirm(ready.ip)
      if (!shown.host_shown || shown.choice === null) throw new Error('unexpected confirmation (UI PATH TO CONFIRM): ' + JSON.stringify(shown))
      await sleep(1000)
      if (app.events.slice(idx).some((e) => e.event === 'download_created')) throw new Error('a download was created before it was confirmed')
      await app.confirmMedia(shown, 'now')
      const url = ready.file_url + '?via=grabber'
      const created = await waitNew(idx, (e) => e.event === 'download_created' && sameUrl(e.url, url), 15000, 'grabber send')
      await sleep(500)
      const shot3 = await p.send('Page.captureScreenshot', { format: 'png' })
      fs.writeFileSync(path.join(shots, 'grabber-sent.png'), Buffer.from(shot3.data, 'base64'))

      // The grabber runs in the page's renderer. Drive the background's message
      // handler as a content script of this tab would: a URL the frame never
      // loaded is refused, and another frame is not shown this frame's media.
      const tab = (await sw.eval(`chrome.tabs.query({})`)).find((t) => t.url === page)
      if (!tab) throw new Error('grabber tab not found')
      const sender = (frameId) => `{ id: chrome.runtime.id, url: ${JSON.stringify(page)}, frameId: ${frameId}, tab: { id: ${tab.id}, url: ${JSON.stringify(page)}, incognito: false } }`
      const forgedUrl = ready.isolated_url + '?via=forged'
      const idxForged = since()
      const forged = await sw.eval(`handleMessage({ type: 'grabber_add', item: { url: ${JSON.stringify(forgedUrl)}, kind: 'file' } }, ${sender(0)})`)
      if (forged.ok || forged.reason !== 'not_detected') throw new Error('grabber accepted a URL the page never loaded: ' + JSON.stringify(forged))
      const ownMedia = await sw.eval(`handleMessage({ type: 'grabber_media' }, ${sender(0)})`)
      const otherFrame = await sw.eval(`handleMessage({ type: 'grabber_media' }, ${sender(99)})`)
      if (!ownMedia.items.length || otherFrame.items.length) throw new Error(`frame media not isolated: own ${ownMedia.items.length}, other ${otherFrame.items.length}`)
      await sleep(1500)
      if (app.events.slice(idxForged).some((e) => e.event === 'download_created')) throw new Error('VoltGet created a download for a forged grabber URL')

      await b.send('Target.closeTarget', { targetId }).catch(() => {})
      return `grabber shown over <video>, VoltGet's choices opened, recommended chosen with the keyboard → confirmation (${shown.choice}; host shown), nothing created before it, confirmed → VoltGet #${created.id}; forged URL refused (not_detected); other frames see none of this frame's media; screenshots saved`
    })

    await scenario('stream_quality_download', async () => {
      // A page whose player loads a two-variant HLS stream. The grabber offers
      // VoltGet's choices (media_v2): the recommended 720p first, then 360p
      // under Video. The user picks 360p with the keyboard and confirms; VoltGet
      // must fetch exactly the 360p rendition, decrypt it and join it.
      const page = `http://${ready.ip}:${mediaPort}/stream-page`
      const { targetId, page: p } = await openPage(b, page)
      const tab = await b.waitFor(async () => (await sw.eval(`chrome.tabs.query({})`)).find((t) => t.url === page), 10000, 'stream tab')
      await b.waitFor(async () => (await sw.eval(`VG.store.media(${tab.id})`)).some((m) => m.kind === 'hls'), 15000, 'the HLS stream to be detected')
      const box = await p.eval(`(() => { const r = document.querySelector('video').getBoundingClientRect(); return { x: r.x, y: r.y, w: r.width, h: r.height } })()`)
      await p.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: box.x + box.w / 2, y: box.y + box.h / 2 })
      await sleep(600)
      // The choices caret at the end of the media_v2 split button.
      const cx = box.x + box.w - 10 - 14
      const by = box.y + 10 + 15
      await p.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: cx, y: by })
      const idx = since()
      for (const type of ['mousePressed', 'mouseReleased']) await p.send('Input.dispatchMouseEvent', { type, x: cx, y: by, button: 'left', clickCount: 1 })
      await sleep(2500)
      const key = async (key, code, vk, text) => {
        await p.send('Input.dispatchKeyEvent', { type: 'keyDown', key, code, windowsVirtualKeyCode: vk, ...(text ? { text } : {}) })
        await p.send('Input.dispatchKeyEvent', { type: 'keyUp', key, code, windowsVirtualKeyCode: vk })
      }
      // The recommended choice is focused; one step down is the other rendition.
      await key('ArrowDown', 'ArrowDown', 40)
      const shot = await p.send('Page.captureScreenshot', { format: 'png' })
      fs.writeFileSync(path.join(shots, 'grabber-quality-menu.png'), Buffer.from(shot.data, 'base64'))
      await key('Enter', 'Enter', 13, '\r')
      const shown = await app.awaitMediaConfirm(ready.ip)
      if (!/^360p\b/.test(shown.choice ?? '')) {
        await app.confirmMedia(shown, 'cancel').catch(() => {})
        throw new Error('the keyboard choice was not 360p (UI PATH TO CONFIRM if null): ' + JSON.stringify(shown))
      }
      if (app.events.slice(idx).some((e) => e.event === 'download_created')) throw new Error('a download was created before it was confirmed')
      await app.confirmMedia(shown, 'now')
      // W3-QA: the confirmed choice is the one new download (e2e_app returned its id from the confirm command).
      const created = await waitNew(idx, (e) => e.event === 'download_created', 15000, 'stream sent to VoltGet')
      const done = await waitNew(idx, (e) => (e.event === 'download_completed' || e.event === 'download_failed') && e.id === created.id, 60000, 'stream download result')
      await b.send('Target.closeTarget', { targetId }).catch(() => {})
      if (done.event !== 'download_completed') throw new Error('stream download failed: ' + done.message)
      if (done.sha256 === pages.streamSha256[720]) throw new Error('VoltGet downloaded 720p, not the 360p chosen')
      if (done.sha256 !== pages.streamSha256[360]) throw new Error('output does not match the 360p stream')
      if (!/\.ts$/.test(done.path)) throw new Error('unexpected output ' + done.path)
      return `grabber offered VoltGet's choices; ${shown.choice} chosen with the keyboard and confirmed in VoltGet by a real click → VoltGet fetched only that rendition, decrypted AES-128, joined MPEG-TS (${path.basename(done.path)}, sha256 matches)`
    })

    await scenario('popup_ui', async () => {
      const { targetId, page: p } = await openPage(b, `chrome-extension://${id}/popup.html`)
      await p.send('Emulation.setDeviceMetricsOverride', { width: 360, height: 600, deviceScaleFactor: 2, mobile: false })
      for (const scheme of ['dark', 'light']) {
        await p.send('Emulation.setEmulatedMedia', { features: [{ name: 'prefers-color-scheme', value: scheme }] })
        await sleep(1500)
        const shot = await p.send('Page.captureScreenshot', { format: 'png' })
        fs.writeFileSync(path.join(shots, `popup-${scheme}.png`), Buffer.from(shot.data, 'base64'))
      }
      const state = await p.eval(`({ main: !document.getElementById('panelMain').hidden, status: document.getElementById('statusText').textContent })`)
      await b.send('Target.closeTarget', { targetId }).catch(() => {})
      if (!state.main) throw new Error('popup did not show the connected view: ' + JSON.stringify(state))
      return `connected view shown ("${state.status}"); dark and light screenshots saved`
    })

    await scenario('profile_separation', async () => {
      // A second profile: its own browser instance and user-data-dir.
      const profile2 = path.join(work, 'profile2')
      prepareProfile(profile2, browserDownloads)
      const b2 = await launch(profile2)
      try {
        const id2 = await loadExtension(b2)
        if (id2 !== id) throw new Error('different id in the second profile: ' + id2)
        const sw2 = await worker(b2, id2)
        const install1 = await sw.eval('VG.store.installId()')
        const install2 = await sw2.eval('VG.store.installId()')
        if (install1 === install2) throw new Error('profiles share an install id')
        const hello2 = await sw2.eval('VG.native.hello()')
        if (hello2.paired || (await sw2.eval('VG.store.token()'))) throw new Error('second profile inherited the pairing')

        // Pair profile 2 separately. W3-QA: the request, VoltGet shows its code, the user's real click on Allow.
        const idxPair = since()
        const pend2 = await sw2.eval('VG.native.pairRequest()')
        if (pend2.type !== 'pair_pending') throw new Error('second profile pair request: ' + pend2.type)
        const label2 = { chrome: 'Chrome', edge: 'Edge', brave: 'Brave', opera: 'Opera', vivaldi: 'Vivaldi' }[browserName] || browserName
        const allow2 = await app.approvePairing(pend2.data.code, label2)
        if (!allow2.ok) throw new Error('UI PATH TO CONFIRM: second pairing "Allow" not found: ' + allow2.why)
        const outcome = await sw2.eval(`(async () => {
          for (let i = 0; i < 30; i++) {
            const p = await VG.native.pairPoll(${JSON.stringify(pend2.data.pairing_id)})
            if (p.type !== 'pair_pending') return p.type
            await new Promise(r => setTimeout(r, 400))
          }
          return 'timeout'
        })()`)
        if (outcome !== 'paired') throw new Error('second profile pairing: ' + outcome)
        const req2 = await waitNew(idxPair, (e) => e.event === 'pairing_requested', 5000, 'second pairing event')
        if (req2.code !== pend2.data.code) throw new Error('VoltGet did not show the second profile\'s code: ' + JSON.stringify(req2))

        // Cookies do not cross profiles. Profile 1 holds a session cookie for
        // the test host; the isolated origin refuses any request carrying it.
        // Profile 2's download must reach VoltGet, and VoltGet's copy must not
        // carry profile 1's cookie either.
        await sw.eval(`chrome.cookies.set({ url: ${JSON.stringify(ready.isolated_url)}, name: 'vgsession', value: 'e2e-cookie-value' })`)
        const url = ready.isolated_url + '?profile=2'
        const idx = since()
        const { targetId } = await b2.send('Target.createTarget', { url })
        let created
        try {
          created = await waitNew(idx, (e) => e.event === 'download_created' && sameUrl(e.url, url), 30000, 'profile 2 handoff')
        } catch (e) {
          const items = await sw2.eval('chrome.downloads.search({})').catch((x) => x.message)
          const pending = await sw2.eval('VG.store.pending()').catch((x) => x.message)
          const token = await sw2.eval('VG.store.token().then(Boolean)').catch((x) => x.message)
          throw new Error(e.message + ' — items ' + JSON.stringify(items) + ' pending ' + JSON.stringify(pending) + ' token ' + token + ' events ' + JSON.stringify(app.events.slice(idx)))
        }
        const result = await waitNew(idx, (e) => (e.event === 'download_completed' || e.event === 'download_failed') && e.id === created.id, 60000, 'profile 2 download result')
        await b2.send('Target.closeTarget', { targetId }).catch(() => {})
        if (result.event !== 'download_completed' || result.sha256 !== ready.isolated_sha256) {
          throw new Error('profile 2 download did not complete cleanly (profile 1 cookie leak?): ' + JSON.stringify(result))
        }

        // Unpairing profile 2 leaves profile 1 paired.
        await sw2.eval(`VG.native.request({ type: 'unpair' }).then(() => VG.store.setToken(null))`)
        const after1 = await sw.eval('VG.native.hello()')
        const after2 = await sw2.eval('VG.native.hello()')
        if (!after1.paired || after2.paired) throw new Error(JSON.stringify({ after1, after2 }))
        return "separate install ids and pairings; profile 2's download completed at an origin that refuses profile 1's cookie; unpairing one left the other paired"
      } finally {
        await b2.close()
      }
    })

    await scenario('browser_restart_persistence', async () => {
      await sw.eval(`VG.store.setSiteRule('persist.example', false)`)
      const before = await sw.eval(`(async () => ({ install: await VG.store.installId(), token: !!(await VG.store.token()) }))()`)
      await b.close()
      b = await launch(profile)
      const again = await loadExtension(b)
      if (again !== id) throw new Error('extension id changed across restart: ' + again)
      // A DevTools-loaded extension that was disabled by a settings change in
      // the previous session comes back disabled; enable it as a user would.
      const { targetId: extPage } = await b.send('Target.createTarget', { url: 'chrome://extensions/' })
      const extp = await b.attach(extPage)
      await sleep(1500)
      const state = await extp.eval(`new Promise((res) => chrome.developerPrivate.getExtensionInfo(${JSON.stringify(id)}, (i) => res(i && i.state)))`)
      if (state !== 'ENABLED') {
        await extp.eval(`new Promise((res) => chrome.management.setEnabled(${JSON.stringify(id)}, true, () => res(true)))`)
        await sleep(1500)
      }
      await b.send('Target.closeTarget', { targetId: extPage }).catch(() => {})
      sw = await wakeWorker(b, id)
      const after = await sw.eval(`(async () => ({ install: await VG.store.installId(), token: !!(await VG.store.token()), rule: await VG.store.siteRule('persist.example') }))()`)
      const hello = await sw.eval('VG.native.hello()')
      if (after.install !== before.install || !after.token || after.rule !== false || !hello.paired) {
        throw new Error(JSON.stringify({ before, after, hello }))
      }
      return 'install id, pairing token and site rule survived a full browser restart; still paired'
    })
  } finally {
    // W3 fix d: nothing may have appeared in the owner's Downloads (names only; never deleted here).
    const ownerNew = ownerDownloads().filter((n) => !ownerBefore.has(n))
    if (ownerNew.length) {
      results.push({ name: 'owner_downloads_unchanged', ok: false, void: 'env', ms: 0, detail: `ENV FAIL: new in the owner's Downloads: ${JSON.stringify(ownerNew)}` })
      log(`ENV FAIL owner_downloads_unchanged — new in the owner's Downloads: ${JSON.stringify(ownerNew)}`)
    }
    const failed = results.filter((r) => r.ok === false)
    const notPortedN = results.filter((r) => r.ok === null).length
    await b.close()
    await app.stop()
    const w3stop = await w3.stop().catch((e) => ({ error: e.message }))
    const ran = results.filter((r) => r.ok !== null).length
    console.log(JSON.stringify({
      browser: browserName,
      app: 'W3-QA',
      exe_sha256: w3sha,
      // Not "the suite still passes on W3-QA" while any scenario is NOT PORTED (S3 2026-10-22: they stay open).
      verdict: `${ran}/${results.length} run, ${notPortedN} not run (NOT PORTED); ${results.filter((r) => r.ok === true).length} passed, ${failed.length} failed`,
      passed: results.filter((r) => r.ok === true).length,
      failed: failed.length,
      not_ported: notPortedN,
      semantics: [
        "download_held.host: set only if VoltGet's own window shows the host (UI Automation); e2e_app reported the bridge field",
        "download_held.prompt: UIA names in VoltGet's main window matching the query secret or the path, not the prompt payload",
        'URLs: matched with sameUrl (origin, path, query keys; secret-like values may be redacted by the local API)',
        "pairing: VoltGet must show the extension's code, then the user's real click on Allow (e2e_app auto-approved)",
        'download_completed.sha256: the file VoltGet reports, hashed from disk by the driver',
        'media confirmation (floating_grabber, stream_quality_download): VoltGet\'s Add Download window read by UIA (host shown, choice named), answered by a real click; the created download is the next download_created',
        'context_menu_link: the Add Download window\'s link field read by UIA (ValuePattern); the referrer is not shown there and is covered by extensions/tests/menus.test.js'
      ],
      retries: runner.retries,
      w3_stop: w3stop,
      results
    }, null, 2))
    pages.close()
    e2e.close()
    if (!failed.length) removeWorkDir(work, log)
    else log('kept work dir for inspection: ' + work)
    process.exitCode = failed.length ? 1 : 0
  }
}

main().catch((e) => {
  console.error(e)
  process.exit(e instanceof VoidRun ? 4 : 1)
})
