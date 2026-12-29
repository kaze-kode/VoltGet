// SPDX-License-Identifier: AGPL-3.0-only
// VoltGet extension — which recent navigations were not a GET.
//
// A download whose bytes answer a form's POST (or a PUT, PATCH, DELETE)
// cannot be repeated by VoltGet: it would become a GET to the same address,
// which is another request with another answer. The downloads API does not
// say how a download was requested, so the read-only webRequest listener
// notes those requests as they start, and the handoff asks before taking a
// download (lib/handoff.js).
//
// Kept to what that needs and nothing more:
//   * only state-changing methods (never GET, HEAD or OPTIONS), and only for
//     frames and downloads (`main_frame`, `sub_frame`, `other`);
//   * a SHA-256 of the address, never the address itself;
//   * in storage.session (memory-backed, gone with the browser), at most 50,
//     each for 2 minutes.
'use strict'

var VG = globalThis.VG || (globalThis.VG = {})

VG.requests = (() => {
  const KEY = 'nonGet'
  const TTL_MS = 2 * 60 * 1000
  const MAX = 50
  const NOTED = new Set(['POST', 'PUT', 'PATCH', 'DELETE'])
  let chain = Promise.resolve()

  async function digest(url) {
    const bytes = new TextEncoder().encode(String(url).split('#')[0])
    const hash = new Uint8Array(await crypto.subtle.digest('SHA-256', bytes))
    return Array.from(hash, (b) => b.toString(16).padStart(2, '0')).join('')
  }

  async function live() {
    const { [KEY]: list } = await VG.ext.storage.session.get(KEY)
    const now = Date.now()
    return Array.isArray(list) ? list.filter((e) => e && typeof e.h === 'string' && now - e.at < TTL_MS) : []
  }

  /** Note one request (webRequest details) if it was not a repeatable GET. */
  function note(details) {
    const method = String((details && details.method) || '').toUpperCase()
    if (!NOTED.has(method) || !VG.isHttp(details.url)) return chain
    chain = chain
      .then(async () => {
        const h = await digest(details.url)
        const kept = (await live()).filter((e) => e.h !== h).slice(-(MAX - 1))
        kept.push({ h, method, at: Date.now() })
        await VG.ext.storage.session.set({ [KEY]: kept })
      })
      .catch(() => {})
    return chain
  }

  /** `'POST'` etc. when `url` was recently requested that way, else null. */
  async function methodOf(url) {
    if (!VG.isHttp(url)) return null
    await chain
    try {
      const h = await digest(url)
      const e = (await live()).find((x) => x.h === h)
      return e ? e.method : null
    } catch (_) {
      return null
    }
  }

  function install() {
    try {
      VG.ext.webRequest.onBeforeRequest.addListener(
        (details) => {
          note(details)
        },
        { urls: ['http://*/*', 'https://*/*'], types: ['main_frame', 'sub_frame', 'other'] }
      )
    } catch (_) {
      // webRequest unavailable (Firefox before host access is granted): every
      // download is then taken as a GET, as before.
    }
  }

  return { note, methodOf, install }
})()
