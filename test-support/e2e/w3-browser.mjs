// SPDX-License-Identifier: AGPL-3.0-only
// W3 real-browser scenarios against the W3-QA RELEASE build (owner, ENG-081 R2, 2026-10-22), inside the D16 session:
//   download_all_links_200 (ENG-085), torrent_link_opens_add_torrent (ENG-087), recapture_x5 (ENG-045),
//   partitioned_cookie_handoff (ENG-040; verdict-limited, S3 2026-10-22: the browser and hand-off halves can PASS; the
//   file over HTTPS is BLOCKED - OWNER because VoltGet rightly refuses the untrusted test certificate).
//
//   node test-support/e2e/w3-browser.mjs --browser chrome|edge|brave --ip <LAN IPv4> --exe <W3-QA VoltGet.exe>
//        --sha256 <its sha256> --evidence <dir> [--cert <pem> --key <pem>] [--only a,b]
// with the D16 environment set (fixtures.d16Host): VOLTGET_D16_MARKER, VOLTGET_D16_BACKUP, VOLTGET_W3QA_HOST (the
// nm-host beside --exe), VOLTGET_W3QA_HOST_SHA256. Run through v2-scratch/v2-wmi-run.ps1 between
// s1-d16-guard.ps1 backup and restore + verify (README.md here).
//
// The browser is driven over CDP on a throwaway profile (as e2e-browser.mjs). VoltGet is touched only by tagged real
// clicks (w3qa-app.mjs, owner idle, void on physical input) and read by its state after exit; the shipped CLI only
// where live state is needed (S3 Q4). Steps whose VoltGet UI path is not yet confirmed in a run say so and fail loudly.
import { execFileSync } from 'node:child_process'
import { X509Certificate, createHash } from 'node:crypto'
import fs from 'node:fs'
import path from 'node:path'
import { Browser } from './cdp.mjs'
import { EXTENSION, registerHost, removeWorkDir, scenarioRunner, sha256File, sleep } from './fixtures.mjs'
import { startW3Origins } from './w3-origins.mjs'
import { VoidRun, appDataDirs, ownerDownloads, startW3qa, workDir } from './w3qa-app.mjs'

const EXPECTED_ID = 'bfgekemdofecmkneooondlpeaonfockl'
const BROWSERS = {
  chrome: ['C:/Program Files/Google/Chrome/Application/chrome.exe'],
  edge: ['C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe'],
  // ENG-080 names Brave: a Chromium target with its own native-messaging key (registerHost('brave'), one of the 7
  // keys s1-d16-guard backs up) and a throwaway profile like the others.
  brave: ['C:/Program Files/BraveSoftware/Brave-Browser/Application/brave.exe']
}
const argv = process.argv.slice(2)
const opt = (n) => (argv.indexOf(n) >= 0 ? argv[argv.indexOf(n) + 1] : undefined)
const browserName = opt('--browser') || 'chrome'
const ip = opt('--ip')
const exe = opt('--exe')
const sha256 = opt('--sha256')
const evidence = opt('--evidence')
const certPath = opt('--cert')
const keyPath = opt('--key')
const only = opt('--only')
for (const [k, v] of Object.entries({ '--ip': ip, '--exe': exe, '--sha256': sha256, '--evidence': evidence })) if (!v) { console.error(`missing ${k}`); process.exit(2) }
if (!BROWSERS[browserName]) { console.error(`unknown browser ${browserName} (chrome, edge or brave)`); process.exit(2) }
const browserExe = BROWSERS[browserName].find((p) => fs.existsSync(p))
if (!browserExe) { console.error(`not installed: ${browserName}`); process.exit(3) }
fs.mkdirSync(evidence, { recursive: true })
const logFile = path.join(evidence, `w3-${browserName}.log`)
const log = (...a) => {
  const line = `${new Date().toISOString()} [${browserName}] ${a.map((x) => (typeof x === 'string' ? x : JSON.stringify(x))).join(' ')}`
  console.log(line)
  fs.appendFileSync(logFile, line + '\n')
}
const runner = scenarioRunner(log, only)
const scenario = runner.run

/** base64 SHA-256 of a certificate's SubjectPublicKeyInfo: what --ignore-certificate-errors-spki-list takes. */
const spkiHash = (pem) => createHash('sha256').update(new X509Certificate(pem).publicKey.export({ type: 'spki', format: 'der' })).digest('base64')

async function main() {
  const tls = certPath && keyPath ? { cert: fs.readFileSync(certPath), key: fs.readFileSync(keyPath) } : null
  const work = workDir(browserName)
  const profile = path.join(work, 'profile')
  const downloads = path.join(work, 'browser-downloads')
  fs.mkdirSync(path.join(profile, 'Default'), { recursive: true })
  fs.mkdirSync(downloads, { recursive: true })
  fs.writeFileSync(path.join(profile, 'Default', 'Preferences'), JSON.stringify({
    download: { default_directory: downloads, prompt_for_download: false, directory_upgrade: true },
    browser: { has_seen_welcome_page: true },
    profile: { default_content_setting_values: { automatic_downloads: 1 } }
  }))

  // W3 fix d: VoltGet's own downloads go to the work folder, never the owner's Downloads; the owner's Downloads are
  // listed before and after (read-only) and any new name there is an ENV FAIL of the run.
  const vgDownloads = path.join(work, 'voltget-downloads')
  const ownerBefore = new Set(ownerDownloads())
  // VoltGet first: it refuses unless the D16 session, the exe hash, a closed VoltGet and working provenance hold.
  const app = await startW3qa({ exe, sha256, log, downloadDir: vgDownloads })
  // W3 fix c: every scenario starts clean (no leftover VoltGet window or held prompt) and says what it left.
  runner.beforeEach = () => app.isolate('before', runner.current)
  runner.afterEach = () => app.isolate('after', runner.current)
  log('registering the W3-QA native host (D16 guard)')
  registerHost(browserName)
  const o = await startW3Origins({ ip, https: tls })

  const flags = [
    `--user-data-dir=${profile}`,
    `--unsafely-treat-insecure-origin-as-secure=${o.base}`,
    ...(tls ? [`--ignore-certificate-errors-spki-list=${spkiHash(tls.cert)}`] : []),
    '--remote-debugging-pipe',
    '--enable-unsafe-extension-debugging',
    '--no-first-run',
    '--no-default-browser-check',
    '--disable-search-engine-choice-screen',
    '--window-size=1200,860',
    'about:blank'
  ]
  fs.writeFileSync(path.join(evidence, `w3-${browserName}.flags.json`), JSON.stringify({ browser: browserExe, flags, spki_trusted_only: tls ? spkiHash(tls.cert) : null }, null, 2))
  const b = browserName === 'edge' ? await Browser.launchOverPort(browserExe, flags, profile) : Browser.launch(browserExe, flags)
  await b.send('Target.setDiscoverTargets', { discover: true })

  let sw
  const openPage = async (url) => {
    const { targetId } = await b.send('Target.createTarget', { url })
    return { targetId, page: await b.attach(targetId) }
  }
  const tabFor = async (url) => (await sw.eval(`chrome.tabs.query({})`)).find((t) => t.url === url || t.pendingUrl === url)
  const vgWindow = (re, ms = 20000, what = String(re)) => app.waitWindow((w) => re.test(w.title), ms, what)
  /**
   * "Connection isn't secure" for the plain-HTTP LAN origin, answered for THIS download only (W3 fix a/b): the job
   * whose URL contains `urlPart` is waited for in its hold, then its own prompt (the one naming its file) gets the
   * user's real click on "Download Anyway"; the job must then leave the hold.
   */
  const answerInsecureFor = async (urlPart, what, ms = 20000) => {
    const held = await app.waitJob((j) => j.hold === 'insecure_connection' && String(j.url ?? '').includes(urlPart), ms, `${what} held for "Connection isn't secure"`)
    const r = await app.answerInsecure('download', null, { fileName: held.file_name ?? null, jobId: held.id })
    log('insecure prompt answered', { what, job: held.id, file: held.file_name ?? null, strays: r.strays })
    return { job: held.id, file: held.file_name ?? null, strays: r.strays }
  }

  const results = {}
  try {
    await scenario('install_and_pairing', async () => {
      const { id } = await b.send('Extensions.loadUnpacked', { path: EXTENSION })
      if (id !== EXPECTED_ID) throw new Error(`extension id ${id}`)
      const target = await b.waitFor(async () => (await b.send('Target.getTargets')).targetInfos.find((t) => t.type === 'service_worker' && t.url.startsWith(`chrome-extension://${id}/`)), 20000, 'service worker')
      sw = await b.attach(target.targetId)
      const hello = await sw.eval('VG.native.hello()')
      if (!hello.reachable) throw new Error('W3-QA not reachable over native messaging: ' + JSON.stringify(hello))
      const pend = await sw.eval('VG.native.pairRequest()')
      if (pend.type !== 'pair_pending') throw new Error('pair request: ' + pend.type)
      // The user's approval in VoltGet: "Connect <browser> to VoltGet?" -> Allow, by a real click.
      const r = await app.click(app.main.hwnd, { type: 'Button', name: '^Allow$' }, 20000)
      if (!r.ok) throw new Error('UI PATH TO CONFIRM: pairing "Allow" not found: ' + r.why)
      const state = await sw.eval(`(async () => { for (let i = 0; i < 30; i++) { const p = await VG.native.pairPoll(${JSON.stringify(pend.data.pairing_id)}); if (p.type !== 'pair_pending') return p.type; await new Promise(r => setTimeout(r, 400)) } return 'timeout' })()`)
      if (state !== 'paired') throw new Error('pairing ended ' + state)
      return `paired by a real click on Allow (code ${pend.data.code})`
    })

    await scenario('download_all_links_200', async () => {
      // ENG-085: the page's 200 links go to VoltGet's review; nothing is downloaded until the user chooses.
      // NOT a real context-menu click: a native browser menu cannot be clicked over CDP, so the run calls the
      // handler the click invokes (VG.menus.onClicked). That the item is registered in this browser is checked
      // here: an empty update of a menu id succeeds only for an item that exists (and changes nothing). That a
      // click reaches onClicked with these arguments is covered by extensions/tests/menus.test.js only.
      const registered = await sw.eval(`chrome.contextMenus.update('voltget-download-all', {}).then(() => true, (e) => String(e && e.message || e))`)
      if (registered !== true) throw new Error('the "Download all links with VoltGet" menu item is not registered: ' + registered)
      const { targetId } = await openPage(o.links200.pageUrl)
      await sleep(1500)
      const tab = await tabFor(o.links200.pageUrl)
      await sw.eval(`VG.menus.onClicked({ menuItemId: 'voltget-download-all', pageUrl: ${JSON.stringify(o.links200.pageUrl)} }, ${JSON.stringify(tab)})`)
      const batch = await vgWindow(/^Batch Download/, 20000, 'the Batch Download review')
      const count = await app.find(batch.hwnd, { type: 'Button', name: '^Download 200$' }, 10000)
      const live = app.cli('list')
      await sleep(3000)
      const fetched = o.links200.requests().reduce((n, x) => n + x, 0)
      const jobs = live.rc === 0 ? (live.json.downloads ?? live.json ?? []) : null
      const fromPage = Array.isArray(jobs) ? jobs.filter((j) => String(j.url ?? j.request?.url ?? '').startsWith(o.base + '/files/')).length : null
      // Leave without downloading: the review's own Cancel.
      await app.click(batch.hwnd, { type: 'Button', name: '^Cancel$' }, 5000)
      await b.send('Target.closeTarget', { targetId }).catch(() => {})
      results.links200 = { review_window: batch.title, download_200_button: count.ok, cli_rc: live.rc, jobs_from_page: fromPage, origin_requests: fetched }
      if (!count.ok) throw new Error('the review does not offer "Download 200" (200 links): ' + count.why)
      if (fetched !== 0) throw new Error(`${fetched} link files were fetched before any choice`)
      if (fromPage !== 0) throw new Error(`VoltGet already had ${fromPage} downloads from the page (cli rc ${live.rc})`)
      return 'menu item registered; handler called (not a real menu click: menus.test.js covers the click); review of 200 links, 0 fetched, 0 downloads until chosen'
    })

    await scenario('torrent_link_opens_add_torrent', async () => {
      // ENG-087: a .torrent link the browser captures opens VoltGet's Add Torrent window with that torrent.
      const { targetId } = await openPage(o.torrent.url)
      // W3 fix a: the .torrent comes from the plain-HTTP LAN origin, so VoltGet first asks "Connection isn't secure"
      // for it: this scenario answers its OWN prompt (D16 sessions 3-4 never did, and timed out), and only then waits
      // for Add Torrent. The capture's own copy (state's dropped/ folder) is recorded too.
      const insecure = await answerInsecureFor('/t/', 'the .torrent download')
      const w = await vgWindow(/^Add Torrent/, 30000, 'the Add Torrent window')
      const named = await app.find(w.hwnd, { name: o.torrent.name.replace(/[.]/g, '\\.') }, 10000)
      await b.send('Target.closeTarget', { targetId }).catch(() => {})
      const droppedDir = path.join(appDataDirs().roaming, 'dropped')
      const dropped = fs.existsSync(droppedDir) ? fs.readdirSync(droppedDir).filter((f) => f.endsWith('.torrent')) : []
      results.torrent = { window: w.title, shows_name: named.ok, served: o.torrent.served(), info_hash: o.torrent.infoHash, insecure, dropped }
      await app.click(w.hwnd, { type: 'Button', name: '^Cancel$' }, 5000)
      if (o.torrent.served() < 1) throw new Error('the .torrent was never fetched')
      if (!named.ok) throw new Error(`Add Torrent does not show ${o.torrent.name}`)
      return `Add Torrent opened with ${o.torrent.name} (info-hash ${o.torrent.infoHash.slice(0, 12)}…)`
    })

    await scenario('recapture_x5', async () => {
      // ENG-045: a cookie-gated link expires mid-download; "Refresh Download Address" + a browser re-click give VoltGet
      // the new link; the download continues from its bytes, SHA-256 exact, nothing re-served from the old link.
      const { targetId, page } = await openPage(o.x5.pageUrl)
      await sleep(1000)
      await page.eval(`document.getElementById('file').click()`)
      // W3 fix b: the answer goes to x5's own prompt (not the oldest one shown).
      results.x5_insecure = await answerInsecureFor('/x5/file.vgtest', 'the x5 download')
      // Paused at about a quarter: live state through the shipped CLI.
      let job = null
      for (let i = 0; i < 60 && !job; i++) {
        const l = app.cli('list')
        const all = l.rc === 0 ? (l.json.downloads ?? l.json ?? []) : []
        job = all.find((j) => String(j.url ?? j.request?.url ?? '').includes('/x5/file.vgtest') && Number(j.downloaded_bytes ?? 0) > o.x5.size / 4) ?? null
        if (!job) await sleep(500)
      }
      if (!job) throw new Error('the x5 download never reached a quarter (cli)')
      app.cli('pause', String(job.id))
      await sleep(1500)
      const pausedAt = Number(app.cli('info', String(job.id)).json?.downloaded_bytes ?? NaN)
      const gen = o.x5.expire()
      const servedGen1 = o.x5.servedUnder(1)
      // The download's "Refresh Download Address…" from the menu bar's Downloads menu (MainWindow.tsx: the
      // `downloads` menu lists `refreshAddress`; no right-click needed). NOT the list's "Refresh" (F5), a different
      // command. UI PATH TO CONFIRM: the row by its file name, the menu and its item by their accessible names.
      const row = await app.click(app.main.hwnd, { name: '^voltget-x5\\.vgtest$' }, 10000)
      if (!row.ok) throw new Error('UI PATH TO CONFIRM: the x5 download\'s row (voltget-x5.vgtest) not found: ' + row.why)
      const menu = await app.click(app.main.hwnd, { name: '^Downloads$' }, 5000)
      if (!menu.ok) throw new Error('UI PATH TO CONFIRM: the menu bar\'s "Downloads" not found: ' + menu.why)
      const rf = await app.click(app.main.hwnd, { name: '^Refresh Download Address' }, 5000)
      if (!rf.ok) throw new Error('UI PATH TO CONFIRM: "Refresh Download Address…" not found in the Downloads menu: ' + rf.why)
      const win = await vgWindow(/^Refresh Download Address/, 15000, 'the Refresh Download Address window')
      const gb = await app.click(win.hwnd, { type: 'Button', name: '^Get It from the Browser$' }, 10000)
      if (!gb.ok) throw new Error('"Get It from the Browser" not found: ' + gb.why)
      // The browser: the page again (new cookie, new signature), its link clicked again.
      await page.send('Page.reload', {})
      await sleep(1500)
      await page.eval(`document.getElementById('file').click()`)
      const cont = await app.click(win.hwnd, { type: 'Button', name: '^Continue with This Link$' }, 30000)
      if (!cont.ok) throw new Error('"Continue with This Link" not offered (same file not proven?): ' + cont.why)
      app.cli('resume', String(job.id))
      let done = null
      for (let i = 0; i < 240 && !done; i++) {
        const info = app.cli('info', String(job.id)).json
        if (info && /complete/i.test(String(info.state ?? info.status ?? ''))) done = info
        else await sleep(500)
      }
      await b.send('Target.closeTarget', { targetId }).catch(() => {})
      results.x5 = { job: job.id, paused_at: pausedAt, generation_after_expiry: gen, served_gen1_at_expiry: servedGen1, served_gen1_total: o.x5.servedUnder(1), served_gen2: o.x5.servedUnder(gen), overlap_across_generations: o.x5.overlapAcross(), refused: o.x5.refused.length, completed: !!done }
      if (!done) throw new Error('the x5 download did not complete after the refresh')
      if (o.x5.servedUnder(1) !== servedGen1) throw new Error('bytes were served from the old link after it expired')
      if (o.x5.overlapAcross()) throw new Error('a byte range was served under both links (re-downloaded)')
      return `paused at ${pausedAt} B; new link served ${o.x5.servedUnder(gen)} B; no range served twice (SHA-256 after exit)`
    })

    // The browser's own process (Edge's launcher exits): the one with this profile and no --type=.
    let browserPidCache = null
    const browserPid = () => {
      if (browserPidCache) return browserPidCache
      const out = execFileSync('powershell', ['-NoProfile', '-Command', `@(Get-CimInstance Win32_Process | Where-Object { $_.CommandLine -like '*--user-data-dir=${profile.replace(/'/g, "''")}*' -and $_.CommandLine -notlike '*--type=*' } | ForEach-Object { $_.ProcessId }) -join ','`], { encoding: 'utf8' }).trim()
      const ids = out.split(',').filter(Boolean).map(Number)
      if (ids.length !== 1) throw new Error(`browser process not unique for this profile: ${out || 'none'}`)
      return (browserPidCache = ids[0])
    }
    /** The browser in front, as after a user's click in it: a tagged real click on the page in its window. */
    const browserToFront = async (pageTitle) => {
      const w = (await app.windowsOf(browserPid())).find((x) => x.title.startsWith(pageTitle))
      if (!w) throw new Error(`no browser window titled "${pageTitle}…"`)
      const r = await app.click(w.hwnd, { name: `^${pageTitle.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}$` }, 5000)
      if (!r.ok) throw new Error('could not bring the browser forward: ' + r.why)
      return w
    }

    await scenario('tray_add_foreground_x10', async () => {
      // GUI-008: "Real browser -> VoltGet in tray: Add window is foreground and keyboard-focused within 1 s in 10/10
      // trials". Each trial: VoltGet in the tray (main closed to it), the browser in front, "Download with VoltGet" on
      // a link (the menu's handler, as in download_all_links_200: a native menu cannot be clicked over CDP), then the
      // foreground window and UIA focus sampled every ~50 ms. The Add window is closed after (WM_CLOSE, no input).
      const { targetId } = await openPage(o.links200.pageUrl)
      await sleep(1500)
      const tab = await tabFor(o.links200.pageUrl)
      const trials = []
      for (let i = 1; i <= 10; i++) {
        if (!(await app.toTray())) throw new Error(`trial ${i}: main did not go to the tray`)
        await browserToFront('200 links')
        const link = o.links200.urls[i]
        const t0 = Date.now()
        await sw.eval(`VG.menus.onClicked({ menuItemId: 'voltget-download', linkUrl: ${JSON.stringify(link)}, pageUrl: ${JSON.stringify(o.links200.pageUrl)} }, ${JSON.stringify(tab)})`)
        let hit = null
        let last = null
        while (Date.now() - t0 < 3000 && !hit) {
          last = await app.foreground()
          // Keyboard focus (GetGUIThreadInfo hwndFocus) inside the Add window: its root ancestor is the Add window.
          // Not the UIA element's process: a WebView2 page's focused control belongs to msedgewebview2.exe.
          if (last.pid === app.pid && /^Add Download/.test(last.title || '') && last.focus_root && last.focus_root === last.hwnd) hit = { ms: Date.now() - t0, focused: last.focused }
          else await sleep(40)
        }
        trials.push({ i, ms: hit?.ms ?? null, foreground_title: last?.title ?? null, focused_type: hit?.focused?.type ?? last?.focused?.type ?? null })
        const add = (await app.windows()).find((w) => /^Add Download/.test(w.title))
        if (add) await app.closeWindow(add.hwnd)
        await sleep(800)
      }
      await b.send('Target.closeTarget', { targetId }).catch(() => {})
      results.gui008 = trials
      const within = trials.filter((t) => t.ms !== null && t.ms <= 1000).length
      if (within !== 10) throw new Error(`${within}/10 trials had the Add window in front and focused within 1 s: ${JSON.stringify(trials)}`)
      return `10/10 within 1 s (max ${Math.max(...trials.map((t) => t.ms))} ms)`
    })

    if (argv.includes('--gui008-realclick')) {
      await scenario('gui008_realclick_trial', async () => {
        // W3 (g) (S3 2026-10-22): EVIDENCE for the owner question on GUI-008, not its verdict. The x10 trials call the
        // menu's handler over CDP, so no user input reaches the browser, and that alone may be why Windows refuses
        // VoltGet the foreground (c6f4185: come forward only when Windows allows, else flash). Here ONE trial does what
        // a user does: a real (MARK-tagged) right-click on a link in the page, then a real click on the browser's own
        // "Download with VoltGet" menu item (under a "VoltGet" parent item when Chrome groups the extension's items).
        // Then the same measurement as the x10 trials. It throws only when the trial could not be performed.
        const { targetId, page } = await openPage(o.links200.pageUrl)
        await sleep(1500)
        if (!(await app.toTray())) throw new Error('main did not go to the tray')
        const win = await browserToFront('200 links')
        const link = o.links200.urls[7]
        const text = await page.eval(`(() => { const a = [...document.querySelectorAll('a[href]')].find((x) => x.href === ${JSON.stringify(link)}); return a ? a.textContent.trim() : null })()`)
        if (!text) throw new Error('the trial link is not on the page')
        const esc = (s) => s.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')
        const rc = await app.click(win.hwnd, { name: `^${esc(text)}$`, button: 'right' }, 5000)
        if (!rc.ok) throw new Error('UI PATH TO CONFIRM: real right-click on the link failed: ' + rc.why)
        await sleep(600)
        // The context menu is a popup window of the browser's own process.
        const menuItem = async (re) => {
          for (const w of await app.windowsOf(browserPid())) {
            const f = await app.find(w.hwnd, { name: re }, 0).catch(() => null)
            if (f?.ok) return { hwnd: w.hwnd, name: f.el?.name }
          }
          return null
        }
        let item = await menuItem('^Download with VoltGet')
        let via = 'direct'
        if (!item) {
          const parent = await menuItem('^VoltGet$')
          if (!parent) throw new Error('UI PATH TO CONFIRM: neither "Download with VoltGet" nor a "VoltGet" parent item is in the browser\'s context menu')
          const pc = await app.click(parent.hwnd, { name: '^VoltGet$' }, 3000)
          if (!pc.ok) throw new Error('UI PATH TO CONFIRM: the "VoltGet" parent item could not be clicked: ' + pc.why)
          await sleep(500)
          item = await menuItem('^Download with VoltGet')
          via = 'submenu'
          if (!item) throw new Error('UI PATH TO CONFIRM: "Download with VoltGet" not found under "VoltGet"')
        }
        const t0 = Date.now()
        const ic = await app.click(item.hwnd, { name: `^${esc(item.name)}$` }, 3000)
        if (!ic.ok) throw new Error('UI PATH TO CONFIRM: "Download with VoltGet" could not be clicked: ' + ic.why)
        let hit = null
        let last = null
        while (Date.now() - t0 < 3000 && !hit) {
          last = await app.foreground()
          if (last.pid === app.pid && /^Add Download/.test(last.title || '') && last.focus_root && last.focus_root === last.hwnd) hit = { ms: Date.now() - t0 }
          else await sleep(40)
        }
        const add = (await app.windows()).find((w) => /^Add Download/.test(w.title))
        results.gui008_realclick = { link: text, menu: via, item: item.name, in_front_and_focused_ms: hit?.ms ?? null, foreground_title: last?.title ?? null, foreground_is_voltget: last?.pid === app.pid, add_window_shown: !!add, add_flashing_unknown: 'not measured (FlashWindowEx is not observable read-only)' }
        if (add) await app.closeWindow(add.hwnd)
        await b.send('Target.closeTarget', { targetId }).catch(() => {})
        return hit
          ? `EVIDENCE (not a GUI-008 verdict): with real input, Add was in front and focused in ${hit.ms} ms (menu ${via})`
          : `EVIDENCE (not a GUI-008 verdict): with real input, Add was NOT in front within 3 s; foreground "${last?.title ?? '?'}"; Add window shown: ${!!add} (menu ${via})`
      })
    }

    await scenario('cold_start_review_x20', async () => {
      // GUI-009: "Cold start via native host with a review queued 0-2 s before the page boots: Add appears 20/20".
      // Each start: VoltGet exited (tray Exit), then launched by the extension's native host, and a "Download with
      // VoltGet" review sent. How long the review waited for the page is MEASURED from VoltGet's own log (two lines
      // the W3 branch adds, browser.rs: "a browser prompt waits for the main window to listen" and "the main window
      // listens for browser prompts"; event names only).
      //   --x20 delayed (default): launch by VG.native.hello({ launch: true }), then the review d ms after the
      //       process appears, d spread over 0-2250 ms, so the queue time varies across the 0-2 s window;
      //   --x20 natural: the review itself makes the host launch VoltGet.
      // Verdict (the acceptance read literally: 20 trials of that kind): PASS = >= 20 starts whose review was queued
      // 0-2000 ms before the page listened AND every start (in the window or not) showed its Add window; FAIL = any
      // start without an Add window (a lost review is the defect); PARTIAL = all Add windows but < 20 in the window
      // (the race was not exercised enough). At most 40 starts; every start is recorded.
      const mode = (argv.indexOf('--x20') >= 0 ? argv[argv.indexOf('--x20') + 1] : 'delayed') === 'natural' ? 'natural' : 'delayed'
      const { targetId } = await openPage(o.links200.pageUrl)
      await sleep(1500)
      const tab = await tabFor(o.links200.pageUrl)
      const starts = []
      // W3 fix e: a tray Exit that fails (recorded with tray-cmd's own output) is cleanup, not the GUI-009 verdict.
      const exits = []
      const quitLogged = async (when) => {
        const q = await app.quit()
        if (q.tray_errors?.length || q.killed) exits.push({ when, tray_errors: q.tray_errors, exited_by_tray: q.exited_by_tray, killed: q.killed })
        return q
      }
      const t00 = Date.now()
      const review = (link) => sw.eval(`VG.menus.onClicked({ menuItemId: 'voltget-download', linkUrl: ${JSON.stringify(link)}, pageUrl: ${JSON.stringify(o.links200.pageUrl)} }, ${JSON.stringify(tab)})`).catch((e) => ({ error: e.message }))
      const logLines = () => {
        const dir = path.join(appDataDirs().roaming, 'logs')
        const out = []
        for (const n of fs.existsSync(dir) ? fs.readdirSync(dir).filter((x) => /^voltget-.*\.log$/.test(x)) : []) {
          for (const l of fs.readFileSync(path.join(dir, n), 'utf8').split(/\r?\n/)) {
            try {
              const j = JSON.parse(l)
              const ts = Date.parse(j.ts)
              if (ts >= t00 && /a browser prompt waits for the main window|the main window listens for browser prompts/.test(j.message || '')) out.push({ ts, message: j.message, fields: j.fields ?? null })
            } catch {}
          }
        }
        return out.sort((x, y) => x.ts - y.ts)
      }
      for (let i = 1; i <= 40; i++) {
        await quitLogged(`before start ${i}`)
        await sleep(1500)
        const link = o.links200.urls[100 + (i % 100)]
        const d = ((i - 1) % 10) * 250
        const tLaunch = Date.now()
        const hello = mode === 'delayed' ? sw.eval('VG.native.hello({ launch: true })').catch((e) => ({ error: e.message })) : null
        let sent = mode === 'natural' ? review(link) : null
        let tSend = mode === 'natural' ? Date.now() : null
        let pid = null
        let tProc = null
        try {
          pid = await app.retarget(30000)
          tProc = Date.now()
        } catch (e) {
          starts.push({ i, mode, error: e.message, add_ms: null, queued_ms: null, t_send: tSend })
          continue
        }
        if (mode === 'delayed') {
          await sleep(d)
          tSend = Date.now()
          sent = review(link)
        }
        const add = await app.waitWindow((w) => /^Add Download/.test(w.title), 20000, `the Add window (start ${i})`).catch(() => null)
        await sent
        if (hello) await hello
        starts.push({ i, mode, pid, delay_ms: mode === 'delayed' ? d : null, launch_to_process_ms: tProc - tLaunch, send_after_process_ms: tSend - tProc, add_ms: add ? Date.now() - tSend : null, t_send: tSend, queued_ms: null })
        if (add) await app.closeWindow(add.hwnd)
        // Queue times are judged from the log after the loop; 20 starts are the minimum, 40 the most.
        if (i >= 20 && i % 10 === 0) {
          await quitLogged(`count check at ${i}`)
          const got = logLines().filter((l) => /waits/.test(l.message)).length
          if (got >= 20) break
          // Not enough measured waits yet: more starts follow (all recorded); VoltGet is launched again below.
        }
      }
      await quitLogged('after the starts')
      // Each start's queue time from the log: its first "waits" line after its send, then the first "listens" line
      // after that (before the next start). No "waits" line: the review came after the page listened.
      const lines = logLines()
      starts.forEach((s, k) => {
        if (!s.t_send) return
        const until = starts.slice(k + 1).find((x) => x.t_send)?.t_send ?? Infinity
        const w = lines.find((l) => l.ts >= s.t_send - 50 && l.ts < until && /waits/.test(l.message))
        const r = lines.find((l) => l.ts >= (w?.ts ?? s.t_send) && l.ts < until && /listens/.test(l.message))
        s.queued_ms = w && r ? r.ts - w.ts : null
        s.listened_after_send_ms = r ? r.ts - s.t_send : null
      })
      await b.send('Target.closeTarget', { targetId }).catch(() => {})
      const missing = starts.filter((s) => s.add_ms === null)
      const inWin = starts.filter((s) => s.queued_ms !== null && s.queued_ms >= 0 && s.queued_ms <= 2000)
      results.gui009 = { mode, starts, tray_exit_failures: exits, in_window_0_2s: inWin.length, add_missing: missing.length, log_lines: lines.length }
      // A running instance again for the scenarios after this one (launched through the host).
      await sw.eval('VG.native.hello({ launch: true })').catch(() => null)
      await app.retarget(30000).catch(() => null)
      if (missing.length) throw new Error(`FAIL: ${missing.length} of ${starts.length} cold starts showed no Add window: ${JSON.stringify(missing)}`)
      if (inWin.length < 20) throw new Error(`PARTIAL (not PASS): every Add window appeared (${starts.length} starts), but only ${inWin.length} reviews were measured queued 0-2 s before the page listened (need 20); distribution in results.gui009`)
      return `PASS: ${starts.length} cold starts, every Add window appeared; ${inWin.length} reviews queued 0-2 s before the page listened (${Math.min(...inWin.map((s) => s.queued_ms))}-${Math.max(...inWin.map((s) => s.queued_ms))} ms)`
    })

    if (o.chips) {
      await scenario('partitioned_cookie_handoff', async () => {
        // ENG-040 (verdict-limited): the frame site sets a Partitioned; Secure cookie inside a cross-site top page; its
        // link hands the download to VoltGet with that cookie, within that partition only.
        const { targetId, page } = await openPage(o.chips.topUrl)
        await sleep(2500)
        const partitioned = await sw.eval(`chrome.cookies.getAll({ url: ${JSON.stringify(o.chips.fileUrl)}, partitionKey: { topLevelSite: 'https://127.0.0.1' } })`)
        const unpartitioned = await sw.eval(`chrome.cookies.getAll({ url: ${JSON.stringify(o.chips.fileUrl)} })`)
        const frame = (await b.send('Target.getTargets')).targetInfos.find((t) => t.type === 'iframe' && t.url.startsWith(o.chips.frameBase))
        const fs2 = frame ? await b.attach(frame.targetId) : page
        await fs2.eval(`document.getElementById('file').click()`)
        await sleep(5000)
        await b.send('Target.closeTarget', { targetId }).catch(() => {})
        results.chips = {
          partitioned_cookie: partitioned.some((c) => c.name === 'vgchips'),
          leaked_unpartitioned: unpartitioned.some((c) => c.name === 'vgchips' && !c.partitionKey),
          origin_requests_from_voltget: o.chips.log.length,
          note: 'file-over-HTTPS half BLOCKED - OWNER (VoltGet refuses the untrusted test certificate); judged after exit from the job record'
        }
        if (!results.chips.partitioned_cookie) throw new Error('the browser did not keep the cookie in the top site\'s partition')
        if (results.chips.leaked_unpartitioned) throw new Error('the cookie is visible outside its partition')
        return 'browser half: cookie only in its partition; hand-off half judged after exit'
      })
    }
  } catch (e) {
    if (e instanceof VoidRun) log('RUN VOID:', e.message)
    throw e
  } finally {
    const stop = await app.stop().catch((e) => ({ error: e.message }))
    results.stop = stop
    // After exit: VoltGet's own record (S3 Q4 (b)).
    try {
      const jobs = app.readJobs()
      const byPath = (p) => jobs.find((j) => String(j.request?.url ?? '').includes(p))
      const x5 = byPath('/x5/file.vgtest')
      if (x5) {
        results.x5_after_exit = { state: x5.state, bytes: x5.downloaded_bytes, destination: x5.destination ?? null, sha256_on_disk: x5.destination && fs.existsSync(x5.destination) ? sha256File(x5.destination) : null, expected: o.x5.sha256 }
        // S3 2026-10-22: the x5 output file is kept in the evidence (the work folder is removed below).
        if (results.x5_after_exit.sha256_on_disk) {
          const keep = path.join(evidence, `x5-output-${path.basename(x5.destination)}`)
          fs.copyFileSync(x5.destination, keep)
          results.x5_after_exit.kept_as = keep
        }
      }
      const chips = byPath('/chips/file.vgtest')
      if (chips) results.chips_after_exit = { state: chips.state, cookie_sealed_present: !!chips.sealed_cookie, error: chips.error ?? null }
      results.links200_jobs_after_exit = jobs.filter((j) => String(j.request?.url ?? '').startsWith(o.base + '/files/')).length
    } catch (e) {
      results.after_exit_error = e.message
    }
    // W3 fix d: nothing may have appeared in the owner's Downloads (names only, read-only; never deleted here).
    const ownerNew = ownerDownloads().filter((n) => !ownerBefore.has(n))
    results.owner_downloads_new = ownerNew
    if (ownerNew.length) {
      runner.results.push({ name: 'owner_downloads_unchanged', ok: false, void: 'env', ms: 0, detail: `ENV FAIL: new in the owner's Downloads: ${JSON.stringify(ownerNew)}` })
      log(`ENV FAIL owner_downloads_unchanged — new in the owner's Downloads: ${JSON.stringify(ownerNew)}`)
    }
    fs.writeFileSync(path.join(evidence, `w3-${browserName}.results.json`), JSON.stringify({ scenarios: runner.results, retries: runner.retries, details: results }, null, 2))
    await b.close().catch(() => {})
    o.close()
    removeWorkDir(work, log)
  }
  // S3 2026-10-22: say what happened when there is no file (the verdict is the same).
  const x5e = results.x5_after_exit
  if (x5e && !x5e.sha256_on_disk && !Number(x5e.bytes)) log(`FAIL recapture_x5 after exit: x5 never started (${x5e.state}, 0 B, no file)`)
  else if (x5e && x5e.sha256_on_disk !== x5e.expected) log(`FAIL recapture_x5 after exit: SHA-256 differs (${x5e.state}, ${x5e.bytes} B${x5e.sha256_on_disk ? '' : ', no file'})`)
  const failed = runner.results.filter((r) => !r.ok).length
  log(`${runner.results.length - failed}/${runner.results.length} scenarios passed`)
  process.exit(failed ? 1 : 0)
}

main().catch((e) => {
  log('ERROR', e.message)
  process.exit(e instanceof VoidRun ? 4 : 1)
})
