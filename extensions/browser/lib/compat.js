// SPDX-License-Identifier: AGPL-3.0-only
// VoltGet extension — the small compatibility layer shared by every script.
//
// Chrome, Edge and Brave run the background as an MV3 service worker; Firefox
// runs it as an event page with `browser.*` promises. Everything browser-
// specific lives here, so the rest of the code is written once. Anything that
// differs by browser is named, documented and kept to this file.
'use strict'

var VG = globalThis.VG || (globalThis.VG = {})

VG.ext = typeof globalThis.browser !== 'undefined' && globalThis.browser.runtime ? globalThis.browser : globalThis.chrome
VG.HOST = 'com.voltget.native'
VG.VERSION = VG.ext.runtime.getManifest().version

/** Which browser this is. Brave and Edge are Chromium but validated separately. */
VG.detectBrowser = async function detectBrowser() {
  const ext = VG.ext
  if (typeof ext.runtime.getBrowserInfo === 'function') {
    try {
      const info = await ext.runtime.getBrowserInfo()
      if (/firefox/i.test(info.name)) return { browser: 'firefox', version: String(info.version).slice(0, 32) }
    } catch (_) {}
  }
  const nav = globalThis.navigator || {}
  const version = (/Chrome\/([\d.]+)/.exec(nav.userAgent || '') || [])[1] || ''
  try {
    if (nav.brave && typeof nav.brave.isBrave === 'function' && (await nav.brave.isBrave())) {
      return { browser: 'brave', version: version.slice(0, 32) }
    }
  } catch (_) {}
  const brands = (nav.userAgentData && nav.userAgentData.brands) || []
  if (brands.some((b) => /Microsoft Edge/i.test(b.brand)) || /Edg\//.test(nav.userAgent || '')) {
    return { browser: 'edge', version: version.slice(0, 32) }
  }
  // Opera names itself in the user agent (OPR/) and its brands; Vivaldi only
  // in its brands, and not in every version: an unrecognised Vivaldi is
  // reported as another Chromium browser, which works the same.
  if (brands.some((b) => /^Opera/i.test(b.brand)) || /\bOPR\//.test(nav.userAgent || '')) {
    return { browser: 'opera', version: version.slice(0, 32) }
  }
  if (brands.some((b) => /Vivaldi/i.test(b.brand)) || /Vivaldi\//.test(nav.userAgent || '')) {
    return { browser: 'vivaldi', version: version.slice(0, 32) }
  }
  if (brands.some((b) => /Google Chrome/i.test(b.brand))) return { browser: 'chrome', version: version.slice(0, 32) }
  return { browser: 'other_chromium', version: version.slice(0, 32) }
}

VG.isFirefox = function isFirefox() {
  return typeof VG.ext.runtime.getBrowserInfo === 'function'
}

/**
 * Whether pausing a browser download while it is handed over is safe.
 *
 * Chromium resumes any paused download (restarting it if the server cannot
 * serve a range). Firefox implements pause as a cancel that keeps partial
 * data only when the server supports ranges and bytes have arrived; otherwise
 * the download is cancelled for good (`interrupted`, not `paused`, not
 * resumable). Pausing there would lose the user's download whenever VoltGet
 * then refuses it or is not running, so in Firefox the browser keeps
 * receiving until VoltGet has accepted, and only then is it cancelled.
 */
VG.pauseDuringHandoff = function pauseDuringHandoff() {
  return !VG.isFirefox()
}

/**
 * The cookie store a download or tab belongs to.
 *
 * Firefox reports it directly (`cookieStoreId`, which also separates
 * containers). Chromium does not; its stores are "0" for the regular profile
 * and "1" for the incognito session of the same profile. Never falling back to
 * the default store for a private download is what keeps incognito cookies
 * out of normal downloads and the other way round.
 */
VG.cookieStoreFor = function cookieStoreFor(item) {
  if (item && typeof item.cookieStoreId === 'string') return item.cookieStoreId
  return item && item.incognito ? '1' : '0'
}

/**
 * Whether a request to `url` started from `initiator` counts as same-site for
 * SameSite=Strict cookies. Deliberately narrower than the browser's
 * registrable-domain rule (no public suffix list here): same scheme, and the
 * same host or one a subdomain of the other. Narrower only ever withholds a
 * Strict cookie; it never sends one the browser would not.
 */
/**
 * The initiator a frame's requests are judged by for SameSite cookies: the
 * frame's own document (`frameDoc`) when it is the top page or of the top
 * page's site (`topUrl`), else none. SameSite is judged against the whole
 * frame chain up to the top-level site, so the browser sends a request of a
 * frame from another site than the top page no Strict cookie, whichever
 * site it asks (audit run 5). `null`: no Strict cookie.
 */
VG.siteForCookies = function siteForCookies(frameDoc, topUrl) {
  if (!VG.isHttp(frameDoc) || !VG.isHttp(topUrl)) return null
  return VG.sameSite(frameDoc, topUrl) ? frameDoc : null
}

VG.sameSite = function sameSite(url, initiator) {
  let a, b
  try {
    a = new URL(url)
    b = new URL(initiator)
  } catch (_) {
    return false
  }
  if (a.protocol !== b.protocol) return false
  const x = a.hostname
  const y = b.hostname
  return x === y || x.endsWith('.' + y) || y.endsWith('.' + x)
}

/**
 * Cookies for exactly `url`, from exactly one store, in the protocol shape.
 *
 * `initiator` is the page the request came from (referrer or tab). A page can
 * start a download of, or offer a video from, any site; the browser then sends
 * that site's Strict cookies only if the page is same-site. VoltGet repeats the
 * request, so it must not send more than the browser would: Strict cookies are
 * dropped unless the initiator is known and same-site.
 *
 * With `partitioned` (VoltGet takes them: feature `partitioned_cookies`), the
 * URL's partitioned cookies (CHIPS) are added too, but only those the browser
 * keeps under the initiating page's own top-level site: it would send no
 * other partition's cookie on that page's behalf (ENG-040). Each carries its
 * partition, and VoltGet checks it again against the page.
 */
VG.cookiesFor = async function cookiesFor(url, storeId, initiator, partitioned) {
  try {
    const all = await VG.ext.cookies.getAll({ url, storeId })
    const strictAllowed = VG.isHttp(initiator) && VG.sameSite(url, initiator)
    const shape = (c) => ({
      name: c.name,
      value: c.value,
      domain: c.domain,
      path: c.path || '/',
      secure: !!c.secure,
      host_only: !!c.hostOnly
    })
    // Round 97 (B9): VoltGet refuses a whole handoff over one cookie it
    // cannot send as a header (a PHP array name such as `cart[id]`) or a
    // jar over 16 KiB; such a cookie is left out here instead, so a site
    // that sets one is not lost to VoltGet for good.
    const enc = new TextEncoder()
    let headerBytes = 0
    const fits = (c) => {
      const name = String(c.name || '')
      const value = String(c.value || '')
      const nameBytes = enc.encode(name).length
      const valueBytes = enc.encode(value).length
      if (!nameBytes || nameBytes > 256 || !/^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/.test(name)) return false
      if (valueBytes > 4096 || /[\x00-\x1f\x7f;]/.test(value)) return false
      if (headerBytes + nameBytes + valueBytes + 3 > 16 * 1024) return false
      headerBytes += nameBytes + valueBytes + 3
      return true
    }
    const out = all.filter((c) => (strictAllowed || c.sameSite !== 'strict') && fits(c)).slice(0, 64).map(shape)
    if (partitioned && VG.isHttp(initiator)) {
      let parts = []
      try {
        // `{}`: every partition; filtered to the page's own below.
        parts = await VG.ext.cookies.getAll({ url, storeId, partitionKey: {} })
      } catch (_) {
        // A browser without partitioned cookies.
        parts = []
      }
      for (const c of parts) {
        const site = c.partitionKey && c.partitionKey.topLevelSite
        if (typeof site !== 'string' || !VG.sameSite(site, initiator)) continue
        if (!strictAllowed && c.sameSite === 'strict') continue
        if (out.length >= 64) break
        if (!fits(c)) continue
        out.push(Object.assign(shape(c), { partition: site }))
      }
    }
    return out
  } catch (_) {
    // A store the extension may not read (incognito not allowed): send none.
    return []
  }
}

/** This browser's User-Agent, when it is a plain header value. */
VG.userAgent = function userAgent() {
  const ua = String((globalThis.navigator && globalThis.navigator.userAgent) || '')
  return ua && ua.length <= 512 && /^[\x20-\x7e]+$/.test(ua) ? ua : undefined
}

VG.hostOf = function hostOf(url) {
  try {
    return new URL(url).hostname
  } catch (_) {
    return ''
  }
}

VG.isHttp = function isHttp(url) {
  return typeof url === 'string' && /^https?:\/\//i.test(url)
}

VG.uuid = function uuid() {
  return crypto.randomUUID()
}
