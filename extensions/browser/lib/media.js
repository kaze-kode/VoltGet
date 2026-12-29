// SPDX-License-Identifier: AGPL-3.0-only
// VoltGet extension — media detection.
//
// Watches responses (read-only webRequest) for HLS playlists, DASH manifests
// and direct audio/video files, including players that only expose a blob:
// URL to the page. Results are kept per tab in storage.session: they survive
// the service worker stopping, and they are never written to disk, which also
// keeps private-window media out of persistent storage.
'use strict'

var VG = globalThis.VG || (globalThis.VG = {})

VG.media = (() => {
  const ext = VG.ext
  const MAX_PER_TAB = 30

  const HLS_TYPE = /^(application\/(vnd\.apple\.mpegurl(\.audio)?|(x-)?mpegurl)|audio\/(x-)?mpegurl|video\/(x-)?mpegurl)\b/i
  const DASH_TYPE = /^(application\/dash\+xml|video\/vnd\.mpeg\.dash\.mpd)\b/i
  const HLS_PATH = /\.m3u8(\?|$)/i
  const DASH_PATH = /\.mpd(\?|$)/i
  // A manifest whose address says so elsewhere than at the end of its path
  // (`manifest(format=m3u8-cmaf)`, `/playlist?type=m3u8`), served under a type
  // that says nothing. VoltGet reads it and decides by what is in it.
  const HLS_HINT = /[=/.]m3u8([^a-z0-9]|$)/i
  const DASH_HINT = /[=/.]mpd([^a-z0-9]|$)/i
  const SAYS_NOTHING_TYPE = /^$|^(text\/plain|application\/(octet-stream|x-octet-stream|binary)|binary\/octet-stream)$/i
  const DIRECT_PATH = /\.(mp4|m4v|webm|mkv|mov|mp3|m4a|flac|ogg|oga|opus|wav)(\?|$)/i
  // Fragments of a stream, not something a user wants on its own.
  const SEGMENT_PATH = /\.(ts|m4s|cmfv|cmfa|aac)(\?|$)|[/_-](seg|segment|chunk|frag)[-_]?\d+|\/range\/\d+-\d+/i
  // A byte range of one track asked for in the address (Vimeo's
  // `/range/…` and `?range=`, YouTube's `&range=`): a piece, never the file.
  const RANGE_QUERY = /[?&](range|bytes)=\d+-\d*(&|$)/i
  // What a server says is not media, whatever loaded it.
  const NOT_MEDIA_TYPE = /^(text\/|application\/(json|xml|xhtml\+xml|javascript|x-javascript)\b|image\/)/i
  // A series of numbered pieces (DASH `…_17.m4v`, `seg-3.mp4`) is a stream's
  // segments, not files: at the third piece of one series in a tab (the second
  // when the tab already loaded a manifest), each no bigger than this.
  const SERIES_PIECE_MAX = 16 * 1024 * 1024
  // Manifests are what an analysis needs: kept when the list is trimmed.
  const MAX_MANIFESTS = 10

  function header(headers, name) {
    const h = (headers || []).find((x) => x.name && x.name.toLowerCase() === name)
    return h ? String(h.value || '') : ''
  }

  function sizeOf(headers, status) {
    const range = /\/(\d+)\s*$/.exec(header(headers, 'content-range'))
    if (range) return Number(range[1])
    const len = Number(header(headers, 'content-length'))
    return status === 200 && len > 0 ? len : null
  }

  /** 'hls' | 'dash' | 'video' | 'audio' | null */
  function classify(url, mime, requestType) {
    let path
    try {
      path = new URL(url).pathname
    } catch (_) {
      return null
    }
    if (HLS_TYPE.test(mime) || HLS_PATH.test(path)) return 'hls'
    if (DASH_TYPE.test(mime) || DASH_PATH.test(path)) return 'dash'
    if (SEGMENT_PATH.test(path) || RANGE_QUERY.test(String(url).split('#')[0])) return null
    if (SAYS_NOTHING_TYPE.test(mime) && (requestType === 'xmlhttprequest' || requestType === 'other')) {
      const whole = String(url).split('#')[0]
      if (HLS_HINT.test(whole)) return 'hls'
      if (DASH_HINT.test(whole)) return 'dash'
    }
    // The server says it is a page, data or a picture: not media, whatever
    // its address ends in (an HTML redirect or error page at `….mp4`).
    if (NOT_MEDIA_TYPE.test(mime)) return null
    if (/^video\//i.test(mime)) return 'video'
    if (/^audio\//i.test(mime)) return 'audio'
    if (DIRECT_PATH.test(path)) return /\.(mp3|m4a|flac|ogg|oga|opus|wav)(\?|$)/i.test(path) ? 'audio' : 'video'
    // Loaded by a <video> or <audio> element: media, whatever the server
    // calls it, unless the server says plainly it is not (an HTML error or
    // redirect page, JSON, XML, text).
    if (requestType === 'media' && !NOT_MEDIA_TYPE.test(mime)) return 'video'
    return null
  }

  /**
   * The address of a numbered piece with its number taken out:
   * `…/bbb_1080_8000k_17.m4v` → `host/…/bbb_1080_8000k_#.m4v`. Null when the
   * file name has no number. Two such pieces of one series are the same
   * template; a real file with a number in its name has no siblings loaded
   * one after another by the same player.
   */
  function templateOf(url) {
    try {
      const u = new URL(url)
      const i = u.pathname.lastIndexOf('/')
      const file = u.pathname.slice(i + 1)
      // The number is the last one before the extension (`.m4v` has a digit too).
      const dot = file.lastIndexOf('.')
      const stem = dot > 0 ? file.slice(0, dot) : file
      if (!/\d/.test(stem)) return null
      return u.host + u.pathname.slice(0, i + 1) + stem.replace(/\d+(?=\D*$)/, '#') + (dot > 0 ? file.slice(dot) : '')
    } catch (_) {
      return null
    }
  }

  // Serialise updates per tab: two responses arriving together must not
  // read-modify-write the same list and drop one of them.
  const chains = new Map()
  // The address each tab last showed, to see single-page navigation.
  const lastUrl = new Map()

  function forget(tabId) {
    withTab(tabId, () => VG.store.clearMedia(tabId)).catch(() => {})
    if (VG.videos) VG.videos.forget(tabId)
  }

  function originOf(u) {
    try {
      return VG.isHttp(u) ? new URL(u).origin : ''
    } catch (_) {
      return ''
    }
  }

  // How long before the page's address changed a player may have asked for
  // the next video's media already.
  const AHEAD_MS = 3000

  /**
   * The page changed its own address (no new document). What was loaded
   * before belongs to the last view and is no longer listed, but not thrown
   * away: the same video may play on under the new address, and its reading
   * (lib/videos.js `pick`) can tell.
   */
  function leave(tabId, before, address) {
    withTab(tabId, async () => {
      let list = await VG.store.mediaRaw(tabId)
      const now = Date.now()
      const here = originOf(address)
      if (originOf(before) !== here) {
        // Another site, however it got there (a page kept or cached by the
        // browser gives no answer to see): nothing of the last one stays.
        list = list.filter((m) => !m.series && now - m.at <= AHEAD_MS && (originOf(m.doc) === here || m.url.split('#')[0] === address))
      }
      for (const m of list) if (!m.series && now - m.at > AHEAD_MS) m.past = true
      await VG.store.setMedia(tabId, list)
    }).catch(() => {})
    if (VG.videos) VG.videos.forget(tabId)
  }

  // What a browser shows in the tab; anything else a navigation gets is
  // saved as a file, and the page it was clicked on stays.
  const SHOWN_TYPE = /^$|^(text|image|video|audio|multipart)\/|^application\/(xhtml\+xml|xml|json|pdf|javascript|x-javascript|vnd\.apple\.mpegurl|x-mpegurl|dash\+xml)\b/i

  /** Whether this answer to a navigation replaces the tab's page. */
  function replacesPage(details) {
    const s = details.statusCode || 200
    if ((s >= 300 && s < 400) || s === 204 || s === 205) return false
    if (/^\s*attachment\b/i.test(header(details.responseHeaders, 'content-disposition'))) return false
    return SHOWN_TYPE.test(header(details.responseHeaders, 'content-type').split(';')[0].trim())
  }

  // Requests of no tab: a page's service worker fetching for its player.
  const NO_TAB = -1
  const NO_TAB_LIFE_MS = 10 * 60 * 1000

  /** Never while a private window is open: whose request it is cannot be told. */
  async function mayKeepTabless(details) {
    if (![details.documentUrl, details.initiator].some((d) => VG.isHttp(d))) return false
    if (details.incognito === true) return false
    if (details.incognito === false) return true
    try {
      return !(await ext.windows.getAll()).some((w) => w.incognito)
    } catch (_) {
      return false
    }
  }

  function withTab(tabId, fn) {
    const next = (chains.get(tabId) || Promise.resolve()).then(fn, fn)
    chains.set(tabId, next.catch(() => {}))
    return next
  }

  async function record(details) {
    if (!VG.isHttp(details.url)) return
    // An error, or a redirect (the media is the request it leads to).
    if (details.statusCode && (details.statusCode >= 400 || (details.statusCode >= 300 && details.statusCode < 400))) return
    const mime = header(details.responseHeaders, 'content-type').split(';')[0].trim()
    const kind = classify(details.url, mime, details.type)
    if (!kind) return
    const size = sizeOf(details.responseHeaders, details.statusCode)
    // A tiny "video" response is a probe or a fragment, not a file.
    if ((kind === 'video' || kind === 'audio') && size !== null && size < 64 * 1024) return
    const tabId = details.tabId < 0 ? NO_TAB : details.tabId
    if (tabId === NO_TAB && !((kind === 'hls' || kind === 'dash') && (await mayKeepTabless(details)))) return

    // Signed or expiring: shown as such, and never shown in full (popup).
    // Flags only; the URL itself stays in memory-backed storage.session.
    const { signed, expiring, expiresAt } = VG.sources.analyse(details.url)
    const id = VG.sources.identity(details.url)
    const doc = [details.documentUrl, details.initiator].find((d) => VG.isHttp(d))
    // Of no tab: whose it is (a Firefox container's), for `pick` to compare.
    const store = tabId === NO_TAB && typeof details.cookieStoreId === 'string' ? details.cookieStoreId : undefined
    const tpl = kind === 'video' || kind === 'audio' ? templateOf(details.url) : null
    await withTab(tabId, async () => {
      let list = await VG.store.mediaRaw(tabId)
      if (tabId === NO_TAB) list = list.filter((m) => Date.now() - m.at < NO_TAB_LIFE_MS)
      // The same resource fetched again under a fresh signature is one entry
      // with the newest URL, not a second one: players re-sign manifests.
      // Only within one frame, so a frame never inherits another's URL.
      const existing = list.find((m) => m.store === store && (m.url === details.url || (m.frameId === details.frameId && id && VG.sources.identity(m.url) === id)))
      if (!existing && tpl && (size === null || size <= SERIES_PIECE_MAX)) {
        // A stream's numbered segments: the series is dropped, and so is
        // every later piece of it (`series` stays on the tab's list).
        const series = list.filter((m) => m.tpl === tpl && m.frameId === details.frameId)
        if (series.some((m) => m.series)) return
        // This frame's own manifest: another frame's player (an ad's) says
        // nothing about this frame's numbered files (audit run 5).
        const manifest = list.some((m) => m.frameId === details.frameId && (m.kind === 'hls' || m.kind === 'dash'))
        if (series.length + 1 >= (manifest ? 2 : 3)) {
          list = list.filter((m) => !(m.tpl === tpl && m.frameId === details.frameId))
          list.push({ url: '', kind: 'segments', tpl, frameId: details.frameId, series: true, at: 0 })
          await VG.store.setMedia(tabId, trim(list))
          return
        }
      }
      if (existing) {
        if (size && !existing.size) existing.size = size
        if (existing.url !== details.url) existing.renewed = (existing.renewed || 0) + 1
        Object.assign(existing, { url: details.url, signed, expiring, expiresAt, at: Date.now() })
        // Asked for again in this page view: it is this one's too.
        delete existing.past
        if (existing.frameId === details.frameId && doc) existing.doc = String(doc).slice(0, 2048)
      } else {
        // frameId: a frame's content script is only ever shown its own media,
        // never URLs (often signed) that a cross-origin frame loaded.
        // doc: the document that asked for it (Firefox's documentUrl,
        // Chromium's initiator origin). A frame's request is that frame's,
        // and its cookies are chosen for it, not for the top page.
        const entry = { url: details.url, kind, mime: mime.slice(0, 80), size, frameId: details.frameId, doc: doc ? String(doc).slice(0, 2048) : undefined, signed, expiring, expiresAt, at: Date.now() }
        if (store) entry.store = store
        if (tpl) entry.tpl = tpl
        list.unshift(entry)
      }
      await VG.store.setMedia(tabId, trim(list))
    })
  }

  /**
   * Newest first, at most MAX_PER_TAB media, keeping the newest manifests
   * (what an analysis reads) even when a player has fetched many files
   * since, and the markers of segment series (no URL, never offered).
   */
  function trim(list) {
    const real = list.filter((m) => !m.series).sort((a, b) => b.at - a.at)
    const manifests = real.filter((m) => m.kind === 'hls' || m.kind === 'dash').slice(0, MAX_MANIFESTS)
    const others = real.filter((m) => !manifests.includes(m)).slice(0, MAX_PER_TAB - manifests.length)
    const kept = [...manifests, ...others].sort((a, b) => b.at - a.at)
    const markers = list.filter((m) => m.series).slice(-20)
    return [...kept, ...markers]
  }

  function install() {
    try {
      ext.webRequest.onHeadersReceived.addListener(
        (details) => {
          // A new top-level document means the old page's media is gone. Only
          // its answer says there is one: a link that downloads, or leads
          // nowhere, leaves the page and its player as they are.
          if (details.type === 'main_frame' && details.tabId >= 0) {
            if (!replacesPage(details)) return
            forget(details.tabId)
          }
          record(details).catch(() => {})
        },
        // A file or manifest opened by itself, in the tab or in a frame, too.
        { urls: ['http://*/*', 'https://*/*'], types: ['media', 'xmlhttprequest', 'other', 'object', 'main_frame', 'sub_frame'] },
        ['responseHeaders']
      )
    } catch (_) {
      // webRequest unavailable (Firefox before host access is granted).
    }
    // A single-page app changes its address without loading a document
    // (YouTube's next video): what the last page view played is not this
    // one's, so it is forgotten too. Host access gives tabs.onUpdated the URL;
    // no extra permission.
    // Round 97 (B10): the address is kept in storage.session as well, so the
    // first navigation after the worker restarted is still seen as one.
    ext.tabs.onUpdated.addListener(async (tabId, changeInfo) => {
      if (typeof changeInfo.url !== 'string') return
      const now = changeInfo.url.split('#')[0]
      const key = 'tabUrl:' + tabId
      let before = lastUrl.get(tabId)
      lastUrl.set(tabId, now)
      if (before === undefined) {
        try {
          before = (await ext.storage.session.get(key))[key]
        } catch (_) {}
      }
      ext.storage.session.set({ [key]: now }).catch(() => {})
      if (typeof before === 'string' && before !== now) leave(tabId, before, now)
    })
    ext.tabs.onRemoved.addListener((tabId) => {
      withTab(tabId, () => VG.store.clearMedia(tabId)).catch(() => {})
      chains.delete(tabId)
      lastUrl.delete(tabId)
      Promise.resolve(ext.storage.session.remove('tabUrl:' + tabId)).catch(() => {})
      if (VG.videos) VG.videos.forget(tabId)
    })
  }

  // `record` is exported for the unit tests (extensions/tests), which drive it
  // with webRequest-shaped details.
  return { install, classify, record, templateOf }
})()
