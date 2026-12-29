// SPDX-License-Identifier: AGPL-3.0-only
// ENG-079 / ENG-080 regression suite in FIREFOX on the W3-QA RELEASE build: the scenarios of e2e-firefox.mjs, their
// own checks kept, with the retired e2e_app replaced by w3qa-app.mjs's events shim (ENG-081 R2, owner 2026-10-22;
// S3 2026-10-22). Inside the D16 session only (fixtures.d16Host), through v2-scratch/v2-wmi-run.ps1. A scenario that
// cannot run here reports NOT PORTED (ok: null) - never PASS. context_menu_link: see the note at that scenario.
//
//   node test-support/e2e/w3-regress-firefox.mjs --ip <LAN IPv4> --exe <W3-QA VoltGet.exe> --sha256 <sha> [--only a,b]
//
// (Below, the original header of e2e-firefox.mjs.)
//
//   node test-support/e2e/e2e-firefox.mjs [--only a,b] [--headless]
//
// Firefox is validated on its own terms, not as "Chromium with another name":
// it runs the background as an event page, names cookie stores
// `firefox-default` / `firefox-private`, keeps private-window access as a
// per-add-on permission, and speaks WebDriver BiDi instead of the DevTools
// protocol. The scenarios check the same outcomes as the Chromium suite, on
// both sides: what Firefox did, and what VoltGet recorded.
//
// How the harness reaches into Firefox, and why each is fair:
// * The unpacked extension is installed over BiDi (`webExtension.install`) as a
//   temporary add-on with its real id `voltget@voltget.app`. Release Firefox only
//   installs signed add-ons permanently, so a temporary install is the only
//   way to load a development build.
// * The moz-extension UUID is fixed in the throwaway profile's prefs so the
//   extension's pages have a known address.
// * Background calls go through an extension page's
//   `runtime.getBackgroundPage()` — the extension's own API.
// * Browser-scope evaluation (`--remote-allow-system-access`) is used only for
//   what a user does in about:addons ("Run in Private Windows"), what Firefox
//   does to an idle event page (terminate it), and the colour-scheme override
//   for popup screenshots.
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { Firefox } from './bidi.mjs'
import { EXTENSION, REPO, registerHost, removeWorkDir, scenarioRunner, sleep, startPages } from './fixtures.mjs'
import { startE2eOrigins } from './w3-origins.mjs'
import { VoidRun, eventsShim, ownerDownloads, sameUrl, startW3qa } from './w3qa-app.mjs'

const FIREFOX = 'C:/Program Files/Mozilla Firefox/firefox.exe'
const ADDON_ID = 'voltget@voltget.app'
const UUID = '6c7b1f0e-3a52-4c1b-9d4e-2f8a7b6c5d4e'
const EXT_BASE = `moz-extension://${UUID}/`

const argv = process.argv.slice(2)
const opt = (name) => {
  const i = argv.indexOf(name)
  return i >= 0 ? argv[i + 1] : undefined
}
const headless = argv.includes('--headless')
const only = opt('--only')
const w3ip = opt('--ip')
const w3exe = opt('--exe')
const w3sha = opt('--sha256')
if (!w3ip || !w3exe || !w3sha) {
  console.error('missing --ip, --exe or --sha256 (the W3-QA build)')
  process.exit(2)
}
if (!fs.existsSync(FIREFOX)) {
  console.error('Firefox not found at ' + FIREFOX)
  process.exit(2)
}

const log = (...a) => console.log('[firefox]', ...a)
const runner = scenarioRunner(log, only)
const scenario = runner.run

function prepareProfile(dir, downloads) {
  fs.mkdirSync(dir, { recursive: true })
  const prefs = {
    // Known extension page address.
    'extensions.webextensions.uuids': JSON.stringify({ [ADDON_ID]: UUID }),
    // Downloads go straight to the throwaway folder without a dialog.
    'browser.download.dir': downloads,
    'browser.download.folderList': 2,
    'browser.download.useDownloadDir': true,
    'browser.download.always_ask_before_handling_new_types': false,
    'browser.download.alwaysOpenPanel': false,
    'browser.download.start_downloads_in_tmp_dir': false,
    'browser.download.panel.shown': true,
    // A quiet first run in a throwaway profile.
    'browser.shell.checkDefaultBrowser': false,
    'browser.aboutwelcome.enabled': false,
    'browser.startup.homepage_override.mstone': 'ignore',
    'startup.homepage_welcome_url': 'about:blank',
    'datareporting.policy.dataSubmissionEnabled': false,
    'toolkit.telemetry.reportingpolicy.firstRun': false,
    'app.update.auto': false,
    'app.update.disabledForTesting': true,
    'browser.tabs.warnOnClose': false,
    'browser.sessionstore.resume_from_crash': false
  }
  const lines = Object.entries(prefs).map(([k, v]) => `user_pref(${JSON.stringify(k)}, ${JSON.stringify(v)});`)
  fs.writeFileSync(path.join(dir, 'user.js'), lines.join('\n') + '\n')
}

/** Everything the scenarios need from one running Firefox profile. */
async function openFirefox(profileDir) {
  const ff = await Firefox.launch(FIREFOX, profileDir, { headless })
  const installed = await ff.send('webExtension.install', { extensionData: { type: 'path', path: EXTENSION } })
  const session = {
    ff,
    id: installed.extension,
    extContext: null,

    async chromeContext() {
      const { contexts } = await ff.send('browsingContext.getTree', { 'moz:scope': 'chrome' })
      const top = contexts.find((c) => c.url === 'chrome://browser/content/browser.xhtml')
      if (!top) throw new Error('no browser window')
      return top.context
    },

    /** Evaluate in the browser's own scope (see the header for what for). */
    async privileged(expression) {
      return ff.evalIn(await session.chromeContext(), expression)
    },

    /** An extension page to reach the background from; reopened on demand. */
    async extPage() {
      if (session.extContext) {
        try {
          const ok = await ff.evalIn(session.extContext, 'location.href.startsWith(' + JSON.stringify(EXT_BASE) + ')')
          if (ok) return session.extContext
        } catch {}
      }
      const { context } = await ff.send('browsingContext.create', { type: 'tab', background: true })
      await ff.send('browsingContext.navigate', { context, url: EXT_BASE + 'popup.html', wait: 'complete' })
      session.extContext = context
      return context
    },

    /**
     * Evaluate `expression` with the background page's globals in scope:
     * `VG`, `handleMessage`, and `browser`/`chrome` from the background.
     */
    async bg(expression) {
      const script = `(async () => {
          const bgPage = await browser.runtime.getBackgroundPage()
          const { VG, handleMessage } = bgPage
          const chrome = bgPage.browser
          return await (${expression})
        })()`
      try {
        return await ff.evalIn(await session.extPage(), script)
      } catch (e) {
        // Firefox can discard the harness's helper tab while a new profile
        // settles its first window. That is about the harness's own tab, not
        // the extension: reopen it and try once more. Any other error is real.
        if (!/no such frame|DiscardedBrowsingContext/.test(e.message)) throw e
        const lost = session.extContext
        const tabs = await ff
          .send('browsingContext.getTree', {})
          .then((t) => t.contexts.map((c) => `${c.context === lost ? '*' : ''}${c.url.slice(0, 60)}`))
          .catch((x) => ['getTree failed: ' + x.message])
        runner.noteRetry({ session: profileDir.endsWith('profile2') ? 'profile2' : 'profile1', call: expression.slice(0, 60), error: e.message.slice(0, 160), tabs })
        // A fresh tab can be discarded too while the window is still
        // settling: give it a moment, a few times, before calling it real.
        for (let attempt = 1; ; attempt++) {
          session.extContext = null
          await new Promise((r) => setTimeout(r, 500 * attempt))
          try {
            return await ff.evalIn(await session.extPage(), script)
          } catch (again) {
            if (attempt >= 4 || !/no such frame|DiscardedBrowsingContext/.test(again.message)) throw again
          }
        }
      }
    },

    /**
     * Open `url` in a new tab. `wait: 'none'` for a URL that is a download
     * (there is no page load to wait for); `'complete'` for a page.
     */
    async openTab(url, { wait = 'none' } = {}) {
      const { context } = await ff.send('browsingContext.create', { type: 'tab' })
      const nav = ff.send('browsingContext.navigate', { context, url, wait })
      if (wait === 'none') nav.catch(() => {})
      else await nav
      return context
    },

    /**
     * PNG of a tab as the user sees it. BiDi refuses screenshots of
     * extension pages (privileged), so this uses the browser's own tab
     * snapshot for those.
     */
    async screenshot(context) {
      const url = await ff.evalIn(context, 'location.href').catch(() => '')
      if (!url.startsWith(EXT_BASE)) {
        const { data } = await ff.send('browsingContext.captureScreenshot', { context })
        return Buffer.from(data, 'base64')
      }
      const dataUrl = await session.privileged(`(async () => {
        const b = gBrowser.browsers.find((x) => x.currentURI.spec === ${JSON.stringify(url)})
        const bmp = await b.browsingContext.currentWindowGlobal.drawSnapshot(null, window.devicePixelRatio, 'white')
        const canvas = document.createElementNS('http://www.w3.org/1999/xhtml', 'canvas')
        canvas.width = bmp.width
        canvas.height = bmp.height
        canvas.getContext('2d').drawImage(bmp, 0, 0)
        return canvas.toDataURL('image/png')
      })()`)
      return Buffer.from(dataUrl.split(',')[1], 'base64')
    },

    async closeTab(context) {
      await ff.send('browsingContext.close', { context }).catch(() => {})
    },

    /**
     * What Firefox does to an idle event page. An open extension page keeps
     * the event page alive, as it would for a user, so the harness's own page
     * is closed first.
     */
    async terminateBackground() {
      if (session.extContext) {
        await session.closeTab(session.extContext)
        session.extContext = null
      }
      // An open native messaging port normally vetoes suspension; the forced
      // form stands for the event page going away anyway (a crash, an update,
      // the browser closing) with the port and any handoff in flight.
      await session.privileged(`(async () => {
        const ext = WebExtensionPolicy.getByID(${JSON.stringify(ADDON_ID)}).extension
        await ext.terminateBackground({ disableResetIdleForTest: true })
        return true
      })()`)
      try {
        await ff.waitFor(
          () => session.privileged(`WebExtensionPolicy.getByID(${JSON.stringify(ADDON_ID)}).extension.backgroundState === 'stopped'`),
          15000,
          'event page to stop'
        )
      } catch (e) {
        throw new Error(e.message + ' (state ' + (await session.backgroundState()) + ')')
      }
    },

    async backgroundState() {
      return session.privileged(`WebExtensionPolicy.getByID(${JSON.stringify(ADDON_ID)}).extension.backgroundState`)
    },

    /** about:addons → "Run in Private Windows: Allow", which reloads the add-on. */
    async allowPrivateWindows() {
      await session.privileged(`(async () => {
        const { ExtensionPermissions } = ChromeUtils.importESModule('resource://gre/modules/ExtensionPermissions.sys.mjs')
        const { AddonManager } = ChromeUtils.importESModule('resource://gre/modules/AddonManager.sys.mjs')
        const id = ${JSON.stringify(ADDON_ID)}
        await ExtensionPermissions.add(id, { permissions: ['internal:privateBrowsingAllowed'], origins: [] }, WebExtensionPolicy.getByID(id).extension)
        const addon = await AddonManager.getAddonByID(id)
        await addon.reload()
        return true
      })()`)
      session.extContext = null
      await ff.waitFor(() => session.bg('VG.VERSION'), 20000, 'extension to come back after reload')
    },

    async close() {
      await ff.close()
    }
  }
  return session
}

async function main() {
  const work = fs.mkdtempSync(path.join(os.tmpdir(), 'voltget-e2e-firefox-'))
  const profile = path.join(work, 'profile')
  const browserDownloads = path.join(work, 'browser-downloads')
  fs.mkdirSync(browserDownloads, { recursive: true })
  const clearBrowserDownloads = () => {
    for (const f of fs.readdirSync(browserDownloads, { withFileTypes: true })) {
      if (f.isFile()) fs.rmSync(path.join(browserDownloads, f.name), { force: true })
    }
  }
  prepareProfile(profile, browserDownloads)

  // W3-QA first: it refuses unless D16, its SHA-256, a closed VoltGet and working input provenance hold.
  // W3 fix d: VoltGet's own downloads go to the work folder; the owner's Downloads are listed before and after.
  const ownerBefore = new Set(ownerDownloads())
  const w3 = await startW3qa({ exe: w3exe, sha256: w3sha, log, downloadDir: path.join(work, 'voltget-downloads') })
  // W3 fix c: every scenario starts clean and says what it left.
  runner.beforeEach = () => w3.isolate('before', runner.current)
  runner.afterEach = () => w3.isolate('after', runner.current)
  log('registering the W3-QA native host (D16 guard) for: firefox')
  registerHost('firefox')
  const e2e = await startE2eOrigins({ ip: w3ip })
  const ready = e2e.ready
  const app = eventsShim(w3, { log })
  const pages = await startPages(ready)

  const since = () => app.events.length
  const waitNew = (idx, pred, timeoutMs, what) => app.waitEvent((e, i) => i >= idx && pred(e), timeoutMs, what)
  const shots = path.join(REPO, 'test-support', 'e2e', 'screenshots', 'firefox')
  fs.mkdirSync(shots, { recursive: true })
  const saveShot = async (session, context, name) => {
    fs.writeFileSync(path.join(shots, name), await session.screenshot(context))
  }

  // W3-QA has no driver command for that: after pairing, one hand-off is held and answered "Don't ask again" +
  // "Download Anyway" by real clicks, as a user would once.
  const trustUpFront = only && !only.split(',').includes('plain_http_warning')

  let s = await openFirefox(profile)
  const bg = (expr) => s.bg(expr)

  try {
    await scenario('install_and_startup', async () => {
      if (s.id !== ADDON_ID) throw new Error(`extension id ${s.id}, expected ${ADDON_ID}`)
      const info = await bg(`(async () => ({
        version: VG.VERSION,
        detected: await VG.detectBrowser(),
        firefox: VG.isFirefox(),
        hosts: await chrome.permissions.contains({ origins: ['http://*/*', 'https://*/*'] }),
        state: VG.native.state
      }))()`)
      if (info.detected.browser !== 'firefox' || !info.firefox) throw new Error('browser detected as ' + JSON.stringify(info.detected))
      if (!info.hosts) throw new Error('host permissions not granted')
      return `id ${s.id}, v${info.version}, detected firefox ${info.detected.version}, event page ${await s.backgroundState()}, host access granted`
    })

    await scenario('native_messaging_hello', async () => {
      const hello = await bg('VG.native.hello()')
      if (!hello.reachable) throw new Error('VoltGet not reachable: ' + JSON.stringify(hello))
      if (hello.paired) throw new Error('fresh profile reported as paired')
      return `reachable, app ${hello.appVersion}, unpaired`
    })

    await scenario('unpaired_requests_refused', async () => {
      const r = await bg(`VG.native.request({ type: 'status' }, { auth: false })`)
      if (r.type !== 'unauthorized') throw new Error('status without token answered ' + r.type)
      return 'status without a token → unauthorized'
    })

    await scenario('pairing', async () => {
      // W3-QA: no auto-approval. The request, VoltGet shows the same code, the user's real click on Allow, the poll.
      const pend = await bg('VG.native.pairRequest()')
      if (pend.type !== 'pair_pending') throw new Error('pair request: ' + pend.type)
      const allow = await app.approvePairing(pend.data.code, 'Firefox')
      if (!allow.ok) throw new Error('UI PATH TO CONFIRM: pairing "Allow" not found: ' + allow.why)
      const outcome = await bg(`(async () => {
        for (let i = 0; i < 30; i++) {
          const p = await VG.native.pairPoll(${JSON.stringify(pend.data.pairing_id)})
          if (p.type !== 'pair_pending') return { state: p.type, code: ${JSON.stringify(pend.data.code)}, token: !!(await VG.store.token()) }
          await new Promise((r) => setTimeout(r, 400))
        }
        return { state: 'timeout' }
      })()`)
      if (outcome.state !== 'paired' || !outcome.token) throw new Error(JSON.stringify(outcome))
      const req = await app.waitEvent((e) => e.event === 'pairing_requested', 5000, 'pairing event')
      if (req.code !== outcome.code) throw new Error(`code mismatch ${req.code} vs ${outcome.code}`)
      if (req.browser !== 'firefox') throw new Error(`VoltGet saw browser ${req.browser}`)
      if (!(await bg('VG.native.hello()')).paired) throw new Error('not paired after approval')
      return `code ${outcome.code} matched, VoltGet saw firefox`
    })

    if (trustUpFront) {
      await scenario('w3_trust_test_host', async () => {
        const url = ready.file_url + '?w3=trust-once'
        const idx = app.events.length
        const tab = await s.openTab(url)
        const created = await app.waitEvent((e, i) => i >= idx && e.event === 'download_created' && sameUrl(e.url, url), 30000, 'the trust hand-off')
        await app.waitEvent((e, i) => i >= idx && e.event === 'download_held' && e.id === created.id, 10000, 'it to be held')
        app.command({ cmd: 'decide_insecure', id: created.id, decision: { action: 'download', trust_site: true } })
        const dec = await app.waitEvent((e, i) => i >= idx && e.event === 'insecure_decided' && e.id === created.id, 20000, 'the decision')
        await s.closeTab(tab).catch(() => {})
        if (!dec.ok) throw new Error(dec.error)
        return `the test host trusted once by the user's answer ("Don't ask again for ${ready.ip}" + Download Anyway)`
      })
    }

    await scenario('plain_http_warning', async () => {
      // Test origins are plain HTTP and not yet trusted. VoltGet accepts the
      // handoff (so the browser can let go of its copy) but holds it for
      // "Connection isn't secure": nothing is fetched until the user decides.
      const warnUrl = ready.file_url + '?http=warn&token=query-secret'
      let idx = since()
      const tabA = await s.openTab(warnUrl)
      const created = await waitNew(idx, (e) => e.event === 'download_created' && sameUrl(e.url, warnUrl), 30000, 'handoff accepted')
      const held = await waitNew(idx, (e) => e.event === 'download_held' && e.id === created.id, 10000, 'the download to be held for the user')
      if (held.host !== ready.ip) throw new Error('prompt host ' + held.host)
      if (/query-secret|\/file/.test(held.prompt)) throw new Error('prompt shows more than the host: ' + held.prompt)
      await sleep(2500)
      if (app.events.slice(idx).some((e) => e.event === 'download_completed' && e.id === created.id)) throw new Error('a held download ran')
      const pending = await bg('VG.store.pending()')
      if (Object.keys(pending).length) throw new Error('Firefox handoff not finished: ' + JSON.stringify(pending))
      const browserItems = await bg(`chrome.downloads.search({ url: ${JSON.stringify(warnUrl)} })`)
      if (browserItems.some((i) => i.state === 'complete')) throw new Error('Firefox completed the file itself')
      await s.closeTab(tabA)
      // "Cancel": removed, never fetched.
      app.command({ cmd: 'decide_insecure', id: created.id, decision: { action: 'cancel' } })
      const cancelled = await waitNew(idx, (e) => e.event === 'insecure_decided' && e.id === created.id, 10000, 'cancel decision')
      if (!cancelled.ok) throw new Error('cancel failed: ' + cancelled.error)

      // "Download anyway", don't ask again for this site.
      const anywayUrl = ready.file_url + '?http=anyway'
      idx = since()
      const tabB = await s.openTab(anywayUrl)
      const created2 = await waitNew(idx, (e) => e.event === 'download_created' && sameUrl(e.url, anywayUrl), 30000, 'second handoff')
      await waitNew(idx, (e) => e.event === 'download_held' && e.id === created2.id, 10000, 'second hold')
      app.command({ cmd: 'decide_insecure', id: created2.id, decision: { action: 'download', trust_site: true } })
      const done = await waitNew(idx, (e) => (e.event === 'download_completed' || e.event === 'download_failed') && e.id === created2.id, 60000, 'download after "Download anyway"')
      await s.closeTab(tabB)
      if (done.event !== 'download_completed' || done.sha256 !== ready.file_sha256) throw new Error('after confirming: ' + JSON.stringify(done))
      if (app.events.slice(0).some((e) => e.event === 'download_completed' && e.id === created.id)) throw new Error('the cancelled download ran')
      return `held with host only (${held.host}), nothing fetched; Cancel removed it; Download anyway + trust site completed it (sha256 ok)`
    })

    await scenario('durable_handoff', async () => {
      const idx = since()
      clearBrowserDownloads()
      const tab = await s.openTab(ready.file_url)
      const created = await waitNew(idx, (e) => e.event === 'download_created' && sameUrl(e.url, ready.file_url), 30000, 'handoff accepted by VoltGet')
      const done = await waitNew(idx, (e) => e.event === 'download_completed' && e.id === created.id, 60000, 'VoltGet download completed')
      if (done.sha256 !== ready.file_sha256) throw new Error('hash mismatch')
      await s.ff.waitFor(async () => Object.keys(await bg('VG.store.pending()')).length === 0, 15000, 'pending record to clear')
      await sleep(1500)
      const items = await bg(`chrome.downloads.search({ url: ${JSON.stringify(ready.file_url)} })`)
      const leftovers = fs.readdirSync(browserDownloads).filter((f) => f.includes('voltget-e2e'))
      await s.closeTab(tab)
      if (items.some((i) => i.state === 'complete')) throw new Error('Firefox also completed the file')
      if (leftovers.length) throw new Error('Firefox wrote ' + leftovers.join(','))
      return `VoltGet #${created.id} sha256 ok; Firefox's copy cancelled and erased (${items.length} left), no file on disk, no pending records`
    })

    runner.beforeEach = async () => {
      await s.extPage()
      await w3.isolate('before', runner.current)
    }

    await scenario('cookie_authenticated_handoff', async () => {
      await bg(`chrome.cookies.set({ url: ${JSON.stringify(ready.cookie_url)}, name: 'vgsession', value: 'e2e-cookie-value' })`)
      await bg(`chrome.cookies.set({ url: ${JSON.stringify(ready.cookie_url)}, name: 'vgstrict', value: 'strict-only', sameSite: 'strict' })`)
      const idx = since()
      const tab = await s.openTab(pages.hopUrl(ready.cookie_url))
      const created = await waitNew(idx, (e) => e.event === 'download_created' && sameUrl(e.url, ready.cookie_url), 30000, 'cookie handoff')
      const done = await waitNew(idx, (e) => (e.event === 'download_completed' || e.event === 'download_failed') && e.id === created.id, 60000, 'cookie download result')
      await s.closeTab(tab)
      await bg(`chrome.cookies.remove({ url: ${JSON.stringify(ready.cookie_url)}, name: 'vgstrict' })`)
      if (done.event !== 'download_completed') throw new Error('VoltGet download failed (Strict cookie sent?): ' + done.message)
      if (done.sha256 !== ready.cookie_sha256) throw new Error('hash mismatch')
      return 'started from another site: VoltGet sent the session cookie and not the Strict one (origin accepts only the exact header), sha256 ok'
    })

    await scenario('per_site_disable', async () => {
      const host = ready.ip
      await bg(`VG.store.setSiteRule(${JSON.stringify(host)}, false)`)
      const idx = since()
      const url = ready.file_url + '?site=off'
      clearBrowserDownloads()
      const tab = await s.openTab(url)
      const item = await s.ff.waitFor(
        async () => (await bg(`chrome.downloads.search({ url: ${JSON.stringify(url)} })`)).find((i) => i.state === 'complete'),
        40000,
        'Firefox to complete the download itself'
      )
      await s.closeTab(tab)
      await sleep(1000)
      const handed = app.events.slice(idx).some((e) => e.event === 'download_created' && sameUrl(e.url, url))
      await bg(`VG.store.setSiteRule(${JSON.stringify(host)}, undefined)`)
      if (handed) throw new Error('a disabled site was still handed to VoltGet')
      if (!fs.existsSync(item.filename)) throw new Error('Firefox reported complete but no file at ' + item.filename)
      return `site ${host} off → Firefox kept and completed it (${path.basename(item.filename)}); rule cleared`
    })

    // Phase 12 capture rules: each leaves the download with Firefox.
    const firefoxKeeps = async (url, what, start) => {
      clearBrowserDownloads()
      const idx = since()
      const tab = start ? null : await s.openTab(url)
      if (start) await start()
      await s.ff.waitFor(
        async () => (await bg(`chrome.downloads.search({ url: ${JSON.stringify(url)} })`)).find((i) => i.state === 'complete'),
        40000,
        'Firefox to complete ' + what
      )
      if (tab) await s.closeTab(tab)
      await sleep(1000)
      if (app.events.slice(idx).some((e) => e.event === 'download_created' && sameUrl(e.url, url))) throw new Error(what + ' was still handed to VoltGet')
    }

    await scenario('file_type_rule', async () => {
      await bg(`VG.store.updateSettings({ ignoreTypes: ['.VGTEST'] })`)
      try {
        await firefoxKeeps(ready.file_url + '?type=ignored', 'an ignored file type')
      } finally {
        await bg(`VG.store.updateSettings({ ignoreTypes: [] })`)
      }
      return 'ignore ".VGTEST" → Firefox kept and completed it; rule cleared'
    })

    await scenario('snooze', async () => {
      await bg(`VG.store.updateSettings({ snoozeUntil: Date.now() + 120000 })`)
      try {
        await firefoxKeeps(ready.file_url + '?snoozed=1', 'a download during a snooze')
      } finally {
        await bg(`VG.store.updateSettings({ snoozeUntil: 0 })`)
      }
      return 'a two-minute break → Firefox kept and completed it; capture back on'
    })

    await scenario('download_with_browser_menu', async () => {
      const url = ready.file_url + '?via=browser-menu'
      const page = `http://${ready.ip}/page`
      await firefoxKeeps(url, '"Download with the browser"', () =>
        bg(`VG.menus.onClicked({ menuItemId: 'voltget-browser-download', linkUrl: ${JSON.stringify(url)}, pageUrl: ${JSON.stringify(page)} }, { id: 1, url: ${JSON.stringify(page)}, incognito: false, cookieStoreId: 'firefox-default' })`)
      )
      return '"Download with the browser" → Firefox downloaded it, capture left it alone'
    })

    await scenario('app_features_negotiated', async () => {
      await bg(`VG.native.hello({ launch: false })`)
      const ua = await bg(`VG.native.supports('user_agent')`)
      const cs = await bg(`VG.native.supports('client_state')`)
      if (!ua || !cs) throw new Error('the app did not offer user_agent/client_state: ' + JSON.stringify({ ua, cs }))
      const sent = await bg(`VG.userAgent()`)
      if (!sent || !/Firefox\//.test(sent)) throw new Error('no usable User-Agent: ' + sent)
      return 'hello_ok listed user_agent and client_state; the Firefox User-Agent is a plain header value'
    })

    await scenario('rejected_handoff_returns_to_browser', async () => {
      // VoltGet refuses this one (a loopback address). Firefox's download must
      // carry on and finish, not stay paused (Firefox reports a paused
      // download as "interrupted").
      const url = pages.localFileUrl()
      clearBrowserDownloads()
      const idx = since()
      const tab = await s.openTab(url)
      const item = await s.ff
        .waitFor(
          async () => (await bg(`chrome.downloads.search({ url: ${JSON.stringify(url)} })`)).find((i) => i.state === 'complete'),
          40000,
          'Firefox to finish the download VoltGet refused'
        )
        .catch(async (e) => {
          const items = await bg(`chrome.downloads.search({})`).catch((x) => x.message)
          const pending = await bg('VG.store.pending()').catch((x) => x.message)
          throw new Error(e.message + ' — items ' + JSON.stringify(Array.isArray(items) ? items.map((i) => ({ url: i.url, state: i.state, paused: i.paused, error: i.error, bytes: i.bytesReceived })) : items) + ' pending ' + JSON.stringify(pending) + ' events ' + JSON.stringify(app.events.slice(idx)))
        })
      await s.closeTab(tab)
      if (app.events.slice(idx).some((e) => e.event === 'download_created')) throw new Error('VoltGet created a download for a local address')
      if (item.bytesReceived !== pages.localFileSize) throw new Error('Firefox file incomplete: ' + item.bytesReceived)
      if (Object.keys(await bg('VG.store.pending()')).length) throw new Error('handoff record left behind')
      return `VoltGet refused the handoff (loopback); Firefox kept the download (never paused there) and completed it (${item.bytesReceived} bytes); no record left`
    })

    await scenario('context_menu_link', async () => {
      const idx = since()
      const url = ready.file_url + '?via=menu'
      const page = `http://${ready.ip}/page`
      await bg(`VG.menus.onClicked({ menuItemId: 'voltget-download', linkUrl: ${JSON.stringify(url)}, pageUrl: ${JSON.stringify(page)} }, { id: 1, url: ${JSON.stringify(page)}, incognito: false, cookieStoreId: 'firefox-default' })`)
      // EXPECTATION CHANGED (S1 2026-10-22, flagged to S3): this suite expected a direct download, stale since Owner
      // Override 05 (the menu opens VoltGet's Add Download window for review; nothing is created until the user
      // confirms - the Chromium suite's context_menu_link and menus.test.js). Judged as the Chromium port does:
      // the Add window's link field by UIA; nothing created; the referrer is covered by menus.test.js.
      const add = await w3.waitWindow((w) => /^Add Download/.test(w.title), 20000, 'the Add Download window for the menu link')
      const field = await w3.getValue(add.hwnd, { aid: 'add-url' }, 5000)
      if (!field.ok || !sameUrl(String(field.value ?? ''), url)) throw new Error('UI PATH TO CONFIRM or wrong link: the Add window\'s link field (aid add-url) is ' + JSON.stringify(field))
      await sleep(2000)
      if (app.events.slice(idx).some((e) => e.event === 'download_created' && sameUrl(e.url, url))) throw new Error('created before the user confirmed')
      await w3.closeWindow(add.hwnd)
      return 'Download with VoltGet on a link → VoltGet\'s Add Download window holds the link (read by UIA); nothing created (expectation updated to Owner Override 05; referrer: menus.test.js)'
    })

    await scenario('private_window', async () => {
      if (await bg('chrome.extension.isAllowedIncognitoAccess()')) throw new Error('private access granted before the user allowed it')
      await s.allowPrivateWindows()
      if (!(await bg('chrome.extension.isAllowedIncognitoAccess()'))) throw new Error('private access not granted')
      if (!(await bg('VG.native.hello()')).paired) throw new Error('pairing lost across the add-on reload')

      // Off by default: the extension leaves a private download to Firefox.
      const offUrl = ready.isolated_url + '?private=off'
      clearBrowserDownloads()
      const idxOff = since()
      let win = await bg(`chrome.windows.create({ incognito: true, url: 'about:blank' })`)
      await bg(`chrome.tabs.update(${win.tabs[0].id}, { url: ${JSON.stringify(offUrl)} })`)
      const offItem = await s.ff.waitFor(
        async () => (await bg(`chrome.downloads.search({ url: ${JSON.stringify(offUrl)} })`)).find((i) => i.bytesReceived > 0),
        30000,
        'private download started by Firefox'
      )
      await sleep(6000)
      const [offNow] = await bg(`chrome.downloads.search({ id: ${offItem.id} })`)
      if (!offNow || !offNow.incognito) throw new Error('download was not in the private window: ' + JSON.stringify(offNow))
      if (offNow.paused || offNow.state === 'interrupted') throw new Error('private download was paused or cancelled: ' + JSON.stringify(offNow))
      if (Object.keys(await bg('VG.store.pending()')).length) throw new Error('a handoff record exists for a private download with private capture off')
      if (app.events.slice(idxOff).some((e) => e.event === 'download_created' && sameUrl(e.url, offUrl))) throw new Error('private download handed over with private capture off')
      const offState = offNow.state
      await bg(`chrome.downloads.erase({ id: ${offItem.id} })`).catch(() => {})
      await bg(`chrome.windows.remove(${win.id})`).catch(() => {})

      // On: handed over with only the private cookie store.
      await bg(`VG.store.updateSettings({ capturePrivate: true })`)
      win = await bg(`chrome.windows.create({ incognito: true, url: 'about:blank' })`)
      const privateTab = win.tabs[0]
      if (privateTab.cookieStoreId !== 'firefox-private') throw new Error('unexpected private cookie store ' + privateTab.cookieStoreId)
      await bg(`chrome.cookies.set({ url: ${JSON.stringify(ready.private_url)}, name: 'vgnormal', value: 'must-not-leak', storeId: 'firefox-default' })`)
      await bg(`chrome.cookies.set({ url: ${JSON.stringify(ready.private_url)}, name: 'vgprivate', value: 'only-in-private', storeId: 'firefox-private' })`)
      const idx = since()
      await bg(`chrome.tabs.update(${privateTab.id}, { url: ${JSON.stringify(ready.private_url)} })`)
      const created = await waitNew(idx, (e) => e.event === 'download_created' && sameUrl(e.url, ready.private_url), 30000, 'private handoff')
      const done = await waitNew(idx, (e) => (e.event === 'download_completed' || e.event === 'download_failed') && e.id === created.id, 60000, 'private download result')
      await bg(`chrome.windows.remove(${win.id})`).catch(() => {})
      await bg(`VG.store.updateSettings({ capturePrivate: false })`)
      if (done.event !== 'download_completed') throw new Error('private download failed (cookie leak or missing): ' + done.message)
      return `access off until allowed in about:addons; capture off → left to Firefox (${offState}, never paused/cancelled, no handoff); on → handed over with only firefox-private cookies`
    })

    const startSlowPaused = async (url) => {
      await bg(`VG.store.updateSettings({ capture: false })`)
      const tab = await s.openTab(url)
      const item = await s.ff.waitFor(
        async () => (await bg(`chrome.downloads.search({ url: ${JSON.stringify(url)} })`)).find((i) => i.state === 'in_progress' && i.bytesReceived > 0),
        30000,
        'slow Firefox download to start'
      )
      await bg(`chrome.downloads.pause(${item.id})`)
      await bg(`VG.store.updateSettings({ capture: true })`)
      await s.closeTab(tab)
      return item.id
    }

    await scenario('event_page_restart_accepted_not_cancelled', async () => {
      const itemId = await startSlowPaused(ready.slow_a_url)
      const handoffId = await bg('crypto.randomUUID()')
      const idx = since()
      const answer = await bg(`VG.native.request({ type: 'handoff', data: { handoff_id: ${JSON.stringify(handoffId)}, url: ${JSON.stringify(ready.slow_a_url)}, referrer: null, file_name: null, mime: null, total_bytes: null, private: false, cookies: [] } })`)
      if (answer.type !== 'handoff_accepted') throw new Error('setup handoff: ' + answer.type)
      await bg(`VG.store.putPending({ handoffId: ${JSON.stringify(handoffId)}, downloadId: ${itemId}, stage: 'sent', createdAt: Date.now(), pausedByUs: true })`)
      await s.terminateBackground()
      await s.ff.waitFor(async () => Object.keys(await bg('VG.store.pending()')).length === 0, 20000, 'reconcile to clear the record')
      const items = await bg(`chrome.downloads.search({ id: ${itemId} })`)
      // Cancelled, not merely paused (Firefox reports a paused download as interrupted too).
      if (items.length && (items[0].state !== 'interrupted' || items[0].paused)) throw new Error('Firefox copy not cancelled: ' + JSON.stringify({ state: items[0].state, paused: items[0].paused }))
      await waitNew(idx, (e) => e.event === 'download_created' && sameUrl(e.url, ready.slow_a_url), 5000, 'VoltGet job')
      return `event page terminated after acceptance → on restart Firefox's copy was cancelled (${items.length ? items[0].state : 'erased'}) and the record cleared`
    })

    await scenario('event_page_restart_never_accepted', async () => {
      const itemId = await startSlowPaused(ready.slow_b_url)
      const idx = since()
      const handoffId = await bg('crypto.randomUUID()')
      await bg(`VG.store.putPending({ handoffId: ${JSON.stringify(handoffId)}, downloadId: ${itemId}, stage: 'pausing', createdAt: Date.now() })`)
      await s.terminateBackground()
      try {
        await s.ff.waitFor(async () => Object.keys(await bg('VG.store.pending()')).length === 0, 20000, 'reconcile to clear the record')
      } catch (e) {
        const pending = await bg('VG.store.pending()').catch((x) => x.message)
        const [it] = await bg(`chrome.downloads.search({ id: ${itemId} })`).catch(() => [])
        throw new Error(e.message + ' — pending ' + JSON.stringify(pending) + ' item ' + JSON.stringify(it && { state: it.state, paused: it.paused, canResume: it.canResume, error: it.error }) + ' native ' + (await bg('VG.native.state').catch((x) => x.message)))
      }
      const [item] = await bg(`chrome.downloads.search({ id: ${itemId} })`)
      if (!item || item.paused) throw new Error('Firefox download left paused: ' + JSON.stringify(item))
      if (app.events.slice(idx).some((e) => e.event === 'download_created' && sameUrl(e.url, ready.slow_b_url))) throw new Error('VoltGet created a download it never accepted')
      await bg(`chrome.downloads.cancel(${itemId})`).catch(() => {})
      return `unknown to VoltGet → Firefox download resumed (state ${item.state}, paused ${item.paused}), no VoltGet job`
    })

    await scenario('media_detection', async () => {
      const page = `${pages.mediaBase}/media-page`
      const tab = await s.openTab(page, { wait: 'complete' })
      const tabs = await bg(`chrome.tabs.query({})`)
      const t = tabs.find((x) => x.url === page)
      if (!t) throw new Error('media tab not found')
      const media = await s.ff.waitFor(async () => {
        const list = await bg(`VG.store.media(${t.id})`)
        const kinds = new Set(list.map((m) => m.kind))
        return kinds.has('hls') && kinds.has('dash') && kinds.has('video') ? list : null
      }, 20000, 'HLS, DASH and direct media to be detected')
      // The popup lists the same media for this tab.
      const listed = await bg(`handleMessage({ type: 'tab_media', tabId: ${t.id} }, { id: chrome.runtime.id, url: chrome.runtime.getURL('popup.html') })`)
      await s.closeTab(tab)
      if (media.some((m) => /\.ts(\?|$)/.test(m.url))) throw new Error('a stream segment was listed')
      if (!listed.ok || listed.items.length !== media.length) throw new Error('popup list differs: ' + JSON.stringify(listed))
      return media.map((m) => `${m.kind}${m.size ? ' ' + m.size + 'B' : ''}`).join(', ') + '; .ts segment ignored; popup lists the same'
    })

    await scenario('floating_grabber', async () => {
      const src = ready.file_url + '?via=grabber'
      const page = `${pages.mediaBase}/grabber-page?src=${encodeURIComponent(src)}`
      const ctx = await s.openTab(page, { wait: 'complete' })
      await sleep(2500)
      const box = await s.ff.evalIn(ctx, `(() => { const r = document.querySelector('video').getBoundingClientRect(); return { x: r.x, y: r.y, w: r.width, h: r.height } })()`)
      const pointer = (actions) => s.ff.send('input.performActions', { context: ctx, actions: [{ type: 'pointer', id: 'mouse', parameters: { pointerType: 'mouse' }, actions }] })
      await pointer([{ type: 'pointerMove', x: Math.round(box.x + box.w / 2), y: Math.round(box.y + box.h / 2) }])
      await sleep(700)
      if (!(await s.ff.evalIn(ctx, `!!document.querySelector('voltget-grabber')`))) throw new Error('grabber did not appear over the video')
      await saveShot(s, ctx, 'grabber-button.png')
      // media_v2 split button at the video's top-right, 10px inset, 30px tall:
      // Download (the recommended choice) and, at its end, the choices caret.
      const cx = Math.round(box.x + box.w - 10 - 14)
      const by = Math.round(box.y + 10 + 15)
      const idx = since()
      await pointer([{ type: 'pointerMove', x: cx, y: by }, { type: 'pointerDown', button: 0 }, { type: 'pointerUp', button: 0 }])
      // The menu is VoltGet's own analysis (media_analyze), the recommended choice focused first.
      await sleep(2500)
      await saveShot(s, ctx, 'grabber-menu.png')
      await s.ff.send('input.performActions', { context: ctx, actions: [{ type: 'key', id: 'keyboard', actions: [{ type: 'keyDown', value: '' }, { type: 'keyUp', value: '' }] }] })
      // VoltGet confirms a media choice before anything exists.
      // W3-QA: the confirmation is VoltGet's Add Download window (read by UIA: its host and the choice it names).
      const shown = await app.awaitMediaConfirm(ready.ip)
      if (!shown.host_shown || shown.choice === null) throw new Error('unexpected confirmation (UI PATH TO CONFIRM): ' + JSON.stringify(shown))
      await sleep(1000)
      if (app.events.slice(idx).some((e) => e.event === 'download_created')) throw new Error('a download was created before it was confirmed')
      await app.confirmMedia(shown, 'now')
      const created = await waitNew(idx, (e) => e.event === 'download_created' && sameUrl(e.url, src), 15000, 'grabber send')
      await sleep(500)
      await saveShot(s, ctx, 'grabber-sent.png')

      // A page script cannot drive it: synthetic clicks on the host element do nothing.
      const idxSynthetic = since()
      await s.ff.evalIn(ctx, `(() => { const h = document.querySelector('voltget-grabber'); h.dispatchEvent(new MouseEvent('click', { bubbles: true })); return !h.shadowRoot })()`)

      const tabs = await bg(`chrome.tabs.query({})`)
      const t = tabs.find((x) => x.url === page)
      if (!t) throw new Error('grabber tab not found')
      const sender = (frameId) => `{ id: chrome.runtime.id, url: ${JSON.stringify(page)}, frameId: ${frameId}, tab: { id: ${t.id}, url: ${JSON.stringify(page)}, incognito: false, cookieStoreId: 'firefox-default' } }`
      const forged = await bg(`handleMessage({ type: 'grabber_add', item: { url: ${JSON.stringify(ready.isolated_url + '?via=forged')}, kind: 'file' } }, ${sender(0)})`)
      if (forged.ok || forged.reason !== 'not_detected') throw new Error('grabber accepted a URL the page never loaded: ' + JSON.stringify(forged))
      const own = await bg(`handleMessage({ type: 'grabber_media' }, ${sender(0)})`)
      const other = await bg(`handleMessage({ type: 'grabber_media' }, ${sender(99)})`)
      if (!own.items.length || other.items.length) throw new Error(`frame media not isolated: own ${own.items.length}, other ${other.items.length}`)
      await sleep(1500)
      if (app.events.slice(idxSynthetic).some((e) => e.event === 'download_created')) throw new Error('a synthetic event or forged URL created a download')
      const closedShadow = await s.ff.evalIn(ctx, `document.querySelector('voltget-grabber').shadowRoot === null`)
      await s.closeTab(ctx)
      if (!closedShadow) throw new Error('grabber shadow root is readable by the page')
      return `grabber over <video>, VoltGet's choices opened with real pointer input, recommended chosen with the keyboard → confirmation (${shown.choice}; host shown), nothing created before it, confirmed → VoltGet #${created.id}; shadow root closed to the page; forged URL refused; other frames see none of this frame's media; screenshots saved`
    })

    await scenario('stream_quality_download', async () => {
      // A page whose player loads a two-variant HLS stream. The grabber offers
      // qualities; the user picks 360p with the keyboard. VoltGet must fetch
      // exactly the 360p rendition, decrypt it and join it.
      const page = `${pages.mediaBase}/stream-page`
      const ctx = await s.openTab(page, { wait: 'complete' })
      const t = await s.ff.waitFor(async () => (await bg(`chrome.tabs.query({})`)).find((x) => x.url === page), 10000, 'stream tab')
      await s.ff.waitFor(async () => (await bg(`VG.store.media(${t.id})`)).some((m) => m.kind === 'hls'), 15000, 'the HLS stream to be detected')
      const box = await s.ff.evalIn(ctx, `(() => { const r = document.querySelector('video').getBoundingClientRect(); return { x: r.x, y: r.y, w: r.width, h: r.height } })()`)
      const pointer = (actions) => s.ff.send('input.performActions', { context: ctx, actions: [{ type: 'pointer', id: 'mouse', parameters: { pointerType: 'mouse' }, actions }] })
      await pointer([{ type: 'pointerMove', x: Math.round(box.x + box.w / 2), y: Math.round(box.y + box.h / 2) }])
      await sleep(700)
      // The choices caret at the end of the media_v2 split button.
      const cx = Math.round(box.x + box.w - 10 - 14)
      const by = Math.round(box.y + 10 + 15)
      const idx = since()
      await pointer([{ type: 'pointerMove', x: cx, y: by }, { type: 'pointerDown', button: 0 }, { type: 'pointerUp', button: 0 }])
      await sleep(2500)
      const keys = (values) => s.ff.send('input.performActions', { context: ctx, actions: [{ type: 'key', id: 'keyboard', actions: values.flatMap((v) => [{ type: 'keyDown', value: v }, { type: 'keyUp', value: v }]) }] })
      // The recommended choice (720p) is focused; one step down is 360p.
      await keys(['\uE015'])
      await saveShot(s, ctx, 'grabber-quality-menu.png')
      await keys(['\uE007'])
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
      await s.closeTab(ctx)
      if (done.event !== 'download_completed') throw new Error('stream download failed: ' + done.message)
      if (done.sha256 === pages.streamSha256[720]) throw new Error('VoltGet downloaded 720p, not the 360p chosen')
      if (done.sha256 !== pages.streamSha256[360]) throw new Error('output does not match the 360p stream')
      if (!/\.ts$/.test(done.path)) throw new Error('unexpected output ' + done.path)
      return `grabber offered VoltGet's choices; ${shown.choice} chosen with the keyboard and confirmed in VoltGet by a real click → VoltGet fetched only that rendition, decrypted AES-128, joined MPEG-TS (${path.basename(done.path)}, sha256 matches)`
    })

    await scenario('popup_ui', async () => {
      const { context } = await s.ff.send('browsingContext.create', { type: 'tab' })
      await s.ff.send('browsingContext.setViewport', { context, viewport: { width: 360, height: 600 }, devicePixelRatio: 2 })
      const shotsTaken = []
      try {
        for (const [scheme, value] of [['dark', 0], ['light', 1]]) {
          await s.privileged(`Services.prefs.setIntPref('layout.css.prefers-color-scheme.content-override', ${value}), true`)
          await s.ff.send('browsingContext.navigate', { context, url: EXT_BASE + 'popup.html', wait: 'complete' })
          await sleep(1800)
          const dark = await s.ff.evalIn(context, `matchMedia('(prefers-color-scheme: dark)').matches`)
          if (dark !== (scheme === 'dark')) throw new Error('colour scheme override did not apply for ' + scheme)
          await saveShot(s, context, `popup-${scheme}.png`)
          shotsTaken.push(scheme)
        }
      } finally {
        await s.privileged(`Services.prefs.clearUserPref('layout.css.prefers-color-scheme.content-override'), true`).catch(() => {})
      }
      const state = await s.ff.evalIn(context, `({ main: !document.getElementById('panelMain').hidden, status: document.getElementById('statusText').textContent, hostPanel: !!document.getElementById('panelFirefoxHosts') && !document.getElementById('panelFirefoxHosts').hidden })`)
      await s.closeTab(context)
      if (!state.main) throw new Error('popup did not show the connected view: ' + JSON.stringify(state))
      return `connected view shown ("${state.status}"), host-access panel hidden; ${shotsTaken.join(' and ')} screenshots saved`
    })

    await scenario('profile_separation', async () => {
      const profile2 = path.join(work, 'profile2')
      prepareProfile(profile2, browserDownloads)
      const s2 = await openFirefox(profile2)
      try {
        if (s2.id !== ADDON_ID) throw new Error('different id in the second profile: ' + s2.id)
        const install1 = await bg('VG.store.installId()')
        const install2 = await s2.bg('VG.store.installId()')
        if (install1 === install2) throw new Error('profiles share an install id')
        const hello2 = await s2.bg('VG.native.hello()')
        if (hello2.paired || (await s2.bg('VG.store.token()'))) throw new Error('second profile inherited the pairing')

        // W3-QA: the request, VoltGet shows its code, the user's real click on Allow, the poll.
        const idxPair = since()
        const pend2 = await s2.bg('VG.native.pairRequest()')
        if (pend2.type !== 'pair_pending') throw new Error('second profile pair request: ' + pend2.type)
        const allow2 = await app.approvePairing(pend2.data.code, 'Firefox')
        if (!allow2.ok) throw new Error('UI PATH TO CONFIRM: second pairing "Allow" not found: ' + allow2.why)
        const outcome = await s2.bg(`(async () => {
          for (let i = 0; i < 30; i++) {
            const p = await VG.native.pairPoll(${JSON.stringify(pend2.data.pairing_id)})
            if (p.type !== 'pair_pending') return p.type
            await new Promise((r) => setTimeout(r, 400))
          }
          return 'timeout'
        })()`)
        if (outcome !== 'paired') throw new Error('second profile pairing: ' + outcome)
        const req2 = await waitNew(idxPair, (e) => e.event === 'pairing_requested', 5000, 'second pairing event')
        if (req2.code !== pend2.data.code) throw new Error('VoltGet did not show the second profile\'s code: ' + JSON.stringify(req2))

        await bg(`chrome.cookies.set({ url: ${JSON.stringify(ready.isolated_url)}, name: 'vgsession', value: 'e2e-cookie-value' })`)
        const url = ready.isolated_url + '?profile=2'
        const idx = since()
        const tab = await s2.openTab(url)
        const created = await waitNew(idx, (e) => e.event === 'download_created' && sameUrl(e.url, url), 30000, 'profile 2 handoff')
        const result = await waitNew(idx, (e) => (e.event === 'download_completed' || e.event === 'download_failed') && e.id === created.id, 60000, 'profile 2 download result')
        await s2.closeTab(tab)
        if (result.event !== 'download_completed' || result.sha256 !== ready.isolated_sha256) {
          throw new Error('profile 2 download did not complete cleanly (profile 1 cookie leak?): ' + JSON.stringify(result))
        }
        await s2.bg(`VG.native.request({ type: 'unpair' }).then(() => VG.store.setToken(null))`)
        const after1 = await bg('VG.native.hello()')
        const after2 = await s2.bg('VG.native.hello()')
        if (!after1.paired || after2.paired) throw new Error(JSON.stringify({ after1, after2 }))
        await bg(`chrome.cookies.remove({ url: ${JSON.stringify(ready.isolated_url)}, name: 'vgsession' })`)
        return "separate install ids and pairings; profile 2's download completed at an origin that refuses profile 1's cookie; unpairing one left the other paired"
      } finally {
        await s2.close()
      }
    })

    await scenario('browser_restart_persistence', async () => {
      await bg(`VG.store.setSiteRule('persist.example', false)`)
      await bg(`VG.store.updateSettings({ grabber: false })`)
      const before = await bg(`(async () => ({ install: await VG.store.installId(), token: await VG.store.token() }))()`)
      await s.close()
      s = await openFirefox(profile)
      const after = await bg(`(async () => ({ install: await VG.store.installId(), token: await VG.store.token(), rule: await VG.store.siteRule('persist.example'), grabber: (await VG.store.settings()).grabber }))()`)
      const hello = await bg('VG.native.hello()')
      await bg(`VG.store.updateSettings({ grabber: true })`)
      if (after.install !== before.install || after.token !== before.token || after.rule !== false || after.grabber !== false || !hello.paired) {
        throw new Error(JSON.stringify({ sameInstall: after.install === before.install, sameToken: after.token === before.token, rule: after.rule, grabber: after.grabber, paired: hello.paired }))
      }
      return 'install id, pairing token, site rule and settings survived a full Firefox restart; still paired'
    })
  } finally {
    const results = runner.results
    // W3 fix d: nothing may have appeared in the owner's Downloads (names only; never deleted here).
    const ownerNew = ownerDownloads().filter((n) => !ownerBefore.has(n))
    if (ownerNew.length) {
      results.push({ name: 'owner_downloads_unchanged', ok: false, void: 'env', ms: 0, detail: `ENV FAIL: new in the owner's Downloads: ${JSON.stringify(ownerNew)}` })
      log(`ENV FAIL owner_downloads_unchanged — new in the owner's Downloads: ${JSON.stringify(ownerNew)}`)
    }
    const failed = results.filter((r) => r.ok === false)
    const notPortedN = results.filter((r) => r.ok === null).length
    await s.close()
    await app.stop()
    const w3stop = await w3.stop().catch((e) => ({ error: e.message }))
    const ran = results.filter((r) => r.ok !== null).length
    console.log(JSON.stringify({
      browser: 'firefox',
      app: 'W3-QA',
      exe_sha256: w3sha,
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
        "media confirmation (floating_grabber, stream_quality_download): VoltGet's Add Download window read by UIA (host shown, choice named), answered by a real click; the created download is the next download_created",
        "context_menu_link: EXPECTATION UPDATED to Owner Override 05 (review in VoltGet's Add Download window, nothing created; the Firefox suite had expected a direct download); link field read by UIA; referrer covered by menus.test.js"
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
