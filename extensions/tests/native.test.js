// SPDX-License-Identifier: AGPL-3.0-only
// The extension's Native Messaging client (lib/native.js) against the wire
// contract the Rust side tests too
// (crates/voltget-browser/tests/fixtures/protocol-v1-wire.json), and the
// durable handoff (lib/handoff.js) through the outcomes VoltGet can give.
//
//   node --test extensions/tests/*.test.js
'use strict'
const test = require('node:test')
const assert = require('node:assert/strict')
const fs = require('node:fs')
const path = require('node:path')
const { loadBackground, loadLibs, answerWith, pairFake, until, clone, TOKEN } = require('./harness')

const WIRE = JSON.parse(fs.readFileSync(path.join(__dirname, '../../crates/voltget-browser/tests/fixtures/protocol-v1-wire.json'), 'utf8'))
/** The protocol's request id rule (validate::request_id). */
const REQUEST_ID = /^[A-Za-z0-9_-]{1,64}$/

test('every response in the wire contract reaches the request that asked', async () => {
  for (const [name, envelope] of Object.entries(WIRE.responses)) {
    if (envelope.body.type === 'media_progress') continue // never a last answer: the next test
    const env = loadBackground({ respond: (e, port) => port.reply(Object.assign(clone(envelope), { id: e.id })) })
    const body = clone(await env.VG.native.request({ type: 'status' }, { timeoutMs: 2000 }))
    assert.deepEqual(body, envelope.body, name)
  }
})

test('an early answer is handed on, and the request goes on to its last one', async () => {
  const { media_progress: early, media_analysis: last } = WIRE.responses
  const env = loadBackground({ respond: (e, port) => { for (const r of [early, last]) port.reply(Object.assign(clone(r), { id: e.id })) } })
  const seen = []
  const body = clone(await env.VG.native.request({ type: 'status' }, { timeoutMs: 2000, onProgress: (b) => seen.push(clone(b)) }))
  assert.deepEqual(seen, [early.body])
  assert.deepEqual(body, last.body)
})

test('requests are well-formed protocol v1 envelopes', async () => {
  const env = loadBackground({ respond: answerWith({ type: 'unauthorized' }) })
  await env.VG.native.request({ type: 'status' }, { timeoutMs: 2000 })
  await pairFake(env)
  await env.VG.native.request({ type: 'status' }, { launch: true, timeoutMs: 2000 })
  await env.VG.native.request({ type: 'pair_poll', data: {} }, { auth: false, timeoutMs: 2000 })
  const [anon, authed, bootstrap] = env.host.posted
  for (const e of env.host.posted) {
    assert.equal(e.v, 1)
    assert.match(e.id, REQUEST_ID)
  }
  assert.equal(new Set(env.host.posted.map((e) => e.id)).size, 3, 'ids are unique')
  assert.equal('auth' in anon, false, 'no token, no auth')
  assert.equal('launch' in anon, false, 'launch only when asked')
  assert.deepEqual(authed.auth, { install_id: '123e4567-e89b-42d3-a456-426614174000', token: TOKEN })
  assert.equal(authed.launch, true)
  assert.equal('auth' in bootstrap, false, 'pairing requests never carry a token')
  assert.equal(env.host.connects, 1, 'one port for every request')
})

test('answers that are not for an outstanding request are ignored', async () => {
  const env = loadBackground({
    respond: (e, port) => {
      port.reply({ v: 2, id: e.id, body: { type: 'status', data: {} } }) // another version
      port.reply({ v: 1, id: 'someone-else', body: { type: 'paired', data: { token: 'f'.repeat(64) } } })
      port.reply({ v: 1, id: e.id }) // no body
      port.reply({ v: 1, id: e.id, body: { type: 7 } })
      port.reply(null)
      port.reply({ v: 1, id: e.id, body: { type: 'unauthorized' } })
      port.reply({ v: 1, id: e.id, body: { type: 'status', data: {} } }) // a second answer
    }
  })
  const body = clone(await env.VG.native.request({ type: 'status' }, { timeoutMs: 2000 }))
  assert.deepEqual(body, { type: 'unauthorized' })
  assert.equal(await env.VG.store.token(), null, 'a stray "paired" never stores a token')
})

test('a request times out, and an answer after that changes nothing', async () => {
  let late = null
  const env = loadBackground({ respond: (e, port) => (late = () => port.reply({ v: 1, id: e.id, body: { type: 'unauthorized' } })) })
  await assert.rejects(env.VG.native.request({ type: 'status' }, { timeoutMs: 50 }), /timeout/)
  late()
  assert.equal(env.VG.native.state, 'unknown')
})

test('a missing host is told apart from a stopped VoltGet', async () => {
  const missing = loadBackground({ respond: (e, port) => port.drop('Specified native messaging host not found.') })
  await assert.rejects(missing.VG.native.request({ type: 'status' }, { timeoutMs: 2000 }), /disconnected/)
  assert.equal(missing.VG.native.state, 'host_missing')
  const hello = clone(await missing.VG.native.hello())
  assert.equal(hello.reachable, false)
  assert.equal(hello.reason, 'host_missing')

  const stopped = loadBackground({ respond: answerWith({ type: 'app_unavailable' }) })
  const body = clone(await stopped.VG.native.request({ type: 'status' }, { timeoutMs: 2000 }))
  assert.deepEqual(body, { type: 'app_unavailable' })
  assert.equal(stopped.VG.native.state, 'app_unavailable')
})

test('hello keeps only well-formed features and forgets a token VoltGet no longer knows', async () => {
  const env = loadBackground({
    respond: answerWith({ type: 'hello_ok', data: { app_name: 'VoltGet', app_version: '3.0.0', protocol: 1, paired: false, features: ['user_agent', 7, { x: 1 }, ...Array(40).fill('f')] } })
  })
  await pairFake(env)
  const r = clone(await env.VG.native.hello())
  assert.deepEqual(r, { reachable: true, paired: false, appVersion: '3.0.0' })
  assert.equal(await env.VG.store.token(), null, 'an unpaired answer clears the stored token')
  const { appFeatures } = await env.chrome.storage.session.get('appFeatures')
  assert.equal(appFeatures.length, 32)
  assert.ok(appFeatures.every((f) => typeof f === 'string'))
  assert.equal(await env.VG.native.supports('user_agent'), true)
})

test('only a well-formed token from a pairing answer is stored', async () => {
  for (const [token, stored] of [['c'.repeat(64), true], ['C'.repeat(64), false], ['c'.repeat(63), false], [null, false]]) {
    const env = loadBackground({ respond: answerWith({ type: 'paired', data: { token } }) })
    await env.VG.native.pairPoll('0123456789abcdef0123456789abcdef')
    assert.equal(!!(await env.VG.store.token()), stored, String(token))
  }
})

// ── durable handoff ──────────────────────────────────────────────────────

function download(over = {}) {
  return Object.assign(
    { id: 11, url: 'https://files.example.com/big.iso', finalUrl: 'https://files.example.com/big.iso', referrer: 'https://files.example.com/', filename: 'C:\\Users\\u\\Downloads\\big.iso', mime: 'application/octet-stream', totalBytes: 5e9, state: 'in_progress', paused: false, incognito: false },
    over
  )
}

async function handoffWith(respond, item = download()) {
  const env = loadBackground({ respond, downloads: [item] })
  await pairFake(env)
  await env.VG.handoff.onCreated(clone(item))
  return env
}

const pending = async (env) => Object.keys(await env.VG.store.pending())

test('an accepted handoff pauses, then cancels and erases the browser download, and leaves no record', async () => {
  const env = await handoffWith(answerWith((e) => (e.body.type === 'handoff' ? { type: 'handoff_accepted', data: { handoff_id: e.body.data.handoff_id, download_id: 3, duplicate: false } } : undefined)))
  assert.deepEqual(env.calls.pause, [11])
  assert.deepEqual(env.calls.cancel, [11])
  assert.deepEqual(env.calls.erase, [11])
  assert.deepEqual(await pending(env), [])
  const sent = env.host.posted.find((e) => e.body.type === 'handoff')
  assert.match(sent.body.data.handoff_id, /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/)
  assert.equal(sent.body.data.file_name, 'big.iso', 'a name, never a path')
  assert.equal(sent.launch, true)
})

test('a rejected handoff gives the download back to the browser', async () => {
  const env = await handoffWith(answerWith({ type: 'handoff_rejected', data: { handoff_id: 'x', reason: 'blocked_address', message: 'no' } }))
  assert.deepEqual(env.calls.resume, [11])
  assert.deepEqual(env.calls.cancel, [])
  assert.deepEqual(await pending(env), [])
})

test('an unauthorized answer unpairs and gives the download back', async () => {
  const env = await handoffWith(answerWith({ type: 'unauthorized' }))
  assert.deepEqual(env.calls.resume, [11])
  assert.equal(await env.VG.store.token(), null)
})

test('no answer at all: the same handoff id is resent, then the browser carries on and the record stays', async () => {
  const env = await handoffWith((e, port) => port.drop('Native host has exited.'))
  const sends = env.host.posted.filter((e) => e.body.type === 'handoff')
  assert.equal(sends.length, 3, 'three attempts')
  assert.equal(new Set(sends.map((e) => e.body.data.handoff_id)).size, 1, 'all with one handoff id, so a resend is safe')
  assert.deepEqual(env.calls.resume, [11])
  assert.deepEqual(env.calls.cancel, [], 'never cancelled without an answer')
  const records = await env.VG.store.pending()
  const [record] = Object.values(clone(records))
  assert.equal(record.stage, 'uncertain')
  assert.equal(JSON.stringify(record).includes('cookie'), false, 'no cookies in a stored record')
})

test('an uncertain handoff that VoltGet did take is released on the next start', async () => {
  const env = loadBackground({
    downloads: [download({ state: 'in_progress' })],
    respond: answerWith((e) =>
      e.body.type === 'handoff_status'
        ? { type: 'handoff_state', data: { handoff_id: e.body.data.handoff_id, download_id: 9 } }
        : e.body.type === 'handoff_release'
          ? { type: 'handoff_released', data: { handoff_id: e.body.data.handoff_id, released: true } }
          : undefined
    )
  })
  // Let the reconcile every start runs (over empty storage) finish first.
  await new Promise((r) => setTimeout(r, 20))
  await pairFake(env)
  await env.VG.store.putPending({ handoffId: '2b2b2b2b-2b2b-4b2b-8b2b-2b2b2b2b2b2b', downloadId: 11, stage: 'uncertain', createdAt: Date.now(), private: false, pausedByUs: true })
  await env.VG.handoff.reconcile()
  assert.deepEqual(
    env.host.posted.map((e) => e.body.type),
    ['handoff_status', 'handoff_release']
  )
  assert.deepEqual(await pending(env), [])
  assert.deepEqual(env.calls.cancel, [], 'the browser keeps its copy')
})

// Round 97 (B2): when the browser's copy of an uncertain handoff stopped
// (cancelled, or refused by a one-connection host), VoltGet's is kept.
test('an uncertain handoff whose browser copy stopped keeps the copy VoltGet took', async () => {
  const env = loadBackground({
    downloads: [download({ state: 'interrupted', paused: false, canResume: false })],
    respond: answerWith((e) =>
      e.body.type === 'handoff_status'
        ? { type: 'handoff_state', data: { handoff_id: e.body.data.handoff_id, download_id: 9 } }
        : e.body.type === 'handoff_release'
          ? { type: 'handoff_released', data: { handoff_id: e.body.data.handoff_id, released: true } }
          : undefined
    )
  })
  await new Promise((r) => setTimeout(r, 20))
  await pairFake(env)
  await env.VG.store.putPending({ handoffId: '3c3c3c3c-3c3c-4c3c-8c3c-3c3c3c3c3c3c', downloadId: 11, stage: 'uncertain', createdAt: Date.now(), private: false, pausedByUs: true })
  await env.VG.handoff.reconcile()
  assert.deepEqual(env.host.posted.map((e) => e.body.type), ['handoff_status'], 'released: both copies lost')
  assert.deepEqual(await pending(env), [])
})

// Round 97 (B4): a small file the browser finished before the handoff went
// out is left to the browser; nothing is sent.
test('a download the browser already finished is not handed over', async () => {
  const item = download()
  const env = loadBackground({
    respond: answerWith((e) => (e.body.type === 'handoff' ? { type: 'handoff_accepted', data: { handoff_id: e.body.data.handoff_id, download_id: 3, duplicate: false } } : e.body.type === 'handoff_release' ? { type: 'handoff_released', data: { handoff_id: e.body.data.handoff_id, released: true } } : undefined)),
    downloads: [Object.assign({}, item, { state: 'complete' })]
  })
  await pairFake(env)
  await env.chrome.storage.session.set({ appFeatures: ['observed', 'user_agent'] })
  await env.VG.handoff.onCreated(clone(item))
  await new Promise((r) => setTimeout(r, 50))
  assert.deepEqual(env.host.posted.map((e) => e.body.type).filter((t) => t.startsWith('handoff')), [])
  assert.deepEqual(await pending(env), [])
})

// Round 97 (B9): one cookie VoltGet cannot send as a header (a PHP array
// name) or a jar over 16 KiB is left out, not the cause of a refused handoff.
test('cookies VoltGet would refuse are left out, the rest still go', async () => {
  const host = 'shop.example.com'
  const big = Array.from({ length: 6 }, (_, i) => ({ name: 'big' + i, value: 'v'.repeat(4000), domain: host, storeId: '0' }))
  const env = loadLibs(['lib/compat.js'], {
    cookies: [
      { name: 'session', value: 'S1', domain: host, storeId: '0' },
      { name: 'cart[id]', value: '1', domain: host, storeId: '0' },
      { name: 'semi', value: 'a;b', domain: host, storeId: '0' },
      ...big
    ]
  })
  const got = clone(await env.VG.cookiesFor(`https://${host}/f.zip`, '0', `https://${host}/`, false))
  const names = got.map((c) => c.name)
  assert.ok(names.includes('session'))
  assert.ok(!names.includes('cart[id]') && !names.includes('semi'), names.join(','))
  assert.ok(got.reduce((n, c) => n + c.name.length + c.value.length + 2, 0) <= 16 * 1024, 'over the header limit')
})

test('a download the extension started itself is never captured', async () => {
  const env = loadBackground({ respond: answerWith({ type: 'unauthorized' }) })
  await pairFake(env)
  assert.equal(await env.VG.handoff.wanted(download({ byExtensionId: env.chrome.runtime.id })), false)
  await env.VG.store.markOwn('https://files.example.com/big.iso')
  assert.equal(await env.VG.handoff.wanted(download()), false)
  assert.equal(await env.VG.handoff.wanted(download()), true, 'the mark is used once')
  assert.equal(await env.VG.handoff.wanted(download({ url: 'blob:https://x/1', finalUrl: 'blob:https://x/1' })), false)
  assert.equal(await until(() => env.host.posted.length === 0, 10), true)
})
