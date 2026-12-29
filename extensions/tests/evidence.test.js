// SPDX-License-Identifier: AGPL-3.0-only
// Browser evidence on the extension side (MP3 G1 / resolver request R1):
// which address a handoff carries, what goes in `observed`, and that a
// download a form POSTed is never handed over.
//
//   node --test extensions/tests/*.test.js
'use strict'
const test = require('node:test')
const assert = require('node:assert/strict')
const { loadBackground, answerWith, pairFake, clone } = require('./harness')

const ASKED = 'https://files.example.com/get/report?id=7'
const SIGNED = 'https://cdn.example.net/f/report.pdf?Expires=1790000000&Signature=SIGSECRET&Key-Pair-Id=K'

function item(over = {}) {
  return Object.assign(
    { id: 21, url: ASKED, finalUrl: SIGNED, referrer: 'https://files.example.com/', filename: 'C:\\d\\report.pdf', mime: 'application/pdf', totalBytes: 2048, state: 'in_progress', paused: false, incognito: false },
    over
  )
}

const COOKIES = [
  { name: 'site', value: 'S1', domain: 'files.example.com', storeId: '0' },
  { name: 'cdn', value: 'C1', domain: 'cdn.example.net', storeId: '0' }
]

/**
 * Hand `it` over to a VoltGet offering `features`; returns the env, the
 * handoff body sent, and what storage.local held when it was sent.
 */
async function handOff(it, features, before = async () => {}) {
  let storedWhenSent = null
  const env = loadBackground({
    downloads: [it],
    cookies: COOKIES,
    respond: (e, port) => {
      if (e.body.type !== 'handoff') return
      storedWhenSent = JSON.stringify(env.chrome.storage.local.data)
      port.reply({ v: 1, id: e.id, body: { type: 'handoff_accepted', data: { handoff_id: e.body.data.handoff_id, download_id: 5, duplicate: false } } })
    }
  })
  await pairFake(env)
  await env.chrome.storage.session.set({ appFeatures: features })
  await before(env)
  await env.VG.handoff.onCreated(clone(it))
  const sent = env.host.posted.find((x) => x.body.type === 'handoff')
  return { env, sent: sent && sent.body.data, storedWhenSent }
}

// ENG-040: partitioned cookies (CHIPS) go with a handoff only to a VoltGet
// that takes them, and only the page's own partition's.
test('partitioned cookies go only to a VoltGet that takes them, and only the page partition', async () => {
  const PARTITIONED = COOKIES.concat([
    { name: 'mine', value: 'P1', domain: 'files.example.com', storeId: '0', partitionKey: { topLevelSite: 'https://files.example.com' } },
    { name: 'theirs', value: 'P2', domain: 'files.example.com', storeId: '0', partitionKey: { topLevelSite: 'https://tracker.example' } }
  ])
  for (const [features, want] of [
    [['observed', 'partitioned_cookies'], [['site', undefined], ['mine', 'https://files.example.com']]],
    [['observed'], [['site', undefined]]]
  ]) {
    const it = item()
    const env = loadBackground({
      downloads: [it],
      cookies: PARTITIONED,
      respond: (e, port) => {
        if (e.body.type !== 'handoff') return
        port.reply({ v: 1, id: e.id, body: { type: 'handoff_accepted', data: { handoff_id: e.body.data.handoff_id, download_id: 5, duplicate: false } } })
      }
    })
    await pairFake(env)
    await env.chrome.storage.session.set({ appFeatures: features })
    await env.VG.handoff.onCreated(clone(it))
    const sent = env.host.posted.find((x) => x.body.type === 'handoff').body.data
    assert.deepEqual(sent.cookies.map((c) => [c.name, c.partition]), want, String(features))
    if (!features.includes('partitioned_cookies')) {
      assert.ok(sent.cookies.every((c) => !('partition' in c)), 'no new field for an older VoltGet')
    }
  }
})

test('to a VoltGet that takes evidence, the address asked for is sent and the signed one only as evidence', async () => {
  const { env, sent, storedWhenSent } = await handOff(item(), ['observed', 'user_agent'])
  assert.equal(sent.url, ASKED)
  assert.deepEqual(sent.cookies.map((c) => c.name), ['site'], "the download's own cookies are the asked address's")
  assert.deepEqual(
    { ...sent.observed, cookies: sent.observed.cookies.map((c) => c.name) },
    { final_url: SIGNED, method: 'get', relation: 'download', mime: 'application/pdf', total_bytes: 2048, cookies: ['cdn'] }
  )
  // The durable record never holds an address, let alone the signed one.
  assert.ok(storedWhenSent.includes('handoff:'), 'the record existed when the handoff was sent')
  for (const secret of ['SIGSECRET', 'cdn.example.net', 'files.example.com', 'C1', 'S1']) assert.ok(!storedWhenSent.includes(secret), secret)
  assert.deepEqual(env.calls.cancel, [21], 'accepted as before')
})

test('an older VoltGet gets what it always got: the final address, no evidence', async () => {
  const { sent } = await handOff(item(), ['user_agent'])
  assert.equal(sent.url, SIGNED)
  assert.equal('observed' in sent, false)
  assert.deepEqual(sent.cookies.map((c) => c.name), ['cdn'])
})

test('without a redirect the evidence is the same address and carries no second set of cookies', async () => {
  const { sent } = await handOff(item({ finalUrl: ASKED }), ['observed'])
  assert.equal(sent.url, ASKED)
  assert.equal(sent.observed.final_url, ASKED)
  assert.deepEqual(sent.observed.cookies, [])
})

test('evidence VoltGet would refuse is left out, not sent', async () => {
  const long = 'https://cdn.example.net/f?x=' + 'a'.repeat(4100)
  const { sent } = await handOff(item({ finalUrl: long }), ['observed'])
  assert.equal(sent.url, ASKED)
  assert.equal('observed' in sent, false)
})

test('a download a form POSTed stays with the browser, untouched', async () => {
  const posted = item({ url: 'https://files.example.com/export', finalUrl: 'https://files.example.com/export' })
  for (const features of [['observed'], []]) {
    const { env, sent } = await handOff(posted, features, (e) => e.VG.requests.note({ method: 'POST', url: 'https://files.example.com/export', type: 'main_frame' }))
    assert.equal(sent, undefined, 'nothing was sent')
    assert.deepEqual(env.calls.pause, [], 'the browser download was never paused')
    assert.deepEqual(Object.keys(await env.VG.store.pending()), [])
  }
})

test('a POST redirected to a GET hands over the GET, which is the request that can be repeated', async () => {
  const it = item({ url: 'https://files.example.com/export', finalUrl: 'https://files.example.com/download/123.pdf' })
  const { sent } = await handOff(it, ['observed'], (e) => e.VG.requests.note({ method: 'POST', url: 'https://files.example.com/export', type: 'main_frame' }))
  assert.equal(sent.url, 'https://files.example.com/download/123.pdf')
  assert.equal(sent.observed.final_url, 'https://files.example.com/download/123.pdf')
})

test('only state-changing requests are noted, as hashes, few and briefly', async () => {
  const env = loadBackground()
  const R = env.VG.requests
  for (const method of ['GET', 'HEAD', 'OPTIONS', 'get', undefined]) await R.note({ method, url: 'https://a.example/x' })
  assert.equal(await R.methodOf('https://a.example/x'), null)
  await R.note({ method: 'post', url: 'https://a.example/form#frag' })
  assert.equal(await R.methodOf('https://a.example/form'), 'POST')
  assert.equal(await R.methodOf('https://a.example/form?other=1'), null)
  await R.note({ method: 'POST', url: 'javascript:alert(1)' })
  const held = JSON.stringify(env.chrome.storage.session.data)
  assert.ok(!held.includes('a.example'), 'no address is kept, only its hash')
  for (let i = 0; i < 80; i++) await R.note({ method: 'PUT', url: `https://b.example/${i}` })
  assert.equal(env.chrome.storage.session.data.nonGet.length, 50)
  assert.equal(await R.methodOf('https://b.example/79'), 'PUT')
  assert.equal(await R.methodOf('https://b.example/0'), null, 'the oldest went first')
  // Two minutes later nothing is remembered.
  env.chrome.storage.session.data.nonGet.forEach((e) => (e.at -= 2 * 60 * 1000 + 1))
  assert.equal(await R.methodOf('https://b.example/79'), null)
  // The background installed its listener (a page's media is forgotten on the
  // answer to its navigation, lib/media.js, not here).
  assert.equal(env.chrome.webRequest.onBeforeRequest.listeners.length, 1)
})
