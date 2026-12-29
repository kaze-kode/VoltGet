// SPDX-License-Identifier: AGPL-3.0-only
// A browser that is not one: just enough of the WebExtension API to load the
// extension's background scripts in a Node `vm` context and drive them.
//
// Used by the tests next to this file (`node --test extensions/tests/*.test.js`). Each
// call to `loadBackground()` gives a fresh extension with empty storage, a
// native port whose answers the test decides, and the message listener the
// background registered. Nothing here touches a real browser, a native host
// or the network.
'use strict'
const fs = require('node:fs')
const path = require('node:path')
const vm = require('node:vm')

const EXT = path.join(__dirname, '..', 'browser')
const EXTENSION_ID = 'bfgekemdofecmkneooondlpeaonfockl'

function clone(v) {
  return v === undefined ? undefined : JSON.parse(JSON.stringify(v))
}

function event() {
  const listeners = []
  return {
    listeners,
    addListener(fn) {
      listeners.push(fn)
    },
    removeListener(fn) {
      const i = listeners.indexOf(fn)
      if (i >= 0) listeners.splice(i, 1)
    },
    hasListener(fn) {
      return listeners.includes(fn)
    }
  }
}

/** storage.local / storage.session: JSON-cloned like the real ones. */
function storageArea() {
  const data = {}
  return {
    data,
    async get(keys) {
      if (keys === null || keys === undefined) return clone(data)
      const list = typeof keys === 'string' ? [keys] : Array.isArray(keys) ? keys : Object.keys(keys)
      const out = {}
      for (const k of list) if (k in data) out[k] = clone(data[k])
      return out
    },
    async set(items) {
      for (const [k, v] of Object.entries(items)) data[k] = clone(v)
    },
    async remove(keys) {
      for (const k of [].concat(keys)) delete data[k]
    }
  }
}

/**
 * A native messaging port. `respond(envelope, port)` is called for every
 * posted message; it may call `port.reply(envelope)` (now or later) or
 * `port.drop(message)` to disconnect with a browser error message.
 */
function nativeHost(respond) {
  const posted = []
  let connects = 0
  function connectNative(name) {
    connects++
    const port = {
      name,
      onMessage: event(),
      onDisconnect: event(),
      error: null,
      postMessage(msg) {
        posted.push(clone(msg))
        // Like the browser: delivery is asynchronous.
        setTimeout(() => respond(clone(msg), port), 0)
      },
      disconnect() {},
      reply(env) {
        for (const fn of port.onMessage.listeners) fn(clone(env))
      },
      drop(message) {
        port.error = { message }
        for (const fn of port.onDisconnect.listeners) fn(port)
      }
    }
    return port
  }
  return {
    posted,
    connectNative,
    get connects() {
      return connects
    }
  }
}

/** Answer every request with `body`, echoing its id. */
function answerWith(bodyFor) {
  return (env, port) => {
    const body = typeof bodyFor === 'function' ? bodyFor(env) : bodyFor
    if (body !== undefined) port.reply({ v: 1, id: env.id, body })
  }
}

function makeChrome({ respond = () => {}, downloads = [], tabs = {}, cookies = [] } = {}) {
  const host = nativeHost(respond)
  const calls = { pause: [], resume: [], cancel: [], erase: [], download: [] }
  const chrome = {
    runtime: {
      id: EXTENSION_ID,
      lastError: undefined,
      getURL: (p) => `chrome-extension://${EXTENSION_ID}/${p}`,
      getManifest: () => JSON.parse(fs.readFileSync(path.join(EXT, 'manifest.json'), 'utf8')),
      connectNative: host.connectNative,
      onMessage: event(),
      onConnect: event(),
      onInstalled: event(),
      onStartup: event(),
      openOptionsPage() {}
    },
    storage: { local: storageArea(), session: storageArea() },
    downloads: {
      onCreated: event(),
      async search({ id }) {
        return clone(downloads.filter((d) => d.id === id))
      },
      async pause(id) {
        calls.pause.push(id)
        const d = downloads.find((x) => x.id === id)
        if (d) d.paused = true
      },
      async resume(id) {
        calls.resume.push(id)
        const d = downloads.find((x) => x.id === id)
        if (d) d.paused = false
      },
      async cancel(id) {
        calls.cancel.push(id)
        const d = downloads.find((x) => x.id === id)
        if (d && d.state === 'in_progress') d.state = 'interrupted'
      },
      async erase({ id }) {
        calls.erase.push(id)
      },
      async download(opts) {
        calls.download.push(opts)
        return 1000 + calls.download.length
      }
    },
    webRequest: { onHeadersReceived: event(), onBeforeRequest: event() },
    tabs: {
      onRemoved: event(),
      onUpdated: event(),
      sendMessage() {},
      async get(id) {
        if (!(id in tabs)) throw new Error('no tab')
        return clone(tabs[id])
      },
      async query() {
        return clone(Object.values(tabs))
      }
    },
    cookies: {
      // As Chromium: without `partitionKey` only unpartitioned cookies;
      // with `{}` the partitioned ones of every partition.
      async getAll({ url, storeId, partitionKey }) {
        const host = new URL(url).hostname
        return clone(
          cookies.filter(
            (c) => (c.storeId || '0') === storeId && (host === c.domain.replace(/^\./, '') || host.endsWith(c.domain)) && !!c.partitionKey === !!partitionKey
          )
        )
      }
    },
    contextMenus: { removeAll: async () => {}, create: () => {}, onClicked: event() },
    scripting: { executeScript: async () => [{ result: [] }] },
    action: { setBadgeBackgroundColor() {}, setBadgeText() {} },
    permissions: { contains: async () => true },
    extension: { isAllowedIncognitoAccess: async () => false, isAllowedFileSchemeAccess: async () => false }
  }
  return { chrome, host, calls, downloads, tabs }
}

const UA = 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/153.0.0.0 Safari/537.36'

/** A fresh context with the browser globals the extension uses. */
function context(chrome) {
  const ctx = vm.createContext({
    chrome,
    navigator: { userAgent: UA, userAgentData: { brands: [{ brand: 'Google Chrome', version: '153' }] } },
    crypto: globalThis.crypto,
    URL,
    URLSearchParams,
    TextEncoder,
    TextDecoder,
    AbortController,
    setTimeout,
    clearTimeout,
    console
  })
  ctx.globalThis = ctx
  return ctx
}

function run(ctx, file) {
  vm.runInContext(fs.readFileSync(path.join(EXT, file), 'utf8'), ctx, { filename: file })
}

/** Load only these library files (in this order) into a fresh context. */
function loadLibs(files, options = {}) {
  const env = makeChrome(options)
  const ctx = context(env.chrome)
  for (const f of files) run(ctx, f)
  return Object.assign(env, { ctx, VG: ctx.VG })
}

/**
 * Load the whole background exactly as Firefox does (manifest
 * `background.scripts`, in order). Returns the fake browser, the `VG`
 * namespace and `message(msg, sender)`, which calls the background's
 * `runtime.onMessage` listener and resolves with its answer.
 */
function loadBackground(options = {}) {
  const manifest = JSON.parse(fs.readFileSync(path.join(EXT, 'manifest.json'), 'utf8'))
  const env = loadLibs(manifest.background.scripts, options)
  const message = (msg, sender) =>
    new Promise((resolve) => {
      const [listener] = env.chrome.runtime.onMessage.listeners
      const keepOpen = listener(msg, sender, resolve)
      if (keepOpen !== true) resolve(undefined)
    })
  return Object.assign(env, { message })
}

/** Senders as the browser describes them. */
const senders = {
  popup: () => ({ id: EXTENSION_ID, url: `chrome-extension://${EXTENSION_ID}/popup.html` }),
  /** The options page opened in a tab: an extension page that has a tab. */
  optionsTab: () => ({ id: EXTENSION_ID, url: `chrome-extension://${EXTENSION_ID}/options.html`, tab: { id: 9 } }),
  content: (tabId, frameId, url, incognito = false) => ({ id: EXTENSION_ID, url, frameId, tab: { id: tabId, url, incognito } }),
  otherExtension: () => ({ id: 'abcdefghijklmnopabcdefghijklmnop', url: 'chrome-extension://abcdefghijklmnopabcdefghijklmnop/x.html' })
}

const TOKEN = 'b'.repeat(64)

/** Pair the fake extension: a stored install id and token. */
async function pairFake(env) {
  await env.chrome.storage.local.set({ installId: '123e4567-e89b-42d3-a456-426614174000', pairingToken: TOKEN })
}

/** Wait until `fn()` is truthy or `ms` passes. */
async function until(fn, ms = 2000) {
  const end = Date.now() + ms
  while (Date.now() < end) {
    const v = await fn()
    if (v) return v
    await new Promise((r) => setTimeout(r, 10))
  }
  return fn()
}

module.exports = { EXT, EXTENSION_ID, TOKEN, loadLibs, loadBackground, answerWith, senders, pairFake, until, clone }
