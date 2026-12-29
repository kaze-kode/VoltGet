// SPDX-License-Identifier: AGPL-3.0-only
// Video Intelligence in the background (lib/videos.js, lib/media.js,
// lib/menus.js): what the video tab and the context menu ask VoltGet, and
// what they may send back. A fake browser and a fake VoltGet (harness.js).
//
//   node --test extensions/tests/*.test.js
'use strict'
const test = require('node:test')
const assert = require('node:assert/strict')
const { loadBackground, senders, pairFake, until, clone } = require('./harness')

const PAGE = 'https://www.example-video.com/watch/42'
const EMBED = 'https://player.example-cdn.net/embed/42'
const ANALYSIS = {
  analysis_id: 'a'.repeat(32),
  state: 'ready',
  title: 'A clip',
  engine: 'native',
  video: [
    { id: 'v:hls:1080:5000000:avc1.640028,mp4a.40.2', kind: 'video', label: '1080p · H.264 · AAC', recommended: true, size: { exactness: 'estimated', bytes: 90000000 } },
    { id: 'v:hls:720:2500000:avc1.64001f,mp4a.40.2', kind: 'video', label: '720p · H.264 · AAC', recommended: false, size: { exactness: 'estimated', bytes: 45000000 } }
  ],
  audio: [{ id: 'a:audio:0', kind: 'audio_original', label: 'Original audio · AAC', size: { exactness: 'unknown' } }],
  audio_languages: ['en', 'de'],
  subtitles: [{ key: 'ar', language: 'ar', automatic: false, formats: ['vtt'] }],
  can_process: true,
  existing: []
}

/** A VoltGet that offers `media_v2` and answers analyses and choices. */
function voltget(features = ['user_agent', 'media_v2', 'review'], analysis = ANALYSIS) {
  const seen = []
  return {
    seen,
    respond(env, port) {
      seen.push(env.body)
      const reply = (body) => port.reply({ v: 1, id: env.id, body })
      switch (env.body.type) {
        case 'hello':
          return reply({ type: 'hello_ok', data: { app_name: 'VoltGet', app_version: '1.0.0', protocol: 1, paired: true, features } })
        case 'media_analyze':
          return reply({ type: 'media_analysis', data: { analysis } })
        case 'media_download':
          return reply({ type: 'media_queued', data: { confirmation: 'shown' } })
        default:
          return reply({ type: 'error', data: { code: 'bad_request', message: 'unexpected' } })
      }
    }
  }
}

function sniffed(url, frameId, mime = 'application/vnd.apple.mpegurl') {
  return { tabId: 5, frameId, url, type: 'xmlhttprequest', statusCode: 200, responseHeaders: [{ name: 'Content-Type', value: mime }] }
}

async function loaded(app, tabs) {
  const env = loadBackground({ respond: app.respond, tabs: tabs || { 5: { id: 5, url: PAGE, title: 'A clip - Example', incognito: false } } })
  await pairFake(env)
  return env
}

/** As if everything the tab loaded was loaded `ms` earlier. */
async function age(env, tabId, ms) {
  const list = await env.VG.store.mediaRaw(tabId)
  await env.VG.store.setMedia(tabId, list.map((m) => ({ ...m, at: m.at - ms })))
}

test('the video tab asks VoltGet about what its own frame plays, and nothing else', async () => {
  const app = voltget()
  const env = await loaded(app)
  for (const fn of env.chrome.webRequest.onHeadersReceived.listeners) {
    fn(sniffed('https://cdn.example.net/a/master.m3u8?token=t', 0))
    fn(sniffed('https://other.example.org/b/master.m3u8', 3))
  }
  await until(async () => (await env.VG.store.media(5)).length === 2)
  const r = clone(await env.message({ type: 'grabber_analyze', title: 'A clip' }, senders.content(5, 0, PAGE + '#t=10')))
  assert.equal(r.ok, true)
  assert.equal(r.analysis.analysis_id, ANALYSIS.analysis_id)
  const asked = app.seen.find((b) => b.type === 'media_analyze').data
  assert.equal(asked.page_url, PAGE, 'the frame address, without its fragment')
  assert.deepEqual(asked.candidates.map((c) => c.url), ['https://cdn.example.net/a/master.m3u8?token=t'], 'only this frame’s media')
  assert.equal(asked.candidates[0].kind, 'hls')
  assert.equal(asked.page_title, 'A clip')
  assert.equal(asked.private, false)

  // A second ask within the cache's life does not go back to VoltGet.
  const before = app.seen.filter((b) => b.type === 'media_analyze').length
  await env.message({ type: 'grabber_analyze' }, senders.content(5, 0, PAGE))
  assert.equal(app.seen.filter((b) => b.type === 'media_analyze').length, before)

  // An embedded player asks about its own frame, with its own address.
  await env.message({ type: 'grabber_analyze' }, senders.content(5, 3, EMBED))
  const embed = app.seen.filter((b) => b.type === 'media_analyze').at(-1).data
  assert.equal(embed.page_url, EMBED)
  assert.deepEqual(embed.candidates.map((c) => c.url), ['https://other.example.org/b/master.m3u8'])
})

test('a choice from the video tab must be one VoltGet offered, starts at once, and carries only real languages and subtitles', async () => {
  const app = voltget()
  const env = await loaded(app)
  const page = senders.content(5, 0, PAGE)
  await env.message({ type: 'grabber_analyze' }, page)
  const send = (choice) => env.message({ type: 'grabber_download', choice }, page).then(clone)

  const ok = await send({ analysis_id: ANALYSIS.analysis_id, option_id: ANALYSIS.video[1].id, audio_language: 'de', subtitles: ['ar', 'xx'] })
  assert.deepEqual(ok, { ok: true, confirmation: 'shown', download_id: null })
  const sent = app.seen.find((b) => b.type === 'media_download').data
  assert.equal(sent.option_id, ANALYSIS.video[1].id)
  assert.equal(sent.confirm, false, 'one click on the video tab starts it (round 93), as a browser download does')
  assert.equal(sent.audio_language, 'de')
  assert.deepEqual(sent.subtitles, ['ar'], 'a subtitle the source does not have is dropped')

  // Not offered, another analysis, a language the source does not have.
  assert.equal((await send({ analysis_id: ANALYSIS.analysis_id, option_id: 'v:made-up' })).state, 'refused')
  assert.equal((await send({ analysis_id: 'b'.repeat(32), option_id: ANALYSIS.video[0].id })).state, 'expired')
  await send({ analysis_id: ANALYSIS.analysis_id, option_id: ANALYSIS.video[0].id, audio_language: 'fr' })
  assert.equal(app.seen.filter((b) => b.type === 'media_download').at(-1).data.audio_language, undefined)
  assert.equal(app.seen.filter((b) => b.type === 'media_download').length, 2, 'refused choices never reached VoltGet')
})

test('a single-page navigation forgets what the last video played', async () => {
  const app = voltget()
  const env = await loaded(app)
  for (const fn of env.chrome.webRequest.onHeadersReceived.listeners) fn(sniffed('https://cdn.example.net/a/master.m3u8', 0))
  await until(async () => (await env.VG.store.media(5)).length === 1)
  await env.message({ type: 'grabber_analyze' }, senders.content(5, 0, PAGE))
  const fire = (url) => env.chrome.tabs.onUpdated.listeners.forEach((fn) => fn(5, { url }))
  fire(PAGE) // first sight of the tab's address
  fire(PAGE + '#comments') // same page
  assert.equal((await env.VG.store.media(5)).length, 1)
  await age(env, 5, 60_000)
  fire('https://www.example-video.com/watch/43') // the next video, without a document load
  await until(async () => (await env.VG.store.media(5)).length === 0)
  assert.equal(await env.VG.videos.cached(5, ANALYSIS.analysis_id), null, 'its analysis is gone too')
})

// Round 97 (B10): the worker stops while a video is paused; the next
// single-page navigation wakes a new one, which still forgets the old media.
test('the first single-page navigation after a worker restart still forgets the last video', async () => {
  const env = await loaded(voltget())
  for (const fn of env.chrome.webRequest.onHeadersReceived.listeners) fn(sniffed('https://cdn.example.net/a/master.m3u8', 0))
  await until(async () => (await env.VG.store.media(5)).length === 1)
  env.chrome.tabs.onUpdated.listeners.forEach((fn) => fn(5, { url: PAGE }))
  await until(async () => (await env.chrome.storage.session.get('tabUrl:5'))['tabUrl:5'] === PAGE)
  // A new worker over the same session storage.
  const next = await loaded(voltget())
  Object.assign(next.chrome.storage.session.data, clone(env.chrome.storage.session.data))
  assert.equal((await next.VG.store.media(5)).length, 1)
  await age(next, 5, 60_000)
  next.chrome.tabs.onUpdated.listeners.forEach((fn) => fn(5, { url: 'https://www.example-video.com/watch/43' }))
  assert.ok(await until(async () => (await next.VG.store.media(5)).length === 0), 'the previous video is still listed')
})

test('an older VoltGet is asked to update rather than given a guess, and private windows follow the setting', async () => {
  const app = voltget(['user_agent'])
  const env = await loaded(app, { 5: { id: 5, url: PAGE, incognito: true } })
  const priv = senders.content(5, 0, PAGE, true)
  assert.equal(clone(await env.message({ type: 'grabber_analyze' }, priv)).state, 'private_disabled')
  await env.VG.store.updateSettings({ capturePrivate: true })
  assert.equal(clone(await env.message({ type: 'grabber_analyze' }, priv)).state, 'update_voltget')
  assert.ok(!app.seen.some((b) => b.type === 'media_analyze'))
})

test('the context menu on a video reads it and starts its recommended (best) choice at once', async () => {
  const app = voltget()
  const env = await loaded(app)
  await env.VG.native.hello({ launch: false })
  await env.VG.menus.onClicked({ menuItemId: 'voltget-download', mediaType: 'video', srcUrl: 'blob:https://www.example-video.com/1', pageUrl: PAGE, frameId: 0 }, { id: 5, url: PAGE, title: 'A clip', incognito: false })
  const sent = app.seen.find((b) => b.type === 'media_download')
  assert.ok(sent, 'a choice was sent')
  assert.equal(sent.data.option_id, ANALYSIS.video[0].id, 'the recommended one')
  assert.equal(sent.data.confirm, false)
  assert.ok(!app.seen.some((b) => b.type === 'add'), 'not added as a link')

  // A protected video: nothing is sent; the page is told why.
  const drm = voltget(undefined, { ...ANALYSIS, state: 'protected', video: [], audio: [], reason: 'This video is protected (DRM).' })
  const env2 = await loaded(drm)
  const notices = []
  env2.chrome.tabs.sendMessage = (_tabId, msg) => notices.push(clone(msg))
  await env2.VG.native.hello({ launch: false })
  await env2.VG.menus.onClicked({ menuItemId: 'voltget-download', mediaType: 'video', srcUrl: 'blob:x', pageUrl: PAGE, frameId: 0 }, { id: 5, url: PAGE, incognito: false })
  assert.ok(!drm.seen.some((b) => b.type === 'media_download' || b.type === 'add'))
  assert.deepEqual(notices.at(-1), { type: 'voltget_notice', state: 'protected', reason: 'This video is protected (DRM).' })
})

// ── round 93 ───────────────────────────────────────────────────────────────

test('a byte range of one track is never offered as a file (Vimeo /range/, ?range=)', () => {
  const env = loadBackground()
  const c = (url, mime) => env.VG.media.classify(url, mime, 'xmlhttprequest')
  assert.equal(c('https://vod-adaptive-ak.vimeocdn.com/exp=1~acl=x/abc/v2/range/prot/cmFuZ2U9MC0xMDA/avf/1234.mp4', 'video/mp4'), 'video', 'a path that only says range is no fragment by itself')
  assert.equal(c('https://vod-adaptive-ak.vimeocdn.com/abc/sep/video/1234/chop/range/0-1048575.mp4', 'video/mp4'), null)
  assert.equal(c('https://cdn.example.net/v/1234.mp4?range=0-1048575', 'video/mp4'), null)
  assert.equal(c('https://rr1---sn.googlevideo.com/videoplayback?itag=137&range=0-123456&mime=video%2Fmp4', 'video/mp4'), null)
  assert.equal(c('https://cdn.example.net/v/film.mp4?bytes=100-', 'video/mp4'), null)
  // A whole file, and a manifest with "range" in a word, still count.
  assert.equal(c('https://cdn.example.net/v/film.mp4', 'video/mp4'), 'video')
  assert.equal(c('https://cdn.example.net/orange/master.m3u8', 'application/vnd.apple.mpegurl'), 'hls')
})

test('an embedded player is analysed with the tab as its embedder, only for a VoltGet that takes it', async () => {
  const tabs = { 5: { id: 5, url: PAGE + '#t=3', title: 'A clip', incognito: false } }
  const old = voltget(['user_agent', 'media_v2'])
  const envOld = await loaded(old, tabs)
  for (const fn of envOld.chrome.webRequest.onHeadersReceived.listeners) fn(sniffed('https://other.example.org/b/master.m3u8', 3))
  await until(async () => (await envOld.VG.store.media(5)).length === 1)
  await envOld.message({ type: 'grabber_analyze' }, { ...senders.content(5, 3, EMBED), tab: { id: 5, url: PAGE, incognito: false } })
  assert.equal(old.seen.find((b) => b.type === 'media_analyze').data.embedder_url, undefined, 'an older VoltGet refuses unknown fields')

  const app = voltget(['user_agent', 'media_v2', 'media_embedder'])
  const env = await loaded(app, tabs)
  for (const fn of env.chrome.webRequest.onHeadersReceived.listeners) fn(sniffed('https://other.example.org/b/master.m3u8', 3))
  await until(async () => (await env.VG.store.media(5)).length === 1)
  // In a real browser a frame's sender carries the tab (the top page's address).
  const inFrame = { ...senders.content(5, 3, EMBED), tab: { id: 5, url: PAGE + '#t=3', incognito: false } }
  await env.message({ type: 'grabber_analyze' }, inFrame)
  const sent = app.seen.find((b) => b.type === 'media_analyze').data
  assert.equal(sent.page_url, EMBED)
  assert.equal(sent.embedder_url, PAGE, 'the tab address, without its fragment')
  // The top frame itself has no embedder.
  await env.message({ type: 'grabber_analyze', fresh: true }, senders.content(5, 0, PAGE))
  assert.equal(app.seen.filter((b) => b.type === 'media_analyze').at(-1).data.embedder_url, undefined)
})

test('a link sent to VoltGet is not fetched a second time by the browser download the page starts', async () => {
  const LINK = 'https://files.example.net/big.zip?sig=abc'
  const added = []
  const env = loadBackground({
    tabs: { 5: { id: 5, url: PAGE, incognito: false } },
    respond(e, port) {
      const reply = (body) => port.reply({ v: 1, id: e.id, body })
      if (e.body.type === 'hello') return reply({ type: 'hello_ok', data: { app_name: 'VoltGet', app_version: '1.0.0', protocol: 1, paired: true, features: ['user_agent'] } })
      if (e.body.type === 'add') {
        added.push(e.body.data)
        return reply({ type: 'added', data: { results: [{ download_id: 1 }] } })
      }
      if (e.body.type === 'handoff') return reply({ type: 'handoff_accepted', data: { download_id: 2 } })
      return reply({ type: 'error', data: { code: 'bad_request', message: 'unexpected' } })
    }
  })
  await pairFake(env)
  await env.VG.menus.forceLink(LINK, PAGE, { id: 5, url: PAGE, incognito: false })
  assert.equal(added.length, 1, 'VoltGet has it')
  // The page's own click becomes a browser download of the same file, under a fresh signature.
  const cancelled = []
  const erased = []
  env.chrome.downloads.cancel = async (id) => cancelled.push(id)
  env.chrome.downloads.erase = async (q) => erased.push(q.id)
  const item = { id: 77, url: 'https://files.example.net/big.zip?sig=def', state: 'in_progress', filename: '', mime: 'application/zip', totalBytes: 0 }
  assert.equal(await env.VG.handoff.duplicate(item), true)
  assert.deepEqual([cancelled, erased], [[77], [77]], 'the browser copy is cancelled and erased')
  // Once only: a later download of it is the person's own and is handed over as usual.
  assert.equal(await env.VG.handoff.duplicate({ ...item, id: 78 }), false)
  // A download this extension started itself is never touched.
  await env.VG.store.markSent(LINK)
  assert.equal(await env.VG.handoff.duplicate({ ...item, id: 79, byExtensionId: env.chrome.runtime.id }), false)
})

test('a DASH player’s numbered segments are a series, not files, and never push the manifest out', async () => {
  const app = voltget()
  const env = await loaded(app)
  const fire = (url, mime, size) =>
    env.chrome.webRequest.onHeadersReceived.listeners.forEach((fn) =>
      fn({ tabId: 5, frameId: 0, url, type: 'xmlhttprequest', statusCode: 200, responseHeaders: [{ name: 'Content-Type', value: mime }, { name: 'Content-Length', value: String(size) }] })
    )
  fire('https://dash.akamaized.net/akamai/bbb_30fps/bbb_30fps.mpd', 'application/dash+xml', 3060)
  await until(async () => (await env.VG.store.media(5)).length === 1)
  for (let i = 1; i <= 40; i++) fire(`https://dash.akamaized.net/akamai/bbb_30fps/bbb_30fps_1920x1080_8000k/bbb_30fps_1920x1080_8000k_${i}.m4v`, 'video/mp4', 4_000_000)
  await env.VG.media.record({ tabId: 5, frameId: 0, url: 'https://x.example/settle.mp4', type: 'xmlhttprequest', statusCode: 200, responseHeaders: [{ name: 'Content-Type', value: 'video/mp4' }, { name: 'Content-Length', value: '9000000' }] })
  const list = await env.VG.store.media(5)
  assert.ok(list.some((m) => m.kind === 'dash'), 'the manifest is still there')
  assert.ok(!list.some((m) => /_8000k_\d+\.m4v$/.test(m.url)), 'no segment is offered as a file')
  assert.ok(list.every((m) => m.url), 'the series marker never leaves lib/media.js')
  // Real files with numbers in their names, one each, stay files.
  const env2 = await loaded(voltget())
  for (const n of ['clip-1080.mp4', 'talk2026.mp4']) {
    await env2.VG.media.record({ tabId: 5, frameId: 0, url: 'https://files.example.org/v/' + n, type: 'media', statusCode: 200, responseHeaders: [{ name: 'Content-Type', value: 'video/mp4' }, { name: 'Content-Length', value: '50000000' }] })
  }
  assert.equal((await env2.VG.store.media(5)).length, 2)
  // An HTML page a player was pointed at is no video.
  assert.equal(env2.VG.media.classify('https://archive.org/download/x/', 'text/html', 'media'), null)
  assert.equal(env2.VG.media.classify('https://cdn.example.net/v/stream', 'application/octet-stream', 'media'), 'video')
  // Round 97: a JSON or XML answer (an error) is not media, even at a video's address.
  assert.equal(env2.VG.media.classify('https://cdn.example.net/v/clip.mp4', 'application/json', 'media'), null)
  assert.equal(env2.VG.media.classify('https://cdn.example.net/v/clip.mp4', 'application/xml; charset=utf-8', 'media'), null)
  assert.equal(env2.VG.media.classify('https://cdn.example.net/v/stream', 'application/json', 'media'), null)
})

test('with several videos on a page, the one under the pointer is analysed by its own file', async () => {
  const app = voltget()
  const env = await loaded(app)
  const media = (url, mime, size) => env.VG.media.record({ tabId: 5, frameId: 0, url, type: 'media', statusCode: 200, responseHeaders: [{ name: 'Content-Type', value: mime }, { name: 'Content-Length', value: String(size) }] })
  await media('https://cdn.example.net/a/master.m3u8', 'application/vnd.apple.mpegurl', 900)
  await media('https://files.example.net/clips/second.mp4?sig=1', 'video/mp4', 30_000_000)
  await media('https://files.example.net/clips/first.webm', 'video/webm', 20_000_000)
  const page = senders.content(5, 0, PAGE)
  await env.message({ type: 'grabber_analyze', src: 'https://files.example.net/clips/second.mp4?sig=2' }, page)
  const sent = app.seen.filter((b) => b.type === 'media_analyze').at(-1).data
  assert.deepEqual(sent.candidates.map((c) => c.url), ['https://files.example.net/clips/second.mp4?sig=1'], 'the pointed-at video, as the browser loaded it')
  // An address the frame never loaded is only a hint: everything it loaded goes.
  await env.message({ type: 'grabber_analyze', fresh: true, src: 'https://evil.example/x.mp4' }, page)
  assert.equal(app.seen.filter((b) => b.type === 'media_analyze').at(-1).data.candidates.length, 3)
})

// ── audit run 5 ────────────────────────────────────────────────────────────

// Audit run 5: the menu on a video starts VoltGet's recommended choice at
// once (round 93), so what is analysed must be the right-clicked video's
// own file, as the grabber's pointer hint already makes it. Every stream the
// frame loaded (an ad's, a preview's) was sent, and the pick could be one
// of those, started with no window to see it in.
test("the context menu on a video analyses that video's own file, not every stream of its frame", async () => {
  const app = voltget()
  const env = await loaded(app)
  await env.VG.native.hello({ launch: false })
  const media = (url, mime, size) => env.VG.media.record({ tabId: 5, frameId: 0, url, type: 'media', statusCode: 200, responseHeaders: [{ name: 'Content-Type', value: mime }, { name: 'Content-Length', value: String(size) }] })
  await media('https://ads.example-cdn.net/ad/master.m3u8', 'application/vnd.apple.mpegurl', 900)
  await media('https://files.example.net/clips/main.mp4?sig=1', 'video/mp4', 30_000_000)
  await env.VG.menus.onClicked({ menuItemId: 'voltget-download', mediaType: 'video', srcUrl: 'https://files.example.net/clips/main.mp4?sig=2', pageUrl: PAGE, frameId: 0 }, { id: 5, url: PAGE, title: 'A clip', incognito: false })
  const asked = app.seen.find((b) => b.type === 'media_analyze')
  assert.ok(asked, 'analysed')
  assert.deepEqual(asked.data.candidates.map((c) => c.url), ['https://files.example.net/clips/main.mp4?sig=1'])
})

// Audit run 5: a frame another site embeds is sent no Strict cookies of its
// own site by the browser (SameSite is judged against the top-level site).
// Its analysis asked VoltGet to read the frame's page and media with them.
test("an embedded frame's analysis carries no Strict cookies its site would not get under another site", async () => {
  const VICTIM = 'https://bank.example/embed/statement'
  const app = voltget()
  const env = loadBackground({
    respond: app.respond,
    tabs: { 5: { id: 5, url: 'https://evil.example/page', title: '', incognito: false } },
    cookies: [
      { name: 'session', value: 'STRICTVALUE', domain: 'bank.example', path: '/', secure: true, hostOnly: true, sameSite: 'strict', storeId: '0' },
      { name: 'pref', value: 'LAXVALUE', domain: 'bank.example', path: '/', secure: true, hostOnly: true, sameSite: 'lax', storeId: '0' }
    ]
  })
  await pairFake(env)
  await env.VG.media.record({ tabId: 5, frameId: 3, url: 'https://media.bank.example/v/master.m3u8', type: 'xmlhttprequest', statusCode: 200, responseHeaders: [{ name: 'Content-Type', value: 'application/vnd.apple.mpegurl' }] })
  await env.message({ type: 'grabber_analyze' }, { ...senders.content(5, 3, VICTIM), tab: { id: 5, url: 'https://evil.example/page', incognito: false } })
  const sent = JSON.stringify(app.seen.find((b) => b.type === 'media_analyze').data)
  assert.ok(sent.includes('LAXVALUE'), 'precondition: ' + sent)
  assert.ok(!sent.includes('STRICTVALUE'), 'a cross-site embedded frame was read with its Strict cookie: ' + sent)
})

// Audit run 5: a manifest in one frame (an ad's player) made two numbered
// files in another frame a "series" and hid them from every list.
test("another frame's manifest never turns this frame's numbered files into a series", async () => {
  const env = await loaded(voltget())
  const rec = (url, frameId, mime, size) => env.VG.media.record({ tabId: 5, frameId, url, type: 'media', statusCode: 200, responseHeaders: [{ name: 'Content-Type', value: mime }, { name: 'Content-Length', value: String(size) }] })
  await rec('https://ads.example-cdn.net/ad/master.m3u8', 4, 'application/vnd.apple.mpegurl', 900)
  await rec('https://files.example.org/talks/clip1.mp4', 0, 'video/mp4', 9_000_000)
  await rec('https://files.example.org/talks/clip2.mp4', 0, 'video/mp4', 9_000_000)
  const top = (await env.VG.store.media(5)).filter((m) => m.frameId === 0).map((m) => m.url).sort()
  assert.deepEqual(top, ['https://files.example.org/talks/clip1.mp4', 'https://files.example.org/talks/clip2.mp4'])
})

// ── the reading over a port ────────────────────────────────────────────────

function port(sender) {
  const got = []
  const on = { message: [], disconnect: [] }
  return {
    got,
    say: (m) => on.message.forEach((f) => f(m)),
    close: () => on.disconnect.forEach((f) => f()),
    end: { name: 'voltget-media', sender, onMessage: { addListener: (f) => on.message.push(f) }, onDisconnect: { addListener: (f) => on.disconnect.push(f) }, postMessage: (m) => got.push(clone(m)), disconnect() {} }
  }
}

const NEW = ['user_agent', 'media_v2', 'media_progress', 'media_cancel', 'media_output']

test('a reading gives every usable answer as it comes, and closing it stops it at VoltGet', async () => {
  const early = { ...ANALYSIS, partial: true, video: [{ ...ANALYSIS.video[0], outputs: [{ id: 'original', container: 'ts', processing: 'none' }, { id: 'mp4', container: 'mp4', processing: 'remux' }] }] }
  const app = voltget(NEW)
  const plain = app.respond
  let hold = false
  app.respond = (env, p) => {
    if (env.body.type !== 'media_analyze') return plain(env, p)
    app.seen.push(env.body)
    app.id = env.id
    p.reply({ v: 1, id: env.id, body: { type: 'media_progress', data: { analysis: early } } })
    if (!hold) p.reply({ v: 1, id: env.id, body: { type: 'media_analysis', data: { analysis: { ...early, partial: false } } } })
  }
  const env = await loaded(app)
  await env.VG.native.hello({ launch: false })
  const page = senders.content(5, 0, PAGE)
  const open = (extra) => {
    const c = port(page)
    env.chrome.runtime.onConnect.listeners.forEach((f) => f(c.end))
    c.say({ type: 'analyze', player: 1, duration: 61_000, ...extra })
    return c
  }
  const c = open()
  assert.ok(await until(() => c.got.some((m) => m.type === 'done')))
  assert.deepEqual(c.got.map((m) => m.type), ['progress', 'done'])
  const asked = app.seen.find((b) => b.type === 'media_analyze').data
  assert.deepEqual([asked.progress, asked.target, asked.duration_ms, asked.several], [true, 't5:f0:v1', 61_000, undefined])

  // The file type goes by name, the source's own when none is; an unoffered one is refused.
  const send = (output) => env.message({ type: 'grabber_download', choice: { analysis_id: ANALYSIS.analysis_id, option_id: early.video[0].id, output } }, page).then(clone)
  await send()
  assert.equal(app.seen.filter((b) => b.type === 'media_download').at(-1).data.output, 'original')
  await send('mp4')
  assert.equal(app.seen.filter((b) => b.type === 'media_download').at(-1).data.output, 'mp4')
  assert.equal((await send('mkv')).state, 'refused')

  hold = true
  const d = open({ player: 2 })
  assert.ok(await until(() => d.got.length === 1))
  d.close()
  assert.ok(await until(() => app.seen.some((b) => b.type === 'media_cancel')))
  assert.equal(app.seen.find((b) => b.type === 'media_cancel').data.request_id, app.id)
  // What it had found can still be sent, also by a worker started since.
  const next = await loaded(voltget(NEW))
  Object.assign(next.chrome.storage.session.data, clone(env.chrome.storage.session.data))
  assert.equal((await next.VG.videos.cached(5, ANALYSIS.analysis_id)).video.length, 1)
})

test('a page’s video is told from what else its frame loaded', async () => {
  const env = await loaded(voltget())
  const { pick } = env.VG.videos
  const now = Date.now()
  const m = (url, ago, more) => ({ url, kind: 'hls', frameId: 0, at: now - ago, ...more })
  const urls = (r) => clone(r.candidates.map((c) => c.url))
  const list = [m('https://c.example/next.m3u8', 1000), m('https://c.example/last.m3u8', 90_000, { past: true })]
  // The next video in the same player; the same one playing on after the page changed its address.
  assert.deepEqual(urls(pick(list, 0, { since: now - 2000 })), ['https://c.example/next.m3u8'])
  assert.deepEqual(urls(pick([list[1]], 0, { since: now - 95_000 })), ['https://c.example/last.m3u8'])
  assert.deepEqual(urls(pick([list[1]], 0, {})), [], 'without a word from the video, the last view is over')
  // Only older media: offered, but only its length can say it is this one's.
  assert.equal(pick([m('https://c.example/a.m3u8', 90_000)], 0, { since: now }).several, true)
  // A file the browser plays from its cache; an address a page merely names.
  assert.deepEqual(urls(pick([], 0, { prefer: 'https://c.example/v.mp4', loaded: true })), ['https://c.example/v.mp4'])
  assert.deepEqual(urls(pick([], 0, { prefer: 'https://c.example/v.mp4' })), [])
  // Fetched by the page's service worker: its origin's only, and only by length.
  const tabless = [m('https://c.example/sw.m3u8', 500, { doc: 'https://site.example/watch' })]
  assert.deepEqual(pick([], 0, { tabless, store: '0', origin: 'https://site.example', timed: true }).several, true)
  assert.deepEqual(urls(pick([], 0, { tabless, origin: 'https://other.example', timed: true })), [])
  assert.deepEqual(urls(pick([], 0, { tabless, origin: 'https://site.example' })), [])
  // Never another container's (Firefox), nor one whose container is not known there.
  const inStore = (store, of) => urls(pick([], 0, { tabless: [{ ...tabless[0], store: of }], store, origin: 'https://site.example', timed: true })).length
  assert.deepEqual([inStore('firefox-container-1', 'firefox-container-1'), inStore('firefox-default', 'firefox-container-1'), inStore('firefox-default', undefined)], [1, 0, 0])
  // Asked for by another site's document that was in this frame before.
  const other = [m('https://c.example/old.m3u8', 500, { doc: 'https://before.example/' })]
  assert.deepEqual(urls(pick(other, 0, { origin: 'https://site.example' })), [])
  assert.equal(pick([], 0, { prefer: 'https://c.example/v.mp4', loaded: true }).unseen, true)
})

test('another site in the tab keeps nothing of the last, also without an answer to see', async () => {
  const env = await loaded(voltget())
  const at = (url) => env.chrome.tabs.onUpdated.listeners.forEach((f) => f(5, { url }))
  at(PAGE)
  env.chrome.webRequest.onHeadersReceived.listeners.forEach((f) => f({ ...sniffed('https://cdn.example.net/a/master.m3u8', 0), initiator: 'https://www.example-video.com' }))
  await until(async () => (await env.VG.store.media(5)).length === 1)
  at('https://elsewhere.example/')
  assert.ok(await until(async () => (await env.VG.store.mediaRaw(5)).length === 0))
})

test('a link that downloads leaves the page’s media, a new page does not', async () => {
  const env = await loaded(voltget())
  const fire = (d) => env.chrome.webRequest.onHeadersReceived.listeners.forEach((f) => f(d))
  const go = (headers, statusCode = 200) => fire({ tabId: 5, frameId: 0, url: 'https://www.example-video.com/x', type: 'main_frame', statusCode, responseHeaders: Object.entries(headers).map(([name, value]) => ({ name, value })) })
  fire(sniffed('https://cdn.example.net/a/master.m3u8', 0))
  await until(async () => (await env.VG.store.media(5)).length === 1)
  go({ 'Content-Type': 'text/html', 'Content-Disposition': 'attachment; filename=a.html' })
  go({ 'Content-Type': 'application/zip' })
  go({ Location: '/y' }, 302)
  await new Promise((r) => setTimeout(r, 20))
  assert.equal((await env.VG.store.media(5)).length, 1)
  go({ 'Content-Type': 'text/html; charset=utf-8' })
  assert.ok(await until(async () => (await env.VG.store.media(5)).length === 0))
})

test('manifests under other types, and ones only their address names, are recognised', async () => {
  const env = await loaded(voltget())
  const c = (url, mime, type = 'xmlhttprequest') => env.VG.media.classify(url, mime, type)
  assert.equal(c('https://c.example/live', 'application/mpegurl'), 'hls')
  assert.equal(c('https://c.example/v', 'video/vnd.mpeg.dash.mpd'), 'dash')
  assert.equal(c('https://c.example/a.ism/manifest(format=m3u8-cmaf)', 'text/plain'), 'hls')
  assert.equal(c('https://c.example/play?type=mpd', 'application/octet-stream'), 'dash')
  assert.equal(c('https://c.example/seg-1.ts?from=x.m3u8', 'application/octet-stream'), null)
  assert.equal(c('https://c.example/help?about=m3u8', 'text/html'), null)
  // A tab's page service worker: kept apart, and not while a private window is open.
  const sw = { tabId: -1, frameId: -1, url: 'https://c.example/m.m3u8', type: 'xmlhttprequest', initiator: 'https://site.example', statusCode: 200, responseHeaders: [{ name: 'Content-Type', value: 'application/vnd.apple.mpegurl' }] }
  env.chrome.windows = { getAll: async () => [{ incognito: true }] }
  await env.VG.media.record(sw)
  assert.equal((await env.VG.store.media(-1)).length, 0)
  env.chrome.windows = { getAll: async () => [{ incognito: false }] }
  await env.VG.media.record(sw)
  assert.equal((await env.VG.store.media(-1)).length, 1)
})
