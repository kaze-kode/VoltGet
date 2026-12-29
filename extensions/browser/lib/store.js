// SPDX-License-Identifier: AGPL-3.0-only
// VoltGet extension — persistent state.
//
// An MV3 service worker can be stopped at any moment, so nothing that matters
// lives only in memory:
//
//   storage.local   install id, pairing token, settings, per-site rules,
//                   pending handoffs (never their cookies)
//   storage.session per-tab detected media (memory-backed, cleared when the
//                   browser closes, never written to disk)
//
// storage.local is private to the extension. The pairing token is kept there
// because the extension must present it after a restart; it is useless to
// anything but this extension id talking to this user's VoltGet.
'use strict'

var VG = globalThis.VG || (globalThis.VG = {})

/**
 * Query parameters a file host may name its files by (`get.php?token=…`):
 * left out of a resource's identity as signing parameters, but two links
 * that differ in one are two files, not one re-signed (audit run 5).
 */
const FILE_NAMING = new Set(['token', 'access_token', 'auth', 'authorization', 'hash', 'md5', 'hmac', 'sign'])

/**
 * What "the link sent a moment ago" is kept as: the resource's identity
 * (the same file behind a fresh cloud signature or expiry), with the value
 * of every parameter that may name the file.
 */
function sentKey(url) {
  const id = VG.sources.identity(url)
  if (!id) return ''
  const named = []
  try {
    for (const [k, v] of new URL(url).searchParams) if (FILE_NAMING.has(k.toLowerCase())) named.push(k.toLowerCase() + '=' + v)
  } catch (_) {
    return ''
  }
  return named.length ? id + '#' + named.sort().join('&') : id
}

VG.DEFAULT_SETTINGS = Object.freeze({
  /** Hand browser downloads to VoltGet at all. */
  capture: true,
  /** Also for downloads started in private/incognito windows. */
  capturePrivate: false,
  /** Leave small files with the browser. Bytes; 0 = no minimum. */
  minBytes: 0,
  /** Start VoltGet when it is not running. */
  launchApp: true,
  /** Show the floating grabber over videos. */
  grabber: true,
  /** Alt+click a link: VoltGet takes it; Alt+Shift+click: the browser does. */
  modifierClicks: true,
  /** File types always left with the browser (`exe`, `pdf`, …). */
  ignoreTypes: [],
  /** When not empty, only these file types go to VoltGet. */
  onlyTypes: [],
  /** Until this moment (ms since 1970) every download stays with the browser. */
  snoozeUntil: 0
})

VG.store = {
  async installId() {
    const { installId } = await VG.ext.storage.local.get('installId')
    if (typeof installId === 'string' && installId.length === 36) return installId
    const fresh = VG.uuid()
    await VG.ext.storage.local.set({ installId: fresh })
    return fresh
  },

  async token() {
    const { pairingToken } = await VG.ext.storage.local.get('pairingToken')
    return typeof pairingToken === 'string' && /^[0-9a-f]{64}$/.test(pairingToken) ? pairingToken : null
  },

  async setToken(token) {
    if (token) await VG.ext.storage.local.set({ pairingToken: token })
    else await VG.ext.storage.local.remove('pairingToken')
  },

  async settings() {
    const { settings } = await VG.ext.storage.local.get('settings')
    return Object.assign({}, VG.DEFAULT_SETTINGS, settings && typeof settings === 'object' ? settings : {})
  },

  async updateSettings(patch) {
    const current = await VG.store.settings()
    const next = Object.assign({}, current)
    for (const key of Object.keys(VG.DEFAULT_SETTINGS)) {
      if (!(key in patch)) continue
      const fallback = VG.DEFAULT_SETTINGS[key]
      if (Array.isArray(fallback)) {
        if (Array.isArray(patch[key])) next[key] = VG.policy.normTypes(patch[key])
      } else if (key === 'snoozeUntil') {
        next[key] = VG.policy.clampSnooze(patch[key], Date.now())
      } else if (key === 'minBytes') {
        const n = Number(patch[key])
        if (Number.isFinite(n) && n >= 0) next[key] = Math.min(Math.floor(n), 1024 ** 4)
      } else if (typeof patch[key] === typeof fallback) {
        next[key] = patch[key]
      }
    }
    await VG.ext.storage.local.set({ settings: next })
    return next
  },

  /** The capture rule for a site: true/false, or undefined for "follow the global switch". */
  async siteRule(host) {
    const { sites } = await VG.ext.storage.local.get('sites')
    // Its own rule, else the nearest parent domain's.
    return VG.policy.siteRuleFor(sites, host)
  },

  /** Every site rule, host → capture or not. */
  async sites() {
    const { sites } = await VG.ext.storage.local.get('sites')
    return sites && typeof sites === 'object' ? sites : {}
  },

  async setSiteRule(host, enabled) {
    host = VG.policy.normHost(host)
    if (!host) return
    const { sites = {} } = await VG.ext.storage.local.get('sites')
    if (enabled !== undefined && !(host in sites) && Object.keys(sites).length >= 1000) return
    if (enabled === undefined) delete sites[host]
    else sites[host] = !!enabled
    await VG.ext.storage.local.set({ sites })
  },

  /**
   * One-time migration of 2.0.0's `intercept` map. Only explicit opt-outs
   * mattered there (the default was on), so those become site rules.
   */
  async migrateLegacy() {
    const { intercept, migratedV3 } = await VG.ext.storage.local.get(['intercept', 'migratedV3'])
    if (migratedV3) return
    if (intercept && typeof intercept === 'object') {
      const { sites = {} } = await VG.ext.storage.local.get('sites')
      for (const [host, on] of Object.entries(intercept)) {
        if (on === false && typeof host === 'string' && host.length < 256) sites[host] = false
      }
      await VG.ext.storage.local.set({ sites })
    }
    await VG.ext.storage.local.remove('intercept')
    await VG.ext.storage.local.set({ migratedV3: true })
  },

  // ── pending handoffs ────────────────────────────────────────────────────
  // Keyed by handoff id. A record is written *before* the browser download is
  // paused, and removed only once the outcome is fully applied, so a restart
  // at any point can finish the job. Cookies are never stored: they are read
  // again from the browser if a handoff has to be re-sent.

  // One key per record, so two downloads starting at once never read-modify-
  // write the same object and lose each other's record.

  async pending() {
    const all = await VG.ext.storage.local.get(null)
    const out = {}
    for (const [key, value] of Object.entries(all)) {
      if (key.startsWith('handoff:') && value && typeof value === 'object') out[key.slice(8)] = value
    }
    return out
  },

  async putPending(record) {
    await VG.ext.storage.local.set({ ['handoff:' + record.handoffId]: record })
  },

  async dropPending(handoffId) {
    await VG.ext.storage.local.remove('handoff:' + handoffId)
  },

  // ── downloads this extension starts in the browser ──────────────────────
  // Chromium does not always say which extension started a download when
  // `onCreated` fires (`byExtensionId` arrives later), so a download the
  // extension hands to the browser on purpose — "Download with the browser",
  // or the fallback when VoltGet is unavailable — is marked here first, by
  // address, for a few seconds. Capture takes the mark and leaves it alone.

  async markOwn(url) {
    const now = Date.now()
    const { own = [] } = await VG.ext.storage.session.get('own')
    const live = own.filter((o) => o && o.until > now).slice(-50)
    live.push({ url: String(url), until: now + 15000 })
    await VG.ext.storage.session.set({ own: live })
  },

  async takeOwn(urls) {
    const now = Date.now()
    const { own = [] } = await VG.ext.storage.session.get('own')
    const i = own.findIndex((o) => o && o.until > now && urls.includes(o.url))
    if (i < 0) return false
    own.splice(i, 1)
    await VG.ext.storage.session.set({ own })
    return true
  },

  // ── links just sent to VoltGet ──────────────────────────────────────────
  // A link the person sent to VoltGet (menu, Alt+click, popup, grabber) that
  // the page also turns into a browser download a moment later must not be
  // fetched twice. Kept by resource identity (VG.sources.identity: the same
  // file behind a fresh signature), in memory-backed storage.session, for a
  // minute; never the cookies, never on disk.

  async markSent(urls) {
    const now = Date.now()
    const ids = [...new Set([].concat(urls).filter(VG.isHttp).map((u) => sentKey(String(u))).filter(Boolean))].slice(-100)
    if (!ids.length) return
    const { sent = [] } = await VG.ext.storage.session.get('sent')
    // At most 100 in all: room for the new ones first (`slice(-0)` kept all).
    const room = 100 - ids.length
    const older = sent.filter((s) => s && s.until > now && !ids.includes(s.id))
    const live = room > 0 ? older.slice(-room) : []
    for (const id of ids) live.push({ id, until: now + 60000 })
    await VG.ext.storage.session.set({ sent: live })
  },

  /** True (once) when one of `urls` is a resource just sent to VoltGet. */
  async takeSent(urls) {
    const now = Date.now()
    const ids = urls.filter(VG.isHttp).map((u) => sentKey(String(u))).filter(Boolean)
    const { sent = [] } = await VG.ext.storage.session.get('sent')
    const i = sent.findIndex((s) => s && s.until > now && ids.includes(s.id))
    if (i < 0) return false
    sent.splice(i, 1)
    await VG.ext.storage.session.set({ sent })
    return true
  },

  // ── detected media, per tab ─────────────────────────────────────────────

  /**
   * What was detected in a tab: real media only (never a series marker), and
   * only this page view's (`past`: before the page's last own navigation).
   */
  async media(tabId) {
    return (await VG.store.mediaRaw(tabId)).filter((m) => m && !m.series && !m.past)
  },

  /** The tab's list as lib/media.js keeps it, with its segment-series markers. */
  async mediaRaw(tabId) {
    const key = 'media:' + tabId
    const got = await VG.ext.storage.session.get(key)
    return Array.isArray(got[key]) ? got[key] : []
  },

  async setMedia(tabId, list) {
    await VG.ext.storage.session.set({ ['media:' + tabId]: list })
  },

  async clearMedia(tabId) {
    await VG.ext.storage.session.remove('media:' + tabId)
  }
}
