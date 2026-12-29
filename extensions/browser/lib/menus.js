// SPDX-License-Identifier: AGPL-3.0-only
// VoltGet extension — context menu ("Download with VoltGet").
'use strict'

var VG = globalThis.VG || (globalThis.VG = {})

VG.menus = (() => {
  const ext = VG.ext
  const MENU_ID = 'voltget-download'
  const ALL_ID = 'voltget-download-all'
  /** The id of the old "Download with the browser" item (round 93: gone; the
   *  browser's own "Save link as…" and Alt+Shift+click remain). A click on a
   *  stale one is still the browser's, never VoltGet's. */
  const OLD_BROWSER_ID = 'voltget-browser-download'
  /** Links one "all links" review carries: what the app takes with
   *  `review_many`, else an add's limit; and their addresses' total size,
   *  inside one native message (1 MiB) with room to spare. */
  const ALL_LINKS = 1000
  const ALL_LINKS_OLD_APP = 200
  const ALL_LINK_BYTES = 512 * 1024
  const URL_IN_TEXT = /https?:\/\/[^\s"'<>]+/gi
  const say = (key, fallback) => {
    try {
      return ext.i18n.getMessage(key) || fallback
    } catch (_) {
      return fallback
    }
  }

  function create() {
    // Promise form works in Chromium MV3 and in Firefox's `browser` namespace.
    Promise.resolve(ext.contextMenus.removeAll())
      .then(() =>
        ext.contextMenus.create({
          id: MENU_ID,
          title: say('menuDownloadWithVoltGet', 'Download with VoltGet'),
          contexts: ['link', 'image', 'video', 'audio', 'selection', 'page']
        })
      )
      .then(() =>
        // Every link the page holds, to choose from in VoltGet (ENG-085).
        ext.contextMenus.create({
          id: ALL_ID,
          title: say('menuDownloadAllLinks', 'Download all links with VoltGet'),
          contexts: ['page', 'frame']
        })
      )
      .catch(() => {})
  }

  function urlsFrom(info) {
    let urls = []
    if (info.linkUrl) urls = [info.linkUrl]
    else if (info.srcUrl) urls = [info.srcUrl]
    else if (info.selectionText) urls = String(info.selectionText).match(URL_IN_TEXT) || []
    else if (info.pageUrl) urls = [info.pageUrl]
    return [...new Set(urls.filter(VG.isHttp))].slice(0, 200)
  }

  /**
   * Runs in the page (injected on demand): the links inside the user's
   * selection, including ones whose text is not their address. Only what the
   * page already holds; nothing is fetched or followed.
   */
  function linksInSelection() {
    const sel = globalThis.getSelection && getSelection()
    const out = []
    if (!sel || sel.rangeCount === 0 || sel.isCollapsed) return out
    for (const a of document.querySelectorAll('a[href]')) {
      if (out.length >= 200) break
      if (sel.containsNode(a, true) && /^https?:/i.test(a.href)) out.push(a.href)
    }
    return out
  }

  /**
   * Runs in the page (injected on demand): every link the page already
   * holds (`<a href>`, `<area href>`), in page order, once each. Nothing is
   * fetched, followed or opened: this is what the page shows, not a crawl.
   */
  function linksOnPage(most) {
    const out = []
    const seen = new Set()
    for (const a of document.links) {
      if (out.length >= most) break
      const href = String(a.href || '').split('#')[0]
      if (!/^(https?|ftp):/i.test(href) || seen.has(href)) continue
      seen.add(href)
      out.push(href)
    }
    return out
  }

  /** The page's links, within what one review may carry. */
  async function pageLinks(info, tab, most) {
    if (!tab || typeof tab.id !== 'number') return []
    try {
      const target = { tabId: tab.id }
      if (typeof info.frameId === 'number') target.frameIds = [info.frameId]
      const [res] = await ext.scripting.executeScript({ target, func: linksOnPage, args: [most] })
      const found = Array.isArray(res && res.result) ? res.result.filter((u) => typeof u === 'string' && (VG.isHttp(u) || /^ftp:/i.test(u))) : []
      const out = []
      let bytes = 0
      for (const u of new Set(found)) {
        bytes += u.length
        if (out.length >= most || bytes > ALL_LINK_BYTES) break
        out.push(u)
      }
      return out
    } catch (_) {
      // A page the browser does not let extensions script.
      return []
    }
  }

  /**
   * "Download all links with VoltGet": the page's links go to VoltGet's
   * Batch window to choose from; nothing is created until the user does.
   * Cookies are not read for them: a link chosen there is fetched as a
   * pasted one is.
   */
  async function allLinks(info, tab) {
    const most = (await VG.native.supports('review_many')) ? ALL_LINKS : ALL_LINKS_OLD_APP
    const urls = await pageLinks(info, tab, most)
    if (!urls.length) return
    const page = (VG.isHttp(info.frameUrl) && info.frameUrl) || (VG.isHttp(tab && tab.url) ? tab.url : VG.isHttp(info.pageUrl) ? info.pageUrl : null)
    const items = urls.map((url) => ({ url, kind: 'file', referrer: page, cookies: [] }))
    await VG.actions.add(items, { private: !!(tab && tab.incognito), review: true })
  }

  async function selectedLinks(info, tab) {
    if (!tab || typeof tab.id !== 'number') return []
    try {
      const target = { tabId: tab.id }
      if (typeof info.frameId === 'number') target.frameIds = [info.frameId]
      const [res] = await ext.scripting.executeScript({ target, func: linksInSelection })
      return Array.isArray(res && res.result) ? res.result.filter((u) => typeof u === 'string') : []
    } catch (_) {
      // A page the browser does not let extensions script: the text alone.
      return []
    }
  }

  /**
   * Download in the browser, marked so capture leaves it alone (handoff.js).
   * Round 97 (B5): in Firefox it stays in the tab's own session: a private
   * window's link in private browsing, a container tab's in its container
   * (Chromium has no such option; it uses the extension's own context).
   */
  async function inBrowser(url, tab) {
    await VG.store.markOwn(url)
    const opts = { url }
    if (VG.isFirefox() && tab) {
      if (tab.incognito) opts.incognito = true
      else if (typeof tab.cookieStoreId === 'string' && tab.cookieStoreId && tab.cookieStoreId !== 'firefox-default') opts.cookieStoreId = tab.cookieStoreId
    }
    await Promise.resolve(ext.downloads.download(opts)).catch(() => {})
  }

  /** A notice in the page the user right-clicked (the video tab shows it). */
  function notify(tab, frameId, state, reason, code) {
    try {
      ext.tabs.sendMessage(tab.id, { type: 'voltget_notice', state, reason, code }, typeof frameId === 'number' ? { frameId } : undefined)
    } catch (_) {}
  }

  /**
   * A right-click on a video (or on a video site's page): what it plays,
   * read by VoltGet, and its recommended choice (the best quality) started at
   * once, as a browser download is (round 93); the person picks another
   * quality from the video tab's arrow. `true` when handled (sent, or
   * explained in the page).
   */
  async function videoChoice(info, tab) {
    if (!tab || typeof tab.id !== 'number') return false
    const frameId = typeof info.frameId === 'number' ? info.frameId : 0
    const pageUrl = (VG.isHttp(info.frameUrl) && info.frameUrl) || info.pageUrl
    if (!VG.isHttp(pageUrl)) return false
    // The right-clicked video's own file, when the frame loaded it: its
    // recommended choice starts at once, so it must be that video's, never
    // another player's on the page (audit run 5). `blob:` sources give none.
    const prefer = VG.isHttp(info.srcUrl) ? String(info.srcUrl).slice(0, 8192) : undefined
    const r = await VG.videos.analyze(tab, frameId, pageUrl, frameId === 0 ? tab.title : '', { prefer })
    if (!r.ok) {
      if (r.state === 'update_voltget') return false
      notify(tab, frameId, r.state, r.reason, r.code)
      return true
    }
    const a = r.analysis
    const pick = (a.video || []).find((o) => o.recommended) || (a.video || [])[0] || (a.audio || [])[0]
    if (!pick || (a.state !== 'ready' && a.state !== 'live')) {
      // A plain media address still goes as a file; anything else is explained.
      if (VG.isHttp(info.srcUrl)) return false
      notify(tab, frameId, a.state, a.reason, a.code)
      return true
    }
    const sent = await VG.videos.download(tab, { analysis_id: a.analysis_id, option_id: pick.id, start: true })
    if (!sent.ok) notify(tab, frameId, sent.state, sent.reason)
    else notify(tab, frameId, sent.confirmation === 'started' ? 'started' : 'asking')
    return true
  }

  /**
   * `review`: the menu's item opens VoltGet's Add Download window to confirm
   * (Owner Override 05); Alt+click, the deliberate "VoltGet, now" shortcut,
   * adds as it always has.
   */
  async function onClicked(info, tab, { review = true } = {}) {
    if (info.menuItemId === OLD_BROWSER_ID) {
      if (VG.isHttp(info.linkUrl)) await inBrowser(info.linkUrl, tab)
      return
    }
    if (info.menuItemId === ALL_ID) return allLinks(info, tab)
    if (info.menuItemId !== MENU_ID) return
    const onMedia = info.mediaType === 'video' || info.mediaType === 'audio'
    const onVideoPage = !info.linkUrl && !info.srcUrl && !info.selectionText && VG.isHttp(info.pageUrl) && VG.mediaSites.isVideoPage(info.pageUrl)
    if ((onMedia || onVideoPage) && (await VG.native.supports('media_v2')) && (await videoChoice(info, tab))) return
    let urls = urlsFrom(info)
    if (!info.linkUrl && !info.srcUrl && info.selectionText) {
      urls = [...new Set([...(await selectedLinks(info, tab)).filter(VG.isHttp), ...urls])].slice(0, 200)
    }
    if (!urls.length) return
    const referrer = VG.isHttp(tab && tab.url) ? tab.url : VG.isHttp(info.pageUrl) ? info.pageUrl : null
    const storeId = VG.cookieStoreFor(tab)
    const isPage = !info.linkUrl && !info.srcUrl && !info.selectionText
    // A video site's page is not a file: it is read by the analysis above,
    // never added as a link.
    if (isPage && VG.mediaSites.isVideoPage(urls[0])) return
    const items = []
    for (const url of urls) {
      items.push({
        url,
        kind: 'file',
        referrer,
        cookies: await VG.cookiesFor(url, storeId, referrer)
      })
    }
    // The link itself (not the page it is on) goes to VoltGet's Add Download
    // window, to confirm there — a web page is said to be one before
    // anything is saved. Normal browser downloads are not touched by this.
    const result = await VG.actions.add(items, { private: !!(tab && tab.incognito), review })
    // Created in VoltGet (not only shown for review): the page's own
    // browser download of the same link, if it starts one, is not a second.
    if (!review) await VG.store.markSent(VG.actions.accepted(items, result))
    if (!result.ok && urls.length === 1 && !isPage) {
      // VoltGet unavailable: the browser downloads it instead, as before.
      await inBrowser(urls[0], tab)
    }
  }

  function install() {
    ext.runtime.onInstalled.addListener(create)
    if (ext.runtime.onStartup) ext.runtime.onStartup.addListener(create)
    try {
      ext.contextMenus.onClicked.addListener((info, tab) => {
        onClicked(info, tab).catch(() => {})
      })
    } catch (_) {}
  }

  /**
   * Force VoltGet for one link (Alt+click): the menu's own path, without
   * the review unless `review` (a link to another site, SEC-11).
   */
  function forceLink(url, pageUrl, tab, { review = false } = {}) {
    return onClicked({ menuItemId: MENU_ID, linkUrl: url, pageUrl }, tab, { review })
  }

  // onClicked is exported so the real-browser harness can drive a menu click;
  // native context menus cannot be clicked through the DevTools protocol.
  return { install, create, urlsFrom, onClicked, linksInSelection, linksOnPage, forceLink, inBrowser }
})()
