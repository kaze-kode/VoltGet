// SPDX-License-Identifier: AGPL-3.0-only
// VoltGet extension — background (MV3 service worker in Chrome, Edge and Brave;
// event page in Firefox, which loads lib/*.js itself from the manifest).
'use strict'

if (typeof importScripts === 'function') {
  importScripts('lib/compat.js', 'lib/videosites.js', 'lib/policy.js', 'lib/store.js', 'lib/native.js', 'lib/requests.js', 'lib/sources.js', 'lib/media.js', 'lib/videos.js', 'lib/handoff.js', 'lib/menus.js')
}

var VG = globalThis.VG

/**
 * Video-platform pages VoltGet resolves with its site reader. The sites are
 * VG.VIDEO_SITES (lib/videosites.js), the one list the Core reads too.
 */
VG.mediaSites = (() => {
  const sites = VG.VIDEO_SITES
  return {
    isVideoPage(url) {
      const host = VG.hostOf(url).toLowerCase()
      return sites.some((site) => host === site || host.endsWith('.' + site))
    }
  }
})()

/** What one native message may carry, under the host's 1 MiB with room for the envelope. */
const MAX_MESSAGE_BYTES = 960 * 1024

/** User-initiated sends: context menu, popup, grabber. */
VG.actions = {
  /**
   * `review`: the user asked from the menu, so VoltGet opens its Add Download
   * window with the link for them to confirm instead of creating it (sent
   * only to a VoltGet that offers `review`; an older one adds as before).
   */
  async add(items, { private: isPrivate = false, start = true, review = false } = {}) {
    if (!(await VG.store.token())) return { ok: false, reason: 'unpaired' }
    const settings = await VG.store.settings()
    if (isPrivate && !settings.capturePrivate) return { ok: false, reason: 'private_disabled' }
    const ua = (await VG.native.supports('user_agent')) ? VG.userAgent() : undefined
    // Round 97 (B7): a review goes to a VoltGet that offers `review_many`
    // whole (up to its 1000); an add keeps its limit of 200.
    const reviewed = review && (await VG.native.supports('review'))
    const most = reviewed && (await VG.native.supports('review_many')) ? 1000 : 200
    const sent = items.slice(0, most).map((it) => (ua ? Object.assign({}, it, { user_agent: ua }) : it))
    const data = { items: sent, private: !!isPrivate, start }
    if (reviewed) data.review = true
    // Round 97 (B6): the native host takes one message of at most 1 MiB and
    // ends the session on a larger one, losing the whole click. The items
    // that fit go (the first ones, so answers keep their index).
    const enc = new TextEncoder()
    let bytes = enc.encode(JSON.stringify(Object.assign({}, data, { items: [] }))).length + 1024
    let fit = 0
    for (const it of sent) {
      const n = enc.encode(JSON.stringify(it)).length + 1
      if (fit > 0 && bytes + n > MAX_MESSAGE_BYTES) break
      bytes += n
      fit++
    }
    data.items = sent.slice(0, fit)
    try {
      const answer = await VG.native.request(
        { type: 'add', data },
        { launch: true, timeoutMs: 30000 }
      )
      if (answer.type === 'added') {
        const failed = answer.data.results.filter((r) => r.error)
        // VoltGet answered: a refusal is its reason, not "couldn't reach".
        return { ok: failed.length < items.length, results: answer.data.results, answered: true, reason: failed.length === items.length ? 'refused' : undefined, message: failed[0] && failed[0].error }
      }
      await VG.native.handleUnauthorized(answer)
      return { ok: false, reason: answer.type, answered: answer.type === 'error', message: answer.data && answer.data.message }
    } catch (e) {
      return { ok: false, reason: String(e.message) }
    }
  },

  /**
   * The addresses of `items` VoltGet took: an answer for the item and no
   * error in it. Only those are "sent a moment ago" (VG.store.markSent): the
   * browser's own download of a refused one is the only copy (audit run 5).
   */
  accepted(items, added) {
    if (!added || !added.ok) return []
    const results = Array.isArray(added.results) ? added.results : []
    return items
      .filter((_, i) => {
        const r = results.find((x) => x && x.index === i) || (results[i] && results[i].index === undefined ? results[i] : null)
        return !!r && !r.error
      })
      .map((it) => it.url)
  }
}

// ── messages from the popup and the grabber ────────────────────────────────
//
// Every sender is checked. The popup is an extension page; the grabber is a
// content script, which runs in the page's renderer and is therefore treated
// as untrusted input: it may only ask for this tab's media and send items
// for its own tab, and every URL is validated again by VoltGet.

const QUALITIES = ['best', 'p2160', 'p1440', 'p1080', 'p720', 'p480', 'p360', 'audio', 'mp3']
const quality = (q) => (QUALITIES.includes(q) ? q : null)

const POPUP_ONLY = new Set(['status', 'pair_start', 'pair_poll', 'unpair', 'settings_get', 'settings_set', 'site_get', 'site_set', 'site_list', 'tab_media', 'add', 'media_choice'])

// Classified by the sender's document URL, not by whether it has a tab: an
// extension page opened in a tab also carries `sender.tab`, and a content
// script's URL is always the web page's, never the extension's.
function fromExtensionPage(sender) {
  return !!sender && sender.id === VG.ext.runtime.id && typeof sender.url === 'string' && sender.url.startsWith(VG.ext.runtime.getURL(''))
}

function stripFragment(url) {
  return typeof url === 'string' ? url.split('#')[0] : ''
}

function fromContentScript(sender) {
  return !!sender && sender.id === VG.ext.runtime.id && !fromExtensionPage(sender) && !!sender.tab && typeof sender.tab.id === 'number'
}

/**
 * The address a frame's media belongs to. A frame its parent filled in
 * (`about:blank`, `srcdoc`) has none of its own: it is the page of its
 * origin, which the browser names; never what the frame says.
 */
function framePage(sender) {
  if (VG.isHttp(sender.url)) return { page: stripFragment(sender.url), blank: false }
  const top = stripFragment(sender.tab && sender.tab.url)
  const origin = typeof sender.origin === 'string' ? sender.origin : ''
  if (!VG.isHttp(origin)) return { page: '', blank: true }
  return { page: VG.isHttp(top) && new URL(top).origin === origin ? top : origin + '/', blank: true }
}

/** What the video tab may ask to have read: its own frame's, checked. */
function readFor(msg, sender) {
  const { page, blank } = framePage(sender)
  const number = (n, most) => (Number.isFinite(n) && n > 0 && n <= most ? Math.round(n) : undefined)
  const title = typeof msg.title === 'string' ? msg.title : sender.frameId === 0 ? sender.tab.title : ''
  return [
    sender.tab,
    sender.frameId,
    page,
    title,
    {
      fresh: msg.fresh === true,
      // `src`: which of what this frame loaded it is; an address the browser
      // has not read as media (`loaded`) changes nothing.
      prefer: VG.isHttp(msg.src) ? String(msg.src).slice(0, 8192) : undefined,
      loaded: msg.loaded === true,
      player: number(msg.player, 1e6),
      since: number(msg.since, 1e14),
      duration: number(msg.duration, 1e9),
      several: msg.several === true,
      blank,
    },
  ]
}

// The video tab and the popup read a video over a port: each usable answer
// as it comes, then the last. Closing the port (the menu closed, the page or
// the popup went away) stops the reading, at VoltGet too.
VG.ext.runtime.onConnect.addListener((port) => {
  if (port.name !== 'voltget-media') return
  const sender = port.sender
  const content = fromContentScript(sender)
  if (!content && !fromExtensionPage(sender)) return port.disconnect()
  const stop = new AbortController()
  let asked = false
  const post = (m) => {
    if (stop.signal.aborted) return
    try {
      port.postMessage(m)
    } catch (_) {}
  }
  port.onDisconnect.addListener(() => stop.abort())
  port.onMessage.addListener(async (msg) => {
    if (asked || !msg || msg.type !== 'analyze') return
    asked = true
    try {
      const args = content ? readFor(msg, sender) : await popupRead(msg)
      if (!args) return post({ type: 'done', ok: false, state: 'refused' })
      Object.assign(args[4], { signal: stop.signal, onProgress: (analysis) => post({ type: 'progress', analysis }) })
      const r = await VG.videos.analyze(...args)
      post(r.ok ? { type: 'done', ok: true, analysis: r.analysis } : { type: 'done', ok: false, state: r.state, code: r.code, reason: r.reason })
    } catch (_) {
      post({ type: 'done', ok: false, state: 'error' })
    }
  })
})

/** The popup asks about one stream it lists: one this tab was seen loading. */
async function popupRead(msg) {
  if (typeof msg.tabId !== 'number' || !VG.isHttp(msg.url)) return null
  const tab = await VG.ext.tabs.get(msg.tabId)
  const id = VG.sources.identity(msg.url)
  const m = (await VG.store.media(tab.id)).find((x) => x.url === msg.url || (id && VG.sources.identity(x.url) === id))
  if (!m) return null
  const page = m.frameId === 0 ? stripFragment(tab.url) : VG.isHttp(m.doc) ? stripFragment(m.doc) : stripFragment(tab.url)
  return [tab, m.frameId, page, tab.title, { prefer: m.url, fresh: msg.fresh === true }]
}

function chosen(c) {
  return {
    analysis_id: c.analysis_id,
    option_id: c.option_id,
    audio_language: typeof c.audio_language === 'string' ? c.audio_language : undefined,
    subtitles: Array.isArray(c.subtitles) ? c.subtitles.filter((s) => typeof s === 'string') : [],
    subtitle_mode: c.subtitle_mode,
    output: typeof c.output === 'string' ? c.output : undefined,
    start: true,
  }
}

async function handleMessage(msg, sender) {
  if (!msg || typeof msg.type !== 'string') return { ok: false }

  if (fromContentScript(sender)) {
    const tab = sender.tab
    // What this frame loaded, never what another site's document in it did.
    const frameMedia = async () => {
      const origin = VG.videos.originOf(framePage(sender).page)
      return (await VG.store.media(tab.id)).filter((m) => m.frameId === sender.frameId && !VG.videos.foreign(m, origin))
    }
    if (msg.type === 'grabber_media') return { ok: true, items: await frameMedia() }
    if (msg.type === 'grabber_analyze') {
      // The same reading in one answer, without a port.
      const r = await VG.videos.analyze(...readFor(msg, sender))
      return r.ok ? { ok: true, analysis: r.analysis } : { ok: false, state: r.state, code: r.code, reason: r.reason }
    }
    if (msg.type === 'grabber_download') {
      const c = msg.choice || {}
      if (typeof c.analysis_id !== 'string' || typeof c.option_id !== 'string') return { ok: false, state: 'refused' }
      // A choice from the video tab starts at once, like a browser download
      // (round 93): the tab only sends it on a trusted click, it can only
      // name a choice of VoltGet's own analysis of what this frame played,
      // and the same tab could already add that media without a prompt
      // (`grabber_add`).
      return VG.videos.download(tab, chosen(c))
    }
    if (msg.type === 'grabber_settings') {
      const s = await VG.store.settings()
      return { ok: true, grabber: s.grabber && !!(await VG.store.token()) }
    }
    if (msg.type === 'clicks_settings') {
      const s = await VG.store.settings()
      return { ok: true, enabled: s.modifierClicks && !!(await VG.store.token()) }
    }
    if (msg.type === 'modifier_click') {
      // A trusted Alt+click on a link (clicks.js). Only an http(s) address
      // is taken, and it goes the way the context menu sends one, so this
      // is no more than the user could do with a right-click. The page's
      // own word is not taken for the rest (SEC-11): the shortcut must be
      // on, and a link to another site goes to the Add Download window to
      // confirm, as a menu click does, instead of straight in with that
      // site's cookies.
      if (!VG.isHttp(msg.url)) return { ok: false }
      if (!(await VG.store.settings()).modifierClicks) return { ok: false }
      const url = String(msg.url).slice(0, 8192)
      if (msg.bypass === true) await VG.menus.inBrowser(url, tab)
      else await VG.menus.forceLink(url, sender.url, tab, { review: !VG.sameSite(url, sender.url) })
      return { ok: true }
    }
    if (msg.type === 'grabber_add') {
      const item = msg.item || {}
      if (!VG.isHttp(item.url) || !['file', 'media_page', 'stream'].includes(item.kind)) return { ok: false }
      const url = String(item.url).slice(0, 8192)
      // The content script runs in the page's renderer, so its choice is only
      // honoured for media this frame was seen loading, or the frame's own
      // page for a media-page send. A page cannot use the grabber to make
      // VoltGet fetch an arbitrary URL.
      // A detection is matched by resource, and what is sent is the URL the
      // browser itself last loaded for it (a player may have re-signed it
      // since the grabber asked), never the page's copy.
      let sendUrl = null
      if (item.kind === 'media_page') {
        if (stripFragment(url) === stripFragment(sender.url)) sendUrl = url
      } else {
        const id = VG.sources.identity(url)
        const seen = (await frameMedia()).find((m) => m.url === url || (id && VG.sources.identity(m.url) === id))
        if (seen) sendUrl = seen.url
      }
      if (!sendUrl) return { ok: false, reason: 'not_detected' }
      const added = await VG.actions.add(
        [
          {
            url: sendUrl,
            kind: item.kind,
            quality: quality(item.quality),
            referrer: VG.isHttp(sender.url) ? sender.url : null,
            // SameSite against the top page's site: a frame another site
            // embeds gets none of its own site's Strict cookies (run 5).
            cookies: await VG.cookiesFor(sendUrl, VG.cookieStoreFor(tab), VG.siteForCookies(sender.url, tab.url))
          }
        ],
        { private: !!tab.incognito }
      )
      await VG.store.markSent(VG.actions.accepted([{ url: sendUrl }], added))
      return added
    }
    return { ok: false }
  }

  if (!fromExtensionPage(sender) || !POPUP_ONLY.has(msg.type)) return { ok: false }

  switch (msg.type) {
    case 'status': {
      const hello = await VG.native.hello({ launch: false })
      // Whether VoltGet can combine separate video and audio (FFmpeg).
      const ffmpeg = await VG.native.supports('ffmpeg')
      // Whether VoltGet reads a stream itself: the popup then shows the same
      // choices the button over the video does.
      const reads = await VG.native.supports('media_v2')
      return { ok: true, ...hello, ffmpeg, reads, hostState: VG.native.state, settings: await VG.store.settings() }
    }
    case 'pair_start': {
      try {
        const body = await VG.native.pairRequest()
        if (body.type === 'pair_pending') return { ok: true, pending: body.data }
        return { ok: false, reason: body.type, message: body.data && body.data.message }
      } catch (e) {
        return { ok: false, reason: VG.native.state === 'host_missing' ? 'host_missing' : String(e.message) }
      }
    }
    case 'pair_poll': {
      if (typeof msg.pairingId !== 'string' || !/^[0-9a-f]{32}$/.test(msg.pairingId)) return { ok: false }
      try {
        const body = await VG.native.pairPoll(msg.pairingId)
        if (body.type === 'paired') VG.handoff.reconcile().catch(() => {})
        return { ok: true, state: body.type, pending: body.type === 'pair_pending' ? body.data : null }
      } catch (e) {
        return { ok: false, reason: String(e.message) }
      }
    }
    case 'unpair': {
      try {
        await VG.native.request({ type: 'unpair' }, { timeoutMs: 5000 })
      } catch (_) {}
      await VG.store.setToken(null)
      return { ok: true }
    }
    case 'settings_get':
      return { ok: true, settings: await VG.store.settings() }
    case 'settings_set':
      return { ok: true, settings: await VG.store.updateSettings(msg.patch || {}) }
    case 'site_get':
      return { ok: true, rule: await VG.store.siteRule(String(msg.host || '')) }
    case 'site_set':
      await VG.store.setSiteRule(String(msg.host || '').slice(0, 300), msg.rule === true ? true : msg.rule === false ? false : undefined)
      return { ok: true }
    case 'site_list':
      return { ok: true, sites: await VG.store.sites() }
    case 'tab_media': {
      if (typeof msg.tabId !== 'number') return { ok: false }
      return { ok: true, items: await VG.store.media(msg.tabId) }
    }
    case 'media_choice': {
      // A choice of an analysis the popup asked for (`voltget-media`).
      const c = msg.choice || {}
      if (typeof msg.tabId !== 'number' || typeof c.analysis_id !== 'string' || typeof c.option_id !== 'string') return { ok: false }
      return VG.videos.download(await VG.ext.tabs.get(msg.tabId), chosen(c))
    }
    case 'add': {
      if (!Array.isArray(msg.items) || typeof msg.tabId !== 'number') return { ok: false }
      let tab
      try {
        tab = await VG.ext.tabs.get(msg.tabId)
      } catch (_) {
        return { ok: false }
      }
      const storeId = VG.cookieStoreFor(tab)
      const seen = await VG.store.media(msg.tabId)
      const items = []
      for (const it of msg.items.slice(0, 200)) {
        if (!it || !VG.isHttp(it.url) || !['file', 'media_page', 'stream'].includes(it.kind)) continue
        const url = String(it.url).slice(0, 8192)
        // Media a frame loaded was that frame's request: its own document is
        // the initiator (SameSite) and the referrer, never the top page,
        // which would hand a cross-site frame's address the top site's
        // Strict cookies (audit run 3). Not known: neither. Matched by
        // resource as the grabber's are: a frame that re-signed its media
        // since the popup listed it is still that frame's (audit run 5).
        // SameSite is judged against the top page's site, so a frame
        // another site embeds gets none of its own site's Strict cookies.
        const id = VG.sources.identity(url)
        const m = seen.find((x) => x.url === url) || (id ? seen.find((x) => VG.sources.identity(x.url) === id) : undefined)
        const from = !m ? null : m.frameId !== 0 ? (VG.isHttp(m.doc) ? m.doc : null) : VG.isHttp(tab.url) ? tab.url : null
        items.push({
          url,
          kind: it.kind,
          quality: quality(it.quality),
          referrer: from,
          cookies: await VG.cookiesFor(url, storeId, VG.siteForCookies(from, tab.url))
        })
      }
      if (!items.length) return { ok: false, reason: 'nothing_valid' }
      const added = await VG.actions.add(items, { private: !!tab.incognito })
      const taken = VG.actions.accepted(items, added)
      await VG.store.markSent(taken)
      // Round 97 (B11): which addresses VoltGet took, so the popup can tell
      // a partial refusal from a full send.
      return Object.assign({}, added, { taken })
    }
  }
  return { ok: false }
}

VG.ext.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  handleMessage(msg, sender).then(sendResponse, () => sendResponse({ ok: false }))
  return true
})

// ── wiring ─────────────────────────────────────────────────────────────────

VG.ext.downloads.onCreated.addListener((item) => {
  VG.handoff.onCreated(item).catch(() => {})
})

VG.requests.install()
VG.media.install()
VG.menus.install()

VG.ext.runtime.onInstalled.addListener(() => {
  VG.store.migrateLegacy().catch(() => {})
})

// Every start of the worker finishes handoffs a previous run left half-done.
VG.handoff.reconcile().catch(() => {})
