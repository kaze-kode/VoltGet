// SPDX-License-Identifier: AGPL-3.0-only
// The background's message boundary and media detection, driven through the
// listeners it registers, with a fake browser (harness.js).
//
// Content scripts run in the web page's renderer and are treated as hostile:
// these tests pin down what one may and may not make the background do.
//
//   node --test extensions/tests/*.test.js
'use strict'
const test = require('node:test')
const assert = require('node:assert/strict')
const { loadBackground, loadLibs, answerWith, senders, pairFake, until, clone } = require('./harness')

const PAGE = 'https://videos.example.com/watch/1'

/** webRequest details for a response the page loaded. */
function response(url, { tabId = 5, frameId = 0, type = 'media', mime = 'video/mp4', length = 5_000_000, status = 200 } = {}) {
  return {
    tabId,
    frameId,
    url,
    type,
    statusCode: status,
    responseHeaders: [
      { name: 'Content-Type', value: mime },
      { name: 'Content-Length', value: String(length) }
    ]
  }
}

async function media(env, tabId = 5) {
  return clone(await env.VG.store.media(tabId))
}

test('a content script cannot use what only the popup may', async () => {
  const env = loadBackground()
  await pairFake(env)
  const page = senders.content(5, 0, PAGE)
  const before = clone(await env.VG.store.settings())
  for (const msg of [
    { type: 'status' },
    { type: 'settings_set', patch: { capture: false } },
    { type: 'site_set', host: 'videos.example.com', rule: false },
    { type: 'unpair' },
    { type: 'tab_media', tabId: 7 },
    { type: 'add', tabId: 5, items: [{ url: 'https://evil.example/x.exe', kind: 'file' }] },
    { type: 'pair_start' },
    { type: 'nonsense' },
    null,
    'status'
  ]) {
    assert.deepEqual(clone(await env.message(msg, page)), { ok: false }, JSON.stringify(msg))
  }
  assert.deepEqual(clone(await env.VG.store.settings()), before, 'settings unchanged')
  assert.ok(await env.VG.store.token(), 'still paired')
  assert.equal(env.host.posted.length, 0, 'nothing reached the native host')
})

test('another extension gets nothing, and an extension page in a tab is still an extension page', async () => {
  const env = loadBackground()
  assert.deepEqual(clone(await env.message({ type: 'settings_get' }, senders.otherExtension())), { ok: false })
  assert.deepEqual(clone(await env.message({ type: 'grabber_media' }, senders.otherExtension())), { ok: false })
  const r = await env.message({ type: 'settings_get' }, senders.optionsTab())
  assert.equal(r.ok, true)
  assert.equal(r.settings.capture, true)
  // A page whose URL merely mentions the extension is not the extension.
  const spoof = senders.content(5, 0, 'https://evil.example/chrome-extension://bfgekemdofecmkneooondlpeaonfockl/popup.html')
  assert.deepEqual(clone(await env.message({ type: 'settings_get' }, spoof)), { ok: false })
})

test('settings from the popup are checked and only known keys are stored', async () => {
  const env = loadBackground()
  const r = await env.message(
    { type: 'settings_set', patch: { capture: 'yes', minBytes: -5, grabber: false, admin: true, ignoreTypes: ['.EXE', 'bad type!', 'zip'], snoozeUntil: Date.now() + 365 * 86400000 } },
    senders.popup()
  )
  const s = clone(r.settings)
  assert.equal(s.capture, true, 'a string is not a boolean')
  assert.equal(s.minBytes, 0)
  assert.equal(s.grabber, false)
  assert.equal('admin' in s, false)
  assert.deepEqual(s.ignoreTypes, ['exe', 'zip'])
  assert.ok(s.snoozeUntil <= Date.now() + 24 * 3600 * 1000 + 1000, 'a snooze is at most a day')
})

test('media is recorded per frame, once per resource, without tiny probes or segments', async () => {
  const env = loadBackground()
  const { record } = env.VG.media
  await record(response('https://cdn.example.com/v/master.m3u8?Expires=1790000000&Signature=old&Key-Pair-Id=K', { type: 'xmlhttprequest', mime: 'application/vnd.apple.mpegurl', length: 900 }))
  await record(response('https://cdn.example.com/v/master.m3u8?Expires=1790000600&Signature=new&Key-Pair-Id=K', { type: 'xmlhttprequest', mime: 'application/vnd.apple.mpegurl', length: 900 }))
  // The same resource in another frame stays that frame's own entry.
  await record(response('https://cdn.example.com/v/master.m3u8?Expires=1790000600&Signature=frame3&Key-Pair-Id=K', { frameId: 3, type: 'xmlhttprequest', mime: 'application/vnd.apple.mpegurl', length: 900 }))
  await record(response('https://cdn.example.com/v/seg-00001.ts', { mime: 'video/mp2t' }))
  await record(response('https://cdn.example.com/probe.mp4', { length: 1000 }))
  await record(response('https://cdn.example.com/missing.mp4', { status: 404 }))
  await record(response('https://cdn.example.com/film.mp4'))
  await record(response('https://cdn.example.com/other-tab.mp4', { tabId: -1 }))

  const list = await media(env)
  const hls = list.filter((m) => m.kind === 'hls')
  assert.equal(hls.length, 2, JSON.stringify(list))
  const main = hls.find((m) => m.frameId === 0)
  assert.ok(main.url.includes('Signature=new'), 'the newest signature replaced the old one')
  assert.equal(main.renewed, 1)
  assert.equal(main.signed, true)
  assert.equal(main.expiresAt, 1790000600 * 1000)
  assert.ok(hls.find((m) => m.frameId === 3).url.includes('Signature=frame3'))
  assert.deepEqual(list.filter((m) => m.kind === 'video').map((m) => m.url), ['https://cdn.example.com/film.mp4'])
  assert.equal(list.find((m) => m.kind === 'video').signed, false)
})

test('the grabber can send only what its own frame loaded, and the URL sent is the one the browser loaded', async () => {
  const env = loadBackground({ respond: answerWith((e) => (e.body.type === 'add' ? { type: 'added', data: { results: [{ index: 0, download_id: 7, error: null }] } } : undefined)) })
  await pairFake(env)
  const { record } = env.VG.media
  await record(response('https://cdn.example.com/v/master.m3u8?Expires=1&Signature=old', { type: 'xmlhttprequest', mime: 'application/vnd.apple.mpegurl', length: 900 }))
  await record(response('https://cdn.example.com/v/master.m3u8?Expires=2&Signature=fresh', { type: 'xmlhttprequest', mime: 'application/vnd.apple.mpegurl', length: 900 }))
  await record(response('https://ads.example.net/ad.mp4', { frameId: 4 }))
  const top = senders.content(5, 0, PAGE)

  // Its frame's media list holds only its own frame's entries.
  const own = await env.message({ type: 'grabber_media' }, top)
  assert.deepEqual(own.items.map((m) => m.frameId), [0])

  for (const item of [
    { url: 'https://ads.example.net/ad.mp4', kind: 'file' }, // another frame's
    { url: 'https://evil.example/payload.exe', kind: 'file' }, // never loaded
    { url: 'https://videos.example.com/watch/2', kind: 'media_page' }, // not this page
    { url: 'javascript:alert(1)', kind: 'file' },
    { url: 'https://cdn.example.com/v/master.m3u8', kind: 'command' }
  ]) {
    const r = clone(await env.message({ type: 'grabber_add', item }, top))
    assert.equal(r.ok, false, JSON.stringify(item))
  }
  assert.equal(env.host.posted.length, 0, 'nothing refused reached the native host')

  // Asking with the stale signature sends the fresh one the player loaded.
  const r = await env.message({ type: 'grabber_add', item: { url: 'https://cdn.example.com/v/master.m3u8?Expires=1&Signature=old', kind: 'stream', quality: 'p720' } }, top)
  assert.equal(r.ok, true)
  const sent = env.host.posted.find((e) => e.body.type === 'add')
  assert.equal(sent.body.data.items[0].url, 'https://cdn.example.com/v/master.m3u8?Expires=2&Signature=fresh')
  assert.equal(sent.body.data.items[0].quality, 'p720')
  assert.equal(sent.body.data.items[0].referrer, PAGE)
  assert.equal(sent.auth.token.length, 64)
  // A quality the protocol does not know is dropped, not passed on.
  await env.message({ type: 'grabber_add', item: { url: 'https://cdn.example.com/v/master.m3u8?Expires=2&Signature=fresh', kind: 'stream', quality: 'p9000; rm -rf' } }, top)
  const last = env.host.posted.filter((e) => e.body.type === 'add').pop()
  assert.equal(last.body.data.items[0].quality, null)
})

test("a frame is not told of what another site's document in it loaded", async () => {
  const env = loadBackground({ respond: answerWith(() => undefined) })
  await pairFake(env)
  const url = 'https://cdn.bank.example/v/private.mp4'
  await env.VG.media.record({ ...response(url, { frameId: 3 }), documentUrl: 'https://bank.example/film', initiator: 'https://bank.example' })
  const kept = await media(env)
  assert.equal(kept.length, 1)
  const at = (address) => senders.content(5, 3, address)
  assert.equal((await env.message({ type: 'grabber_media' }, at('https://bank.example/film'))).items.length, 1, 'its own')
  assert.equal((await env.message({ type: 'grabber_media' }, at('https://evil.example/'))).items.length, 0, 'the next site in the frame')
  assert.equal((await env.message({ type: 'grabber_media' }, at('about:blank'))).items.length, 0, 'a frame with no site')
  const r = await env.message({ type: 'grabber_add', item: { url, kind: 'file' } }, at('https://evil.example/'))
  assert.equal(r.reason, 'not_detected')
  assert.equal(env.host.posted.filter((e) => e.body.type === 'add').length, 0)
})

test('an unpaired or private-disabled extension sends nothing for the grabber', async () => {
  const env = loadBackground()
  const { record } = env.VG.media
  await record(response('https://cdn.example.com/film.mp4'))
  const top = senders.content(5, 0, PAGE)
  const r = clone(await env.message({ type: 'grabber_add', item: { url: 'https://cdn.example.com/film.mp4', kind: 'file' } }, top))
  assert.deepEqual(r, { ok: false, reason: 'unpaired' })
  await pairFake(env)
  const priv = senders.content(5, 0, PAGE, true)
  const p = clone(await env.message({ type: 'grabber_add', item: { url: 'https://cdn.example.com/film.mp4', kind: 'file' } }, priv))
  assert.deepEqual(p, { ok: false, reason: 'private_disabled' })
  assert.equal(env.host.posted.length, 0)
  // The grabber is off while unpaired, whatever the setting says.
  const env2 = loadBackground()
  assert.deepEqual(clone(await env2.message({ type: 'grabber_settings' }, top)), { ok: true, grabber: false })
})

test('an Alt+click is honoured only for an http(s) link', async () => {
  const env = loadBackground()
  await pairFake(env)
  const top = senders.content(5, 0, PAGE)
  for (const url of ['javascript:alert(1)', 'file:///C:/Windows/win.ini', 'data:text/html,x', 42, null]) {
    assert.deepEqual(clone(await env.message({ type: 'modifier_click', url }, top)), { ok: false }, String(url))
  }
  // Bypass: the browser downloads it, marked so capture leaves it alone.
  const r = await env.message({ type: 'modifier_click', url: 'https://files.example.com/a.zip', bypass: true }, top)
  assert.equal(r.ok, true)
  assert.deepEqual(env.calls.download.map((d) => d.url), ['https://files.example.com/a.zip'])
  assert.ok(await env.VG.store.takeOwn(['https://files.example.com/a.zip']))
})

test('SEC-11: an Alt+click works only while the shortcut is on, and a link to another site is reviewed first', async () => {
  const env = loadBackground({ respond: answerWith((e) => (e.body.type === 'add' ? { type: 'added', data: { results: [{ index: 0, download_id: 4, error: null }] } } : undefined)) })
  await pairFake(env)
  await env.chrome.storage.session.set({ appFeatures: ['review'] })
  const top = senders.content(5, 0, PAGE)
  const adds = () => env.host.posted.filter((m) => m.body && m.body.type === 'add').map((m) => m.body.data)
  // Same site: in at once, as the shortcut always has.
  assert.equal((await env.message({ type: 'modifier_click', url: 'https://cdn.videos.example.com/a.zip' }, top)).ok, true)
  await until(() => adds().length === 1)
  assert.equal(adds()[0].review, undefined)
  // Another site: to the Add Download window first.
  assert.equal((await env.message({ type: 'modifier_click', url: 'https://bank.example.net/statement.pdf' }, top)).ok, true)
  await until(() => adds().length === 2)
  assert.equal(adds()[1].review, true)
  assert.equal(adds()[1].items[0].url, 'https://bank.example.net/statement.pdf')
  // Turned off: a page cannot use it anyway.
  await env.message({ type: 'settings_set', patch: { modifierClicks: false } }, senders.popup())
  assert.deepEqual(clone(await env.message({ type: 'modifier_click', url: 'https://cdn.videos.example.com/b.zip' }, top)), { ok: false })
  await new Promise((r) => setTimeout(r, 30))
  assert.equal(adds().length, 2)
})

test('a fresh profile asks no one anything at start-up', async () => {
  const env = loadBackground()
  await until(() => true, 50)
  assert.equal(env.host.connects, 0, 'the native host is not started until something needs it')
})

// Round 97 (B11): a partial refusal is not a full send. The popup is told
// which addresses VoltGet took and stays open for the rest.
test('Send all that VoltGet partly refused tells the popup which ones it took', async () => {
  const env = loadBackground({
    tabs: { 5: { id: 5, url: PAGE, incognito: false } },
    respond: answerWith((e) => (e.body.type === 'add' ? { type: 'added', data: { results: e.body.data.items.map((_, index) => ({ index, download_id: index === 0 ? 1 : null, error: index === 0 ? null : 'blocked address' })) } } : undefined))
  })
  await pairFake(env)
  const items = ['a', 'b', 'c'].map((n) => ({ url: `https://files.example.com/${n}.pdf`, kind: 'file', quality: null }))
  const r = clone(await env.message({ type: 'add', tabId: 5, items }, senders.popup()))
  assert.deepEqual(r.taken, ['https://files.example.com/a.pdf'])
  const panel = loadLibs(['lib/compat.js', 'lib/sources.js', 'lib/panel.js']).VG.panel
  const after = panel.afterSendAll(items, r)
  assert.equal(after.close, false, 'the popup closed as if all three were sent')
  assert.equal(after.isTaken(items[0].url), true)
  assert.equal(after.isTaken(items[1].url), false)
  // All taken: it closes.
  assert.equal(panel.afterSendAll(items, { ok: true, taken: items.map((i) => i.url) }).close, true)
  assert.equal(panel.afterSendAll(items, { ok: false }).close, false)
})

test("the panel's choices reach VoltGet as the protocol's own quality, and nothing else is added", async () => {
  const env = loadBackground({
    tabs: { 5: { id: 5, url: PAGE, incognito: false } },
    respond: answerWith((e) => (e.body.type === 'add' ? { type: 'added', data: { results: e.body.data.items.map((_, index) => ({ index, download_id: index + 1, error: null })) } } : undefined))
  })
  await pairFake(env)
  // What the popup sends for Choose quality (p720), Audio only and a file,
  // the way lib/panel.js builds them.
  const items = [
    { url: 'https://cdn.example.com/v/master.m3u8?Signature=s', kind: 'stream', quality: 'p720' },
    { url: 'https://cdn.example.com/v/master.m3u8?Signature=s', kind: 'stream', quality: 'audio' },
    { url: 'https://files.example.com/a.pdf', kind: 'file', quality: null }
  ]
  const r = await env.message({ type: 'add', tabId: 5, items }, senders.popup())
  assert.equal(r.ok, true)
  const sent = env.host.posted.find((e) => e.body.type === 'add').body.data.items
  assert.deepEqual(sent.map((it) => [it.url, it.kind, it.quality]), items.map((it) => [it.url, it.kind, it.quality]))
  for (const it of sent) {
    assert.deepEqual(Object.keys(it).filter((k) => !['url', 'kind', 'quality', 'referrer', 'cookies', 'user_agent'].includes(k)), [], 'no new protocol field')
  }
})

// Audit run 3 (RC2 c374b0d0), lead
// extensions-browser/popup-add:cookie-initiator-is-tab-top-url-not-supplying-document.
// tab_media offers every frame's detections, and add takes the tab's top URL
// as the cookie initiator and referrer, so an ad frame's request to the
// signed-in site goes out with that site's Strict cookies. Written to fail on
// RC2 and pass once the popup path keeps the grabber's frame rule.
test("an address a cross-site frame loaded never gets the top site's Strict cookies through the popup", async () => {
  const BANK = 'https://bank.example/home'
  const env = loadBackground({
    tabs: { 5: { id: 5, url: BANK, incognito: false } },
    cookies: [
      { name: 'session', value: 'STRICTVALUE', domain: 'bank.example', path: '/', secure: true, hostOnly: true, sameSite: 'strict' },
      { name: 'pref', value: 'LAXVALUE', domain: 'bank.example', path: '/', secure: true, hostOnly: true, sameSite: 'lax' }
    ],
    respond: answerWith((e) => (e.body.type === 'add' ? { type: 'added', data: { results: e.body.data.items.map((_, index) => ({ index, download_id: index + 1, error: null })) } } : undefined))
  })
  await pairFake(env)
  // An ad frame (frame 4, another site) points a media element at the bank;
  // the browser loaded it without the bank's Strict cookie and got a
  // redirect, or a media answer.
  const cases = [
    ['https://bank.example/account/export', { frameId: 4, status: 302, length: 0 }],
    ['https://bank.example/account/statement.mp4', { frameId: 4 }]
  ]
  for (const [target, details] of cases) {
    await env.VG.media.record({ ...response(target, details), initiator: 'https://ads.example' })
    const offered = await env.message({ type: 'tab_media', tabId: 5 }, senders.popup())
    if (!clone(offered.items || []).some((m) => m.url === target)) continue // not offered to the popup: safe
    const before = env.host.posted.length
    const r = await env.message({ type: 'add', tabId: 5, items: [{ url: target, kind: 'file' }] }, senders.popup())
    assert.equal(r.ok, true)
    const sent = JSON.stringify(env.host.posted.slice(before).find((e) => e.body.type === 'add').body.data.items[0])
    assert.ok(sent.includes('LAXVALUE'), 'precondition: the bank cookies reach the fake host: ' + sent)
    assert.ok(!sent.includes('STRICTVALUE'), "the ad frame's address went out with the bank's Strict cookie: " + sent)
    assert.ok(!sent.includes('bank.example/home'), "the ad frame's address went out with the top page as referrer: " + sent)
  }
})

// Audit run 3 control for the test above: media the top page itself loaded
// keeps its own site's cookies, Strict ones too, and the page as referrer.
test("media the top page loaded from its own site keeps that site's cookies through the popup", async () => {
  const BANK = 'https://bank.example/home'
  const env = loadBackground({
    tabs: { 5: { id: 5, url: BANK, incognito: false } },
    cookies: [{ name: 'session', value: 'STRICTVALUE', domain: 'bank.example', path: '/', secure: true, hostOnly: true, sameSite: 'strict' }],
    respond: answerWith((e) => (e.body.type === 'add' ? { type: 'added', data: { results: e.body.data.items.map((_, index) => ({ index, download_id: index + 1, error: null })) } } : undefined))
  })
  await pairFake(env)
  const target = 'https://bank.example/media/welcome.mp4'
  await env.VG.media.record({ ...response(target, { frameId: 0 }), initiator: 'https://bank.example' })
  const r = await env.message({ type: 'add', tabId: 5, items: [{ url: target, kind: 'file' }] }, senders.popup())
  assert.equal(r.ok, true)
  const sent = JSON.stringify(env.host.posted.find((e) => e.body.type === 'add').body.data.items[0])
  assert.ok(sent.includes('STRICTVALUE'), sent)
  assert.ok(sent.includes(BANK), sent)
})

// ── audit run 5 ────────────────────────────────────────────────────────────

const BANK_COOKIES = [
  { name: 'session', value: 'STRICTVALUE', domain: 'bank.example', path: '/', secure: true, hostOnly: true, sameSite: 'strict' },
  { name: 'pref', value: 'LAXVALUE', domain: 'bank.example', path: '/', secure: true, hostOnly: true, sameSite: 'lax' }
]
const ADDED_ALL = answerWith((e) => (e.body.type === 'add' ? { type: 'added', data: { results: e.body.data.items.map((_, index) => ({ index, download_id: index + 1, error: null })) } } : undefined))

// Audit run 5: the run-3 rule above held only while the popup's address was
// the very one stored. A frame that reloads its media under a fresh
// signature replaces the stored address, the popup's (older) one then
// matched nothing, and the add fell back to the top page: the bank's Strict
// cookies and the bank page as referrer for the ad frame's address.
test("a cross-site frame's re-signed address still never gets the top site's Strict cookies through the popup", async () => {
  const BANK = 'https://bank.example/home'
  const env = loadBackground({ tabs: { 5: { id: 5, url: BANK, incognito: false } }, cookies: BANK_COOKIES, respond: ADDED_ALL })
  await pairFake(env)
  const first = 'https://bank.example/account/statement.mp4?token=A'
  await env.VG.media.record({ ...response(first, { frameId: 4 }), initiator: 'https://ads.example' })
  const offered = clone((await env.message({ type: 'tab_media', tabId: 5 }, senders.popup())).items)
  assert.ok(offered.some((m) => m.url === first), 'precondition: the popup lists it')
  await env.VG.media.record({ ...response('https://bank.example/account/statement.mp4?token=B', { frameId: 4 }), initiator: 'https://ads.example' })
  const r = await env.message({ type: 'add', tabId: 5, items: [{ url: first, kind: 'file' }] }, senders.popup())
  assert.equal(r.ok, true)
  const sent = JSON.stringify(env.host.posted.find((e) => e.body.type === 'add').body.data.items[0])
  assert.ok(sent.includes('LAXVALUE'), 'precondition: the bank cookies reach the fake host: ' + sent)
  assert.ok(!sent.includes('STRICTVALUE'), "the frame's re-signed address went out with the bank's Strict cookie: " + sent)
  assert.ok(!sent.includes('bank.example/home'), 'the top page went as its referrer: ' + sent)
  assert.ok(sent.includes('"referrer":"https://ads.example"'), 'still the address of the frame itself, matched by resource: ' + sent)
})

// Audit run 5: a frame's own document is its referrer, but SameSite is
// judged against the top-level site. A page that embeds a frame of the bank
// gets the bank's Strict cookies with none of the bank's requests in the
// browser; through the popup or the frame's grabber VoltGet sent them.
test("a frame embedded by another site never gets its own site's Strict cookies, from the popup or its grabber", async () => {
  const TOP = 'https://evil.example/page'
  const FRAME = 'https://bank.example/embed/statement'
  const target = 'https://bank.example/account/statement.mp4'
  for (const via of ['popup', 'grabber']) {
    const env = loadBackground({ tabs: { 5: { id: 5, url: TOP, incognito: false } }, cookies: BANK_COOKIES, respond: ADDED_ALL })
    await pairFake(env)
    await env.VG.media.record({ ...response(target, { frameId: 4 }), documentUrl: FRAME, initiator: 'https://bank.example' })
    const r =
      via === 'popup'
        ? await env.message({ type: 'add', tabId: 5, items: [{ url: target, kind: 'file' }] }, senders.popup())
        : await env.message({ type: 'grabber_add', item: { url: target, kind: 'file' } }, { ...senders.content(5, 4, FRAME), tab: { id: 5, url: TOP, incognito: false } })
    assert.equal(r.ok, true, via)
    const sent = JSON.stringify(env.host.posted.find((e) => e.body.type === 'add').body.data.items[0])
    assert.ok(sent.includes('LAXVALUE'), via + ': precondition: ' + sent)
    assert.ok(!sent.includes('STRICTVALUE'), via + ": a frame another site embedded sent its site's Strict cookie: " + sent)
    assert.ok(sent.includes('bank.example/embed'), via + ': the frame is still the referrer: ' + sent)
  }
  // The same frame in a page of its own site keeps them.
  const OWN = 'https://www.bank.example/home'
  const env = loadBackground({ tabs: { 5: { id: 5, url: OWN, incognito: false } }, cookies: BANK_COOKIES, respond: ADDED_ALL })
  await pairFake(env)
  await env.VG.media.record({ ...response(target, { frameId: 4 }), documentUrl: FRAME, initiator: 'https://bank.example' })
  await env.message({ type: 'grabber_add', item: { url: target, kind: 'file' } }, { ...senders.content(5, 4, FRAME), tab: { id: 5, url: OWN, incognito: false } })
  assert.ok(JSON.stringify(env.host.posted.find((e) => e.body.type === 'add').body.data.items[0]).includes('STRICTVALUE'))
})

// Audit run 5: "sent a moment ago" (round 93) matched by resource identity,
// which drops `token`, `auth`, `hash`, `md5`, `sign` and the like. On a file
// host those name the file: `get.php?token=AAA` and `get.php?token=BBB` are
// two files. A browser download of the second within a minute of sending
// the first was cancelled and erased: fetched by neither.
test('a browser download of another file under the same path is never cancelled as one sent a moment ago', async () => {
  const env = loadBackground({ respond: ADDED_ALL })
  await pairFake(env)
  await env.VG.store.markSent('https://files.example/get.php?token=AAA')
  const other = { id: 7, url: 'https://files.example/get.php?token=BBB', state: 'in_progress', filename: '', mime: 'application/zip', totalBytes: 0 }
  assert.equal(await env.VG.handoff.duplicate(other), false, 'another file is not the one sent')
  assert.deepEqual([env.calls.cancel, env.calls.erase], [[], []])
  // A cloud signature still names the same file under a fresh signature.
  await env.VG.store.markSent('https://cdn.example/f/big.zip?X-Amz-Expires=60&X-Amz-Signature=one')
  assert.equal(await env.VG.handoff.duplicate({ ...other, id: 8, url: 'https://cdn.example/f/big.zip?X-Amz-Expires=60&X-Amz-Signature=two' }), true)
})

// Audit run 5: an add VoltGet answered for only some items marked all of
// them as sent, so the browser's own download of a refused one was erased.
test('only what VoltGet took is marked as sent', async () => {
  const BANK = 'https://bank.example/home'
  const env = loadBackground({
    tabs: { 5: { id: 5, url: BANK, incognito: false } },
    respond: answerWith((e) => (e.body.type === 'add' ? { type: 'added', data: { results: [{ index: 0, download_id: null, error: 'refused' }, { index: 1, download_id: 2, error: null }] } } : undefined))
  })
  await pairFake(env)
  const a = 'https://bank.example/media/a.mp4'
  const b = 'https://bank.example/media/b.mp4'
  await env.VG.media.record(response(a))
  await env.VG.media.record(response(b))
  const r = await env.message({ type: 'add', tabId: 5, items: [{ url: a, kind: 'file' }, { url: b, kind: 'file' }] }, senders.popup())
  assert.equal(r.ok, true)
  assert.equal(await env.VG.store.takeSent([a]), false, 'refused: the browser keeps its own')
  assert.equal(await env.VG.store.takeSent([b]), true)
})

test('what was sent a moment ago is at most 100 entries', async () => {
  const env = loadBackground()
  for (const n of [60, 100, 150]) {
    await env.VG.store.markSent(Array.from({ length: n }, (_, i) => `https://files.example/${n}/${i}.bin`))
    const { sent } = await env.chrome.storage.session.get('sent')
    assert.ok(sent.length <= 100, `${sent.length} entries after ${n} more`)
  }
})

// Audit run 5: an address the popup listed that is no longer in the tab's
// list (a frame loaded enough media to push it out) was taken for the top
// page's own: the bank's Strict cookies and the bank page as referrer.
// Not known any more: neither.
test("an address no longer in the tab's list is sent with neither the top page's Strict cookies nor its address", async () => {
  const BANK = 'https://bank.example/home'
  const env = loadBackground({ tabs: { 5: { id: 5, url: BANK, incognito: false } }, cookies: BANK_COOKIES, respond: ADDED_ALL })
  await pairFake(env)
  const target = 'https://bank.example/account/statement.mp4'
  await env.VG.media.record({ ...response(target, { frameId: 4 }), initiator: 'https://ads.example' })
  assert.ok(clone((await env.message({ type: 'tab_media', tabId: 5 }, senders.popup())).items).some((m) => m.url === target), 'precondition: listed')
  for (let i = 0; i < 40; i++) await env.VG.media.record({ ...response(`https://ads.example/v/${i}/clip.mp4`, { frameId: 4 }), initiator: 'https://ads.example' })
  assert.ok(!clone((await env.message({ type: 'tab_media', tabId: 5 }, senders.popup())).items).some((m) => m.url === target), 'precondition: pushed out')
  const r = await env.message({ type: 'add', tabId: 5, items: [{ url: target, kind: 'file' }] }, senders.popup())
  assert.equal(r.ok, true)
  const sent = JSON.stringify(env.host.posted.find((e) => e.body.type === 'add').body.data.items[0])
  assert.ok(sent.includes('LAXVALUE'), 'precondition: ' + sent)
  assert.ok(!sent.includes('STRICTVALUE'), 'an address no longer known went out with the Strict cookie: ' + sent)
  assert.ok(!sent.includes('bank.example/home'), 'and the top page as referrer: ' + sent)
})
