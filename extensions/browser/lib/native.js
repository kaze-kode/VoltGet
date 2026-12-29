// SPDX-License-Identifier: AGPL-3.0-only
// VoltGet extension — Native Messaging client.
//
// One port to the native host (com.voltget.native). Requests carry an id and
// are matched to responses; every request has a timeout; a dropped port fails
// what is outstanding and the next request reconnects. The pairing token is
// attached here and nowhere else, and is never logged.
'use strict'

var VG = globalThis.VG || (globalThis.VG = {})

VG.native = (() => {
  let port = null
  let seq = 0
  const waiting = new Map()
  const listeners = new Set()
  /** 'unknown' | 'connected' | 'app_unavailable' | 'host_missing' | 'disconnected' */
  let state = 'unknown'

  function setState(next) {
    if (state === next) return
    state = next
    for (const fn of listeners) {
      try {
        fn(next)
      } catch (_) {}
    }
  }

  function failAll(reason) {
    for (const [, w] of waiting) {
      clearTimeout(w.timer)
      w.reject(new Error(reason))
    }
    waiting.clear()
  }

  function connect() {
    if (port) return port
    const p = VG.ext.runtime.connectNative(VG.HOST)
    p.onMessage.addListener((msg) => {
      // Only well-formed envelopes with a pending id are delivered.
      if (!msg || msg.v !== 1 || typeof msg.id !== 'string' || !msg.body || typeof msg.body.type !== 'string') return
      const w = waiting.get(msg.id)
      if (!w) return
      if (msg.body.type === 'media_progress') {
        // A usable answer before the last: the request goes on.
        if (w.onProgress) w.onProgress(msg.body)
        return
      }
      waiting.delete(msg.id)
      clearTimeout(w.timer)
      if (msg.body.type === 'app_unavailable') setState('app_unavailable')
      else setState('connected')
      w.resolve(msg.body)
    })
    p.onDisconnect.addListener(() => {
      const err = (VG.ext.runtime.lastError && VG.ext.runtime.lastError.message) || (p.error && p.error.message) || ''
      if (port === p) port = null
      if (/not found|not registered|No such native application|manifest/i.test(err)) setState('host_missing')
      else if (state !== 'app_unavailable') setState('disconnected')
      failAll('disconnected')
    })
    port = p
    return p
  }

  /**
   * Send a request and resolve with the response body.
   * Rejects on timeout or disconnect — callers treat that as "outcome unknown".
   * `onProgress` gets the answers a request may have before its last;
   * `signal` ends it, at VoltGet too (`media_cancel`), as 'cancelled'.
   */
  async function request(body, { auth = true, launch = false, timeoutMs = 10000, onProgress, signal } = {}) {
    const envelope = { v: 1, id: 'r' + ++seq + '-' + Date.now().toString(36), body }
    if (launch) envelope.launch = true
    if (auth) {
      const token = await VG.store.token()
      if (token) envelope.auth = { install_id: await VG.store.installId(), token }
    }
    if (signal && signal.aborted) throw new Error('cancelled')
    const p = connect()
    return new Promise((resolve, reject) => {
      const give = (reason) => {
        if (!waiting.delete(envelope.id)) return
        clearTimeout(timer)
        reject(new Error(reason))
        // Nobody waits for it any more, so VoltGet need not go on.
        if (body.type === 'media_analyze' && port === p) {
          supports('media_cancel')
            .then((yes) => yes && port === p && request({ type: 'media_cancel', data: { request_id: envelope.id } }, { timeoutMs: 5000 }))
            .catch(() => {})
        }
      }
      const timer = setTimeout(() => give('timeout'), timeoutMs)
      if (signal) signal.addEventListener('abort', () => give('cancelled'), { once: true })
      waiting.set(envelope.id, { resolve, reject, timer, onProgress })
      try {
        p.postMessage(envelope)
      } catch (e) {
        waiting.delete(envelope.id)
        clearTimeout(timer)
        if (port === p) port = null
        reject(new Error('disconnected'))
      }
    })
  }

  async function clientInfo() {
    const b = await VG.detectBrowser()
    // A VoltGet from before Opera and Vivaldi were named refuses a browser
    // name it does not know; it is told what it did know them as.
    const named = ['opera', 'vivaldi'].includes(b.browser) && !(await supports('more_browsers')) ? 'other_chromium' : b.browser
    return {
      browser: named,
      browser_version: b.version || '0',
      extension_version: VG.VERSION,
      install_id: await VG.store.installId()
    }
  }

  // What the running VoltGet understands beyond protocol 1 (`hello_ok`'s
  // `features`). A newer field or request is sent only when it is listed, so
  // this extension never breaks an older VoltGet, which refuses unknown
  // fields. Kept for the browser session: a worker restart keeps it.
  //
  // Round 97 (B1): when the session has none yet (a new browser session, or
  // VoltGet was not running at start), VoltGet is asked once, without starting
  // it; when it still cannot answer, the list the last VoltGet gave (kept in
  // local storage) stands in, so a menu that starts VoltGet does not send a
  // request stripped of what that VoltGet understands.
  let warming = null
  let warmedAt = 0 // asked at most every 10 s while VoltGet cannot answer
  async function sessionFeatures() {
    try {
      const { appFeatures } = await VG.ext.storage.session.get('appFeatures')
      return Array.isArray(appFeatures) ? appFeatures : null
    } catch (_) {
      return null
    }
  }
  async function features() {
    let got = await sessionFeatures()
    if (got) return got
    if (!warming && Date.now() - warmedAt > 10000) {
      // hello → clientInfo → supports → features: the guard stops the loop.
      warmedAt = Date.now()
      warming = hello({ timeoutMs: 3000 }).catch(() => {})
      try {
        await warming
      } finally {
        warming = null
      }
      got = await sessionFeatures()
      if (got) return got
    }
    try {
      const { appFeatures } = await VG.ext.storage.local.get('appFeatures')
      return Array.isArray(appFeatures) ? appFeatures : []
    } catch (_) {
      return []
    }
  }

  async function supports(feature) {
    return (await features()).includes(feature)
  }

  /** What this extension may do in this profile, for VoltGet's settings. */
  async function clientState() {
    const ext = VG.ext
    const ask = async (fn) => {
      try {
        return typeof fn === 'function' ? !!(await fn()) : null
      } catch (_) {
        return null
      }
    }
    return {
      incognito_allowed: await ask(ext.extension && ext.extension.isAllowedIncognitoAccess && (() => ext.extension.isAllowedIncognitoAccess())),
      host_access: await ask(() => ext.permissions.contains({ origins: ['http://*/*', 'https://*/*'] })),
      file_urls_allowed: await ask(ext.extension && ext.extension.isAllowedFileSchemeAccess && (() => ext.extension.isAllowedFileSchemeAccess()))
    }
  }

  let reported = null

  /** Tell VoltGet what this profile allows, when it asks to know and it changed. */
  async function reportState() {
    if (!(await supports('client_state')) || !(await VG.store.token())) return
    const now = JSON.stringify(await clientState())
    if (now === reported) return
    try {
      const body = await request({ type: 'client_state', data: JSON.parse(now) }, { timeoutMs: 5000 })
      if (body.type === 'client_state_ok') reported = now
    } catch (_) {}
  }

  /** Hello: is VoltGet reachable, and is this profile still paired? */
  async function hello({ launch = false, timeoutMs = launch ? 20000 : 5000 } = {}) {
    try {
      const body = await request({ type: 'hello', data: { client: await clientInfo() } }, { launch, timeoutMs })
      if (body.type === 'hello_ok') {
        if (!body.data.paired && (await VG.store.token())) await VG.store.setToken(null)
        const offered = Array.isArray(body.data.features) ? body.data.features.filter((f) => typeof f === 'string').slice(0, 32) : []
        await VG.ext.storage.session.set({ appFeatures: offered }).catch(() => {})
        await VG.ext.storage.local.set({ appFeatures: offered }).catch(() => {})
        if (body.data.paired) reportState().catch(() => {})
        return { reachable: true, paired: !!body.data.paired, appVersion: body.data.app_version }
      }
      return { reachable: false, paired: !!(await VG.store.token()), reason: body.type }
    } catch (e) {
      return { reachable: false, paired: !!(await VG.store.token()), reason: state === 'host_missing' ? 'host_missing' : String(e.message) }
    }
  }

  async function pairRequest() {
    return request({ type: 'pair_request', data: { client: await clientInfo() } }, { auth: false, launch: true, timeoutMs: 20000 })
  }

  async function pairPoll(pairingId) {
    const body = await request(
      { type: 'pair_poll', data: { install_id: await VG.store.installId(), pairing_id: pairingId } },
      { auth: false, timeoutMs: 5000 }
    )
    if (body.type === 'paired' && /^[0-9a-f]{64}$/.test(body.data.token)) {
      await VG.store.setToken(body.data.token)
    }
    return body
  }

  /** An `unauthorized` answer means VoltGet forgot this profile. */
  async function handleUnauthorized(body) {
    if (body && body.type === 'unauthorized') await VG.store.setToken(null)
    return body
  }

  return {
    request,
    hello,
    supports,
    reportState,
    pairRequest,
    pairPoll,
    handleUnauthorized,
    get state() {
      return state
    },
    onState(fn) {
      listeners.add(fn)
      return () => listeners.delete(fn)
    }
  }
})()
