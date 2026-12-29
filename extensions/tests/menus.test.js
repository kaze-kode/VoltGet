// SPDX-License-Identifier: AGPL-3.0-only
// "Download with VoltGet" on a link (Owner Override 05): the link's own
// address — not the page's — goes to VoltGet's Add Download window to be
// confirmed there; a VoltGet that is missing or not answering leaves the
// browser to download that one link, as before; normal downloads untouched.
//
//   node --test extensions/tests/*.test.js
'use strict'
const test = require('node:test')
const assert = require('node:assert/strict')
const { loadBackground, answerWith, pairFake, until } = require('./harness')

const PAGE = 'https://www.example.com/releases/'
const LINK = 'https://cdn.example.com/files/setup-1.2.exe'
const TAB = { id: 4, url: PAGE, incognito: false, cookieStoreId: '0' }
const COOKIES = [{ name: 'session', value: 'S1', domain: 'cdn.example.com', storeId: '0' }]

function added(env) {
  return env.host.posted.filter((x) => x.body.type === 'add').map((x) => x.body.data)
}

async function rightClick(features, respond = answerWith((e) => (e.body.type === 'add' ? { type: 'added', data: { results: [{ index: 0, download_id: null, error: null }] } } : undefined))) {
  const env = loadBackground({ cookies: COOKIES, respond })
  await pairFake(env)
  await env.chrome.storage.session.set({ appFeatures: features })
  await env.VG.menus.onClicked({ menuItemId: 'voltget-download', linkUrl: LINK, pageUrl: PAGE }, TAB)
  return env
}

test('a right-clicked link goes to VoltGet as the link, from its page, to be confirmed in the Add Download window', async () => {
  const env = await rightClick(['review', 'user_agent'])
  const [data] = await until(() => added(env).length && added(env))
  assert.equal(data.review, true, 'VoltGet opens its Add Download window instead of creating it')
  assert.equal(data.items.length, 1)
  assert.equal(data.items[0].url, LINK, 'the link target, not the page it is on')
  assert.equal(data.items[0].referrer, PAGE)
  assert.equal(data.items[0].kind, 'file')
  assert.deepEqual(data.items[0].cookies.map((c) => c.name), ['session'], "the link's own site's cookies, for a download behind a sign-in")
  // Accepted for review: the browser does not download it as well.
  assert.deepEqual(env.calls.download, [])
})

test('a VoltGet that does not offer review is sent the same add without the field it would refuse', async () => {
  const env = await rightClick(['user_agent'])
  const [data] = await until(() => added(env).length && added(env))
  assert.equal('review' in data, false)
  assert.equal(data.items[0].url, LINK)
})

// Round 97 (B1): a browser session that began before VoltGet was running has
// no feature list; the click asks VoltGet once (without starting it) instead
// of sending an add that skips the Add Download window.
test('with no feature list yet this session, a right-click asks VoltGet first and still goes to the Add Download window', async () => {
  const env = loadBackground({
    cookies: COOKIES,
    respond: answerWith((e) => {
      if (e.body.type === 'hello') return { type: 'hello_ok', data: { app_version: '1.0.0', protocol_version: 1, paired: true, features: ['review'] } }
      if (e.body.type === 'add') return { type: 'added', data: { results: [{ index: 0, download_id: null, error: null }] } }
      return undefined
    })
  })
  await pairFake(env)
  await env.VG.menus.onClicked({ menuItemId: 'voltget-download', linkUrl: LINK, pageUrl: PAGE }, TAB)
  const [data] = await until(() => added(env).length && added(env))
  assert.equal(data.review, true, 'sent without review: VoltGet would create it without asking')
  const hellos = env.host.posted.filter((x) => x.body.type === 'hello')
  assert.ok(hellos.length >= 1 && hellos.every((h) => !h.launch), 'asked without starting VoltGet')
})

test('VoltGet not running at the click: the list the last VoltGet gave stands in, so a started VoltGet still reviews it', async () => {
  const env = loadBackground({
    cookies: COOKIES,
    respond: answerWith((e) => {
      if (e.body.type === 'hello') return { type: 'app_unavailable' }
      if (e.body.type === 'add') return { type: 'added', data: { results: [{ index: 0, download_id: null, error: null }] } }
      return undefined
    })
  })
  await pairFake(env)
  await env.chrome.storage.local.set({ appFeatures: ['review'] })
  await env.VG.menus.onClicked({ menuItemId: 'voltget-download', linkUrl: LINK, pageUrl: PAGE }, TAB)
  const [data] = await until(() => added(env).length && added(env))
  assert.equal(data.review, true)
})

test('VoltGet missing or not answering: that one link is downloaded by the browser, so the click is never lost', async () => {
  // The host is not installed: the port drops at once.
  const env = await rightClick(['review'], (e, port) => port.drop('Specified native messaging host not found.'))
  await until(() => env.calls.download.length)
  assert.deepEqual(env.calls.download.map((d) => d.url), [LINK])
})

test('not paired: nothing is sent to VoltGet, and the browser keeps the link', async () => {
  const env = loadBackground({ cookies: COOKIES, respond: answerWith(undefined) })
  await env.VG.menus.onClicked({ menuItemId: 'voltget-download', linkUrl: LINK, pageUrl: PAGE }, TAB)
  await until(() => env.calls.download.length)
  assert.deepEqual(added(env), [])
  assert.deepEqual(env.calls.download.map((d) => d.url), [LINK])
})

test('Alt+click, the deliberate "VoltGet, now" shortcut, still adds the link as it always has', async () => {
  const env = loadBackground({ cookies: COOKIES, respond: answerWith((e) => (e.body.type === 'add' ? { type: 'added', data: { results: [{ index: 0, download_id: 3, error: null }] } } : undefined)) })
  await pairFake(env)
  await env.chrome.storage.session.set({ appFeatures: ['review'] })
  await env.VG.menus.forceLink(LINK, PAGE, TAB)
  const [data] = await until(() => added(env).length && added(env))
  assert.equal('review' in data, false)
  assert.equal(data.items[0].url, LINK)
})

test('only http and https links are sent; other schemes are not VoltGet’s', async () => {
  for (const linkUrl of ['javascript:alert(1)', 'file:///C:/Windows/win.ini', 'chrome://settings', 'data:text/html,hi', 'mailto:a@b.c']) {
    const env = loadBackground({ cookies: COOKIES, respond: answerWith(undefined) })
    await pairFake(env)
    await env.VG.menus.onClicked({ menuItemId: 'voltget-download', linkUrl, pageUrl: PAGE }, TAB)
    await new Promise((r) => setTimeout(r, 20))
    assert.deepEqual(added(env), [], linkUrl)
    assert.deepEqual(env.calls.download, [], linkUrl)
  }
})

test('the menu item is for links (and media, selections and pages), never a rewrite of normal downloads', () => {
  const env = loadBackground()
  const made = []
  env.chrome.contextMenus.create = (item) => made.push(item)
  env.VG.menus.install()
  for (const fn of env.chrome.runtime.onInstalled.listeners) fn()
  return until(() => made.length === 2).then(() => {
    const vg = made.find((m) => m.id === 'voltget-download')
    assert.equal(vg.title, 'Download with VoltGet')
    assert.ok(vg.contexts.includes('link'))
    assert.ok(made.some((m) => m.id === 'voltget-download-all'))
    // Round 93: the extension's own "Download with the browser" item is gone
    // (the browser's own "Save link as…" and Alt+Shift+click remain).
    assert.ok(!made.some((m) => m.id === 'voltget-browser-download'))
    assert.deepEqual([...new Set(made.map((m) => m.id))].sort(), ['voltget-download', 'voltget-download-all'])
  })
})

// ── ENG-085: Download all links with VoltGet ──────────────────────────────

async function allLinksClick(features, pageLinks) {
  const env = loadBackground({ cookies: COOKIES, respond: answerWith((e) => (e.body.type === 'add' ? { type: 'added', data: { results: [] } } : undefined)) })
  await pairFake(env)
  await env.chrome.storage.session.set({ appFeatures: features })
  const injected = []
  env.chrome.scripting.executeScript = async (opts) => {
    injected.push(opts)
    return [{ result: pageLinks(opts.args && opts.args[0]) }]
  }
  await env.VG.menus.onClicked({ menuItemId: 'voltget-download-all', pageUrl: PAGE, frameId: 0 }, TAB)
  return { env, injected }
}

test('every link a page holds goes to VoltGet to choose from, and nothing is downloaded or created by the click', async () => {
  // A page with 200 links, a repeat, a javascript: one and a mailto: one.
  const links = Array.from({ length: 200 }, (_, i) => `https://cdn.example.com/files/f${i}.zip`)
  const { env, injected } = await allLinksClick(['review', 'review_many'], () => [...links, links[3], 'javascript:void(0)', 'mailto:a@example.com'])
  const [data] = await until(() => added(env).length && added(env))
  assert.equal(data.review, true, 'reviewed in VoltGet: the Batch window; the app creates nothing for a review')
  assert.equal(data.items.length, 200, 'each link once, only addresses a download can use')
  assert.deepEqual(data.items.map((i) => i.url), links)
  assert.ok(data.items.every((i) => i.referrer === PAGE && i.kind === 'file' && i.cookies.length === 0), 'from this page; no cookies read for them')
  assert.equal(injected.length, 1, 'read once from the page, no crawl')
  // From the background's own realm: compared as JSON.
  assert.equal(JSON.stringify(injected[0].target), JSON.stringify({ tabId: TAB.id, frameIds: [0] }), 'the frame that was clicked')
  assert.equal(injected[0].args[0], 1000)
  assert.deepEqual(env.calls.download, [], 'the browser downloads nothing either')
})

test('an older VoltGet gets at most what it accepts, and a huge page stays inside one message', async () => {
  const many = Array.from({ length: 1500 }, (_, i) => `https://cdn.example.com/${'x'.repeat(900)}/${i}`)
  const old = await allLinksClick(['review'], (most) => many.slice(0, most))
  const [a] = await until(() => added(old.env).length && added(old.env))
  assert.equal(a.items.length, 200, "an app without review_many keeps an add's limit")
  const now = await allLinksClick(['review', 'review_many'], (most) => many.slice(0, most))
  const [b] = await until(() => added(now.env).length && added(now.env))
  assert.ok(b.items.length < 1000 && b.items.reduce((n, i) => n + i.url.length, 0) <= 512 * 1024, `bounded: ${b.items.length}`)
  const empty = await allLinksClick(['review', 'review_many'], () => [])
  await new Promise((r) => setTimeout(r, 50))
  assert.equal(added(empty.env).length, 0, 'a page without links sends nothing')
})

// Round 97 (B7): a VoltGet that reviews 1000 links gets them all, not 200.
test('all links of a page past 200 reach a VoltGet that reviews up to 1000', async () => {
  const links = Array.from({ length: 500 }, (_, i) => `https://cdn.example.com/files/f${i}.zip`)
  const { env } = await allLinksClick(['review', 'review_many'], (most) => links.slice(0, most))
  const [data] = await until(() => added(env).length && added(env))
  assert.equal(data.items.length, 500)
})

// Round 97 (B6): the host ends the session on a message over 1 MiB, so a
// large add is cut to what fits instead of the whole click being lost.
test('a large add stays inside one native message', async () => {
  const env = loadBackground({
    respond: (e, port) => {
      if (JSON.stringify(e).length > 1024 * 1024) return port.drop('Native host has exited.')
      if (e.body.type === 'add') port.reply({ v: 1, id: e.id, body: { type: 'added', data: { results: e.body.data.items.map((_, index) => ({ index, download_id: index + 1, error: null })) } } })
    }
  })
  await pairFake(env)
  await env.chrome.storage.session.set({ appFeatures: ['user_agent'] })
  const cookies = Array.from({ length: 30 }, (_, i) => ({ name: 'c' + i, value: 'v'.repeat(250) }))
  const items = Array.from({ length: 150 }, (_, i) => ({ url: `https://cdn.example.com/files/f${i}.zip`, kind: 'file', referrer: PAGE, cookies }))
  const r = await env.VG.actions.add(items)
  assert.equal(r.ok, true, 'the click was lost: ' + JSON.stringify(r))
  const [data] = added(env)
  assert.ok(data.items.length > 0 && data.items.length < 150, `${data.items.length}`)
  assert.ok(new TextEncoder().encode(JSON.stringify(env.host.posted.find((x) => x.body.type === 'add'))).length <= 1024 * 1024)
})

// Round 97 (B5): in Firefox, a private window's link that VoltGet does not
// take is downloaded in private browsing, not the normal session.
test("in Firefox the browser's own download of a private window's link stays private", async () => {
  const env = loadBackground({ cookies: COOKIES, respond: answerWith(undefined) })
  env.chrome.runtime.getBrowserInfo = async () => ({ name: 'Firefox', version: '140.0' })
  await pairFake(env)
  const priv = Object.assign({}, TAB, { incognito: true, cookieStoreId: 'firefox-private' })
  await env.VG.menus.onClicked({ menuItemId: 'voltget-download', linkUrl: LINK, pageUrl: PAGE }, priv)
  await until(() => env.calls.download.length)
  assert.equal(env.calls.download[0].url, LINK)
  assert.equal(env.calls.download[0].incognito, true, 'downloaded in the normal session')
  const box = Object.assign({}, TAB, { cookieStoreId: 'firefox-container-2' })
  await env.VG.menus.inBrowser(LINK, box)
  assert.equal(env.calls.download[1].cookieStoreId, 'firefox-container-2')
})

test('the all-links item is offered on pages and frames only', () => {
  const env = loadBackground({})
  const made = []
  env.chrome.contextMenus.create = (m) => made.push(m)
  env.VG.menus.create()
  return new Promise((r) => setTimeout(r, 20)).then(() => {
    const all = made.find((m) => m.id === 'voltget-download-all')
    assert.ok(all, JSON.stringify(made))
    assert.equal(JSON.stringify(all.contexts), JSON.stringify(['page', 'frame']))
  })
})

// ENG-088: one video-site list (lib/videosites.js), used by the context menu
// here and read by VoltGet's Core when it is built (media_analysis.rs).
const fs = require('node:fs')
const path = require('node:path')
const EXT_DIR = path.join(__dirname, '..', 'browser')

test('video-site pages are the one list in lib/videosites.js: the site and names under it, nothing else', () => {
  const env = loadBackground()
  const sites = env.VG.VIDEO_SITES
  assert.ok(Object.isFrozen(sites))
  assert.ok(sites.length >= 15)
  for (const site of sites) {
    assert.equal(site, site.toLowerCase())
    assert.equal(env.VG.mediaSites.isVideoPage(`https://${site}/watch?v=1`), true, site)
    assert.equal(env.VG.mediaSites.isVideoPage(`https://www.${site}/watch?v=1`), true, site)
    assert.equal(env.VG.mediaSites.isVideoPage(`https://not${site}/watch?v=1`), false, `not${site}`)
    assert.equal(env.VG.mediaSites.isVideoPage(`https://${site}.evil.example/watch`), false, `${site}.evil.example`)
  }
  // The two sites the Core already sent to the site reader and the extension
  // did not know (the drift a second list let in).
  assert.equal(env.VG.mediaSites.isVideoPage('https://artist.bandcamp.com/track/x'), true)
  assert.equal(env.VG.mediaSites.isVideoPage('https://streamable.com/abc'), true)
  assert.equal(env.VG.mediaSites.isVideoPage('https://M.YouTube.com/watch?v=1'), true, 'host names are not case-sensitive')
  assert.equal(env.VG.mediaSites.isVideoPage('not a url'), false)
  assert.equal(env.VG.mediaSites.isVideoPage('https://www.example.com/video.mp4'), false)
})

test('the list is a plain JSON array of host names, as the Core reads it', () => {
  const js = fs.readFileSync(path.join(EXT_DIR, 'lib', 'videosites.js'), 'utf8')
  const at = js.indexOf('VG.VIDEO_SITES')
  const open = js.indexOf('[', at)
  const close = js.indexOf(']', open)
  const parsed = JSON.parse(js.slice(open, close + 1))
  assert.deepEqual(parsed, [...loadBackground().VG.VIDEO_SITES])
  for (const s of parsed) assert.match(s, /^[a-z0-9-]+(\.[a-z0-9-]+)+$/)
  assert.equal(new Set(parsed).size, parsed.length, 'no site twice')
})

test('Chrome (importScripts) and Firefox (manifest) load the same scripts, the list among them', () => {
  const manifest = JSON.parse(fs.readFileSync(path.join(EXT_DIR, 'manifest.json'), 'utf8'))
  const bg = fs.readFileSync(path.join(EXT_DIR, 'background.js'), 'utf8')
  const imported = [...bg.match(/importScripts\(([^)]*)\)/)[1].matchAll(/'([^']+)'/g)].map((m) => m[1])
  assert.deepEqual(imported, manifest.background.scripts.filter((s) => s !== 'background.js'))
  assert.ok(imported.indexOf('lib/videosites.js') < imported.indexOf('lib/menus.js'))
})

test('no other extension file keeps a copy of the video-site list', () => {
  const copies = []
  const walk = (dir) => {
    for (const e of fs.readdirSync(dir, { withFileTypes: true })) {
      const p = path.join(dir, e.name)
      if (e.isDirectory()) walk(p)
      else if (/\.(js|html|json)$/.test(e.name) && e.name !== 'videosites.js' && /dailymotion/i.test(fs.readFileSync(p, 'utf8'))) copies.push(path.relative(EXT_DIR, p))
    }
  }
  walk(EXT_DIR)
  assert.deepEqual(copies, [])
})
