// SPDX-License-Identifier: AGPL-3.0-only
// Round 93: what the VoltGet extension detects on real pages, in a real Chrome.
//
//   node test-support/media-matrix/capture.mjs <sites.json> <cases-out.json> [--headful]
//
// A throwaway Chrome profile (deleted afterwards) loads the unpacked extension
// (Extensions.loadUnpacked over the DevTools pipe; no registry, no native
// host, nothing of the person's own Chrome). For each site it opens the page,
// starts its videos muted (a page script asks every <video> to play and
// clicks a visible play button), and reads, from the extension's own service
// worker, what lib/media.js recorded for that tab: the same list the video
// tab and the right-click send to VoltGet. It writes:
//
//   * one case per site for crates/voltget-app-api/tests/media_matrix.rs
//     (page, the frame that played, its candidates, the title);
//   * detection times: page start → first media request recognised, and the
//     video tab's host element in the page (`voltget-grabber`, shown over a
//     playing video) when a fake pairing makes it active.
//
// Nothing is downloaded here and nothing is sent to VoltGet.
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { fileURLToPath } from 'node:url'
import { Browser } from '../e2e/cdp.mjs'

const here = path.dirname(fileURLToPath(import.meta.url))
const EXTENSION = path.resolve(here, '../../extensions/browser')
const CHROME = 'C:/Program Files/Google/Chrome/Application/chrome.exe'
const [sitesFile, outFile] = process.argv.slice(2).filter((a) => !a.startsWith('--'))
const headful = process.argv.includes('--headful')
if (!sitesFile || !outFile) {
  console.error('usage: node capture.mjs <sites.json> <cases-out.json> [--headful]')
  process.exit(2)
}
const sites = JSON.parse(fs.readFileSync(sitesFile, 'utf8'))
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'voltget-matrix-profile-'))
const args = [
  `--user-data-dir=${profile}`,
  '--remote-debugging-pipe',
  '--enable-unsafe-extension-debugging',
  '--no-first-run',
  '--no-default-browser-check',
  '--disable-search-engine-choice-screen',
  '--autoplay-policy=no-user-gesture-required',
  '--mute-audio',
  '--window-size=1280,860',
  'about:blank'
]
// Headless Chrome is challenged as a bot by some sites (Cloudflare on
// vimeo.com): `--headful` runs a real window, placed off screen.
if (!headful) args.unshift('--headless=new')
else args.unshift('--window-position=-32000,-32000')
const b = Browser.launch(CHROME, args)
await b.send('Target.setDiscoverTargets', { discover: true })
const { id: extId } = await b.send('Extensions.loadUnpacked', { path: EXTENSION })

async function sw() {
  const t = await b.waitFor(
    async () => (await b.send('Target.getTargets')).targetInfos.find((x) => x.type === 'service_worker' && x.url.startsWith(`chrome-extension://${extId}/`)),
    20000,
    'extension service worker'
  )
  return b.attach(t.targetId)
}
let worker = await sw()
// A fake pairing: the video tab shows only for a paired extension. The token
// is a constant that no VoltGet knows; nothing can be sent with it.
await worker.eval(`chrome.storage.local.set({ installId: '123e4567-e89b-42d3-a456-426614174000', pairingToken: '${'c'.repeat(64)}' })`)

// Runs in the page (written here, never taken from a page): play every video,
// muted, and press a visible play button if the player has one.
const PLAY = `(() => {
  let n = 0
  for (const v of document.querySelectorAll('video')) { try { v.muted = true; const p = v.play(); if (p && p.catch) p.catch(() => {}); n++ } catch (_) {} }
  const sel = ['button[aria-label*="Play" i]', '.vp-big-play-button', '.ytp-large-play-button', '.vjs-big-play-button', '.plyr__control--overlaid', '[data-play-button]', '.play-button', 'button.play']
  for (const s of sel) { const el = document.querySelector(s); if (el && el.offsetParent !== null) { try { el.click(); n++; break } catch (_) {} } }
  return n
})()`

const cases = []
const report = []
for (const site of sites) {
  const started = Date.now()
  const row = { name: site.name, url: site.url }
  let page
  let targetId
  try {
    ;({ targetId } = await b.send('Target.createTarget', { url: 'about:blank' }))
    page = await b.attach(targetId)
    await page.send('Page.enable')
    await page.send('Runtime.enable')
    const t0 = Date.now()
    await page.send('Page.navigate', { url: site.url })
    // The tab as the extension knows it.
    worker = await sw().catch(() => worker)
    const tabId = await b.waitFor(
      async () => worker.eval(`chrome.tabs.query({}).then((ts) => { const t = ts.find((x) => (x.url || x.pendingUrl || '').startsWith(${JSON.stringify(site.url.split('#')[0].slice(0, 60))})); return t ? t.id : null })`).catch(() => null),
      20000,
      'the tab'
    )
    let firstMedia = null
    let grabberAt = null
    const deadline = t0 + (site.waitMs || 25000)
    let played = 0
    while (Date.now() < deadline) {
      if (Date.now() - t0 > 2500 && played < 3) {
        played++
        // In every frame the page lets a script into (cross-origin frames: the
        // extension's own `scripting` from the worker).
        // A site's own play control (a poster that builds the player on click).
        if (site.click) await page.eval(`(() => { const el = document.querySelector(${JSON.stringify(site.click)}); if (el) el.click(); return !!el })()`, { timeoutMs: 5000 }).catch(() => 0)
        await page.eval(PLAY, { timeoutMs: 5000 }).catch(() => 0)
        await worker
          .eval(`chrome.scripting.executeScript({ target: { tabId: ${tabId}, allFrames: true }, func: () => { for (const v of document.querySelectorAll('video')) { try { v.muted = true; v.play().catch(() => {}) } catch (_) {} } ; const b = document.querySelector('.vp-big-play-button, button[aria-label*="Play" i], .vjs-big-play-button'); if (b) try { b.click() } catch (_) {} } }).then(() => 1, () => 0)`)
          .catch(() => 0)
      }
      const media = await worker.eval(`VG.store.media(${tabId})`).catch(() => [])
      if (!firstMedia && media.some((m) => ['hls', 'dash', 'video', 'audio'].includes(m.kind))) firstMedia = Date.now() - t0
      if (!grabberAt && (await page.eval(`!!document.querySelector('voltget-grabber')`).catch(() => false))) grabberAt = Date.now() - t0
      if (firstMedia && grabberAt && Date.now() - t0 > (site.settleMs || 8000)) break
      await sleep(250)
    }
    const media = await worker.eval(`VG.store.media(${tabId})`).catch(() => [])
    const frames = await worker
      .eval(`chrome.scripting.executeScript({ target: { tabId: ${tabId}, allFrames: true }, func: () => location.href }).then((r) => r.map((x) => [x.frameId, x.result]), () => [])`)
      .catch(() => [])
    const frameUrl = new Map(frames)
    const tab = await worker.eval(`chrome.tabs.get(${tabId}).then((t) => ({ url: t.url, title: t.title }))`).catch(() => ({}))
    const kinds = media.filter((m) => ['hls', 'dash', 'video', 'audio'].includes(m.kind))
    // The frame the person would use: the one with a manifest, else any media.
    const pick = kinds.find((m) => m.kind === 'hls' || m.kind === 'dash') || kinds[0]
    const frameId = pick ? pick.frameId : 0
    const inFrame = kinds.filter((m) => m.frameId === frameId)
    Object.assign(row, {
      detect_ms: firstMedia,
      video_tab_ms: grabberAt,
      detected: kinds.map((m) => ({ kind: m.kind, mime: m.mime, size: m.size, frameId: m.frameId, host: new URL(m.url).host })),
      frame: frameUrl.get(frameId) || null,
      tab_url: tab.url,
      total_ms: Date.now() - started
    })
    cases.push({
      name: site.name,
      page_url: (tab.url || site.url).split('#')[0],
      frame_url: frameId !== 0 && frameUrl.get(frameId) ? String(frameUrl.get(frameId)).split('#')[0] : undefined,
      title: frameId === 0 ? tab.title : undefined,
      candidates: inFrame.slice(0, 30).map((m) => ({ url: m.url, kind: m.kind, mime: m.mime || undefined, size: m.size || undefined })),
      user_agent: await worker.eval('navigator.userAgent').catch(() => undefined)
    })
  } catch (e) {
    row.error = String(e.message || e).slice(0, 300)
    cases.push({ name: site.name, page_url: site.url, candidates: [] })
  }
  try {
    if (targetId) await b.send('Target.closeTarget', { targetId })
  } catch (_) {}
  console.log(JSON.stringify(row))
  report.push(row)
}
fs.writeFileSync(outFile, JSON.stringify(cases, null, 2))
fs.writeFileSync(outFile.replace(/\.json$/, '') + '.detect.json', JSON.stringify(report, null, 2))
await b.close()
fs.rmSync(profile, { recursive: true, force: true })
