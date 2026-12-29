// SPDX-License-Identifier: AGPL-3.0-only
// Round 93 diagnosis: every network request one page makes, as Chrome's
// DevTools sees it (resource type, MIME, status), to compare with what the
// extension's webRequest listener recorded. Throwaway profile, no extension.
//
//   node test-support/media-matrix/netlog.mjs <url> [waitMs] [--headful]
import fs from 'node:fs'
import os from 'node:os'
import path from 'node:path'
import { Browser } from '../e2e/cdp.mjs'

const [url, waitArg] = process.argv.slice(2).filter((a) => !a.startsWith('--'))
const waitMs = Number(waitArg) || 15000
const headful = process.argv.includes('--headful')
const profile = fs.mkdtempSync(path.join(os.tmpdir(), 'voltget-netlog-'))
const args = [`--user-data-dir=${profile}`, '--remote-debugging-pipe', '--no-first-run', '--no-default-browser-check', '--autoplay-policy=no-user-gesture-required', '--mute-audio', '--window-size=1280,860', 'about:blank']
if (!headful) args.unshift('--headless=new')
const b = Browser.launch('C:/Program Files/Google/Chrome/Application/chrome.exe', args)
await b.send('Target.setDiscoverTargets', { discover: true })
await b.send('Target.setAutoAttach', { autoAttach: true, waitForDebuggerOnStart: false, flatten: true })
const { targetId } = await b.send('Target.createTarget', { url: 'about:blank' })
const page = await b.attach(targetId)
const seen = new Map()
const sessions = new Set([page.sessionId])
b.on(async (m) => {
  if (m.method === 'Target.attachedToTarget') {
    const sid = m.params.sessionId
    sessions.add(sid)
    try {
      await b.send('Network.enable', {}, sid)
      await b.send('Runtime.runIfWaitingForDebugger', {}, sid)
    } catch (_) {}
  }
  if (m.method === 'Network.responseReceived') {
    const r = m.params.response
    seen.set(m.params.requestId, { type: m.params.type, status: r.status, mime: r.mimeType, url: r.url.slice(0, 160), target: m.sessionId === page.sessionId ? 'page' : 'sub' })
  }
})
await page.send('Network.enable')
await page.send('Page.enable')
await page.send('Page.navigate', { url })
await new Promise((r) => setTimeout(r, 3000))
await page.eval(`(() => { for (const v of document.querySelectorAll('video')) { v.muted = true; v.play().catch(() => {}) } })()`).catch(() => {})
await new Promise((r) => setTimeout(r, waitMs))
const rows = [...seen.values()].filter((x) => !/^(Image|Stylesheet|Font|Script|Document|Ping)$/.test(x.type) || /m3u8|mpd|mp4|webm/.test(x.url))
for (const x of rows) console.log(`${x.target}\t${x.type}\t${x.status}\t${x.mime}\t${x.url}`)
const vids = await page.eval(`[...document.querySelectorAll('video')].map(v => ({ src: (v.currentSrc || '').slice(0, 80), paused: v.paused, readyState: v.readyState }))`).catch(() => [])
console.log('videos:', JSON.stringify(vids))
await b.close()
fs.rmSync(profile, { recursive: true, force: true })
