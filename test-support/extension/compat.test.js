// SPDX-License-Identifier: AGPL-3.0-only
// Which browser the extension says it is (lib/compat.js), and the Alt+click
// shortcuts (clicks.js).
//
//   node --test test-support/extension/compat.test.js
'use strict'
const test = require('node:test')
const assert = require('node:assert/strict')
const fs = require('node:fs')
const path = require('node:path')
const vm = require('node:vm')

const EXT = path.join(__dirname, '../../extensions/browser')

/** Load compat.js in a fresh context with this navigator. */
function detectWith(navigator, extra = {}) {
  const chrome = { runtime: { getManifest: () => ({ version: '0.1.0' }), ...extra } }
  const ctx = vm.createContext({ navigator, chrome, globalThis: undefined })
  ctx.globalThis = ctx
  vm.runInContext(fs.readFileSync(path.join(EXT, 'lib/compat.js'), 'utf8'), ctx)
  return ctx.VG.detectBrowser()
}

const UA = (tail) => `Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/153.0.0.0 Safari/537.36${tail}`

test('Opera is named by its user agent or its brand', async () => {
  assert.equal((await detectWith({ userAgent: UA(' OPR/120.0.0.0') })).browser, 'opera')
  assert.equal((await detectWith({ userAgent: UA(''), userAgentData: { brands: [{ brand: 'Opera', version: '120' }] } })).browser, 'opera')
})

test('Vivaldi is named when it says so, else it is another Chromium browser', async () => {
  assert.equal((await detectWith({ userAgent: UA(''), userAgentData: { brands: [{ brand: 'Vivaldi', version: '7' }] } })).browser, 'vivaldi')
  assert.equal((await detectWith({ userAgent: UA(''), userAgentData: { brands: [{ brand: 'Chromium', version: '153' }] } })).browser, 'other_chromium')
})

test('Chrome, Edge and Brave are unchanged', async () => {
  assert.equal((await detectWith({ userAgent: UA(''), userAgentData: { brands: [{ brand: 'Google Chrome', version: '153' }] } })).browser, 'chrome')
  assert.equal((await detectWith({ userAgent: UA(' Edg/153.0.0.0') })).browser, 'edge')
  assert.equal((await detectWith({ userAgent: UA(''), brave: { isBrave: async () => true } })).browser, 'brave')
  // Opera's "OPR/" is not Edge's "Edg/", and the reverse.
  assert.equal((await detectWith({ userAgent: UA(' Edg/153.0.0.0 OPR/1') })).browser, 'edge')
})

/** Load clicks.js with a fake page; returns what it sent and the click handler. */
function clicksWith(enabled) {
  const sent = []
  let handler = null
  const chrome = {
    runtime: {
      lastError: undefined,
      sendMessage(msg, cb) {
        if (msg.type === 'clicks_settings') cb({ ok: true, enabled })
        else {
          sent.push(msg)
          cb && cb({ ok: true })
        }
      }
    }
  }
  const ctx = vm.createContext({
    chrome,
    addEventListener: (type, fn, capture) => {
      if (type === 'click' && capture === true) handler = fn
    }
  })
  ctx.globalThis = ctx
  vm.runInContext(fs.readFileSync(path.join(EXT, 'clicks.js'), 'utf8'), ctx)
  return { sent, click: (e) => handler(e) }
}

function event({ href = 'https://files.example/a.zip', alt = true, shift = false, trusted = true, ctrl = false } = {}) {
  const e = {
    isTrusted: trusted,
    button: 0,
    altKey: alt,
    shiftKey: shift,
    ctrlKey: ctrl,
    metaKey: false,
    prevented: false,
    stopped: false,
    target: { closest: (sel) => (sel === 'a[href]' && href ? { href } : null) },
    preventDefault() {
      this.prevented = true
    },
    stopImmediatePropagation() {
      this.stopped = true
    }
  }
  return e
}

test('Alt+click forces VoltGet, Alt+Shift+click leaves it to the browser', () => {
  const { sent, click } = clicksWith(true)
  const force = event()
  click(force)
  assert.ok(force.prevented && force.stopped, 'the page and the browser do not also act on it')
  const bypass = event({ shift: true })
  click(bypass)
  assert.deepEqual(
    sent.map((m) => ({ ...m })),
    [
      { type: 'modifier_click', url: 'https://files.example/a.zip', bypass: false },
      { type: 'modifier_click', url: 'https://files.example/a.zip', bypass: true }
    ]
  )
})

test('only a trusted Alt+click on an http(s) link counts', () => {
  const { sent, click } = clicksWith(true)
  for (const e of [
    event({ trusted: false }),
    event({ alt: false }),
    event({ ctrl: true }),
    event({ href: 'javascript:alert(1)' }),
    event({ href: 'file:///C:/x' }),
    event({ href: null })
  ]) {
    click(e)
    assert.equal(e.prevented, false)
  }
  assert.equal(sent.length, 0)
})

test('with the shortcuts off, or not paired, Alt+click is the browser own', () => {
  const { sent, click } = clicksWith(false)
  const e = event()
  click(e)
  assert.equal(e.prevented, false)
  assert.equal(sent.length, 0)
})
