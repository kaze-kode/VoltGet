// SPDX-License-Identifier: AGPL-3.0-only
// VoltGet extension — which browser downloads go to VoltGet.
//
// Pure functions of the download and the stored settings, so the rules can be
// tested outside a browser (test-support/extension/policy.test.js) and read
// in one place. The app enforces its own rules again on everything it is
// sent; these only decide what the extension offers it.
'use strict'

var VG = globalThis.VG || (globalThis.VG = {})

VG.policy = (() => {
  const TYPE = /^[a-z0-9]{1,10}$/
  const MAX_TYPES = 64
  /** How long "let the browser download for a while" may last. */
  const MAX_SNOOZE_MS = 24 * 60 * 60 * 1000

  /** File types as the user writes them (`.zip`, `ZIP`, `*.zip`), cleaned. */
  function normTypes(list) {
    if (!Array.isArray(list)) return []
    const out = []
    for (const raw of list) {
      const t = String(raw).trim().toLowerCase().replace(/^\*?\./, '')
      if (TYPE.test(t) && !out.includes(t)) out.push(t)
      if (out.length >= MAX_TYPES) break
    }
    return out
  }

  /** A text field of types, separated by spaces, commas or semicolons. */
  function parseTypes(text) {
    return normTypes(String(text || '').split(/[\s,;]+/))
  }

  /** A site the user names (`example.com`, `https://Example.com/x`), as a host. */
  function normHost(text) {
    let s = String(text || '').trim().toLowerCase()
    if (/^[a-z][a-z0-9+.-]*:\/\//.test(s)) {
      try {
        s = new URL(s).hostname
      } catch (_) {
        return ''
      }
    }
    s = s.replace(/^\*\./, '').replace(/\.$/, '')
    return /^[a-z0-9-]+(\.[a-z0-9-]+)*$/.test(s) && s.length <= 253 ? s : ''
  }

  /** The file's type: from its name when the browser has one, else the URL path. */
  function typeOf(fileName, url) {
    let name = fileName || ''
    if (!name) {
      try {
        name = decodeURIComponent(new URL(url).pathname.split('/').pop() || '')
      } catch (_) {
        name = ''
      }
    }
    const dot = name.lastIndexOf('.')
    if (dot <= 0) return ''
    const t = name.slice(dot + 1).toLowerCase()
    return TYPE.test(t) ? t : ''
  }

  /**
   * The rule for a host: its own, else the nearest parent domain's. A rule on
   * `example.com` also covers `dl.example.com`, unless that has its own.
   */
  function siteRuleFor(sites, host) {
    if (!sites || typeof sites !== 'object' || !host) return undefined
    let h = String(host).toLowerCase()
    for (;;) {
      const v = sites[h]
      if (typeof v === 'boolean') return v
      const i = h.indexOf('.')
      if (i < 0) return undefined
      h = h.slice(i + 1)
    }
  }

  /**
   * Why a browser download stays with the browser, or null to hand it over.
   *
   *   snoozed  the user asked for a break ("let the browser download")
   *   site     a site rule says no
   *   off      capture is off and no site rule says yes
   *   private  a private window, and private capture is off
   *   small    smaller than the minimum, when the size is known
   *   type     the file type is ignored, or not one of "only these"
   */
  function decide(item, settings, sites, now, hostOf) {
    const url = item.finalUrl || item.url
    if (settings.snoozeUntil > now) return 'snoozed'
    const host = hostOf(item.referrer) || hostOf(url)
    const rule = siteRuleFor(sites, host)
    if (rule === false) return 'site'
    if (rule === undefined && !settings.capture) return 'off'
    if (item.incognito && !settings.capturePrivate) return 'private'
    if (settings.minBytes > 0 && item.totalBytes > 0 && item.totalBytes < settings.minBytes) return 'small'
    const type = typeOf(item.filename ? String(item.filename).split(/[\\/]/).pop() : '', url)
    const ignore = normTypes(settings.ignoreTypes)
    const only = normTypes(settings.onlyTypes)
    if (type && ignore.includes(type)) return 'type'
    if (only.length && !(type && only.includes(type))) return 'type'
    return null
  }

  /** A snooze end the store may keep: in the future, and not too far. */
  function clampSnooze(until, now) {
    const n = Number(until)
    if (!Number.isFinite(n) || n <= now) return 0
    return Math.min(n, now + MAX_SNOOZE_MS)
  }

  return { normTypes, parseTypes, normHost, typeOf, siteRuleFor, decide, clampSnooze, MAX_SNOOZE_MS }
})()
