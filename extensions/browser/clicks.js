// SPDX-License-Identifier: AGPL-3.0-only
// VoltGet: one download, the user's way, whatever the capture rules say.
//
//   Alt + click a link          → VoltGet downloads it   (Force VoltGet)
//   Alt + Shift + click a link  → the browser downloads it (Bypass VoltGet)
//
// Only a click the user made counts (`isTrusted`): a script on the page can
// synthesise a click, not a trusted one. The link's address is all that is
// sent; the background checks it again and uses the same paths as the
// context menu's "Download with VoltGet" and the browser's own download,
// so VoltGet's own checks (plain HTTP, private windows) still apply.
'use strict'
;(() => {
  const ext = typeof globalThis.browser !== 'undefined' && globalThis.browser.runtime ? globalThis.browser : globalThis.chrome

  // Whether the user has the shortcuts on. Asked once; a change applies to
  // pages opened afterwards.
  let enabled = false
  try {
    ext.runtime.sendMessage({ type: 'clicks_settings' }, (r) => {
      enabled = !ext.runtime.lastError && !!(r && r.ok && r.enabled)
    })
  } catch (_) {}

  function linkOf(target) {
    const a = target && typeof target.closest === 'function' ? target.closest('a[href]') : null
    if (!a) return null
    const href = String(a.href || '')
    return /^https?:/i.test(href) ? href : null
  }

  addEventListener(
    'click',
    (e) => {
      if (!enabled || !e.isTrusted || e.button !== 0 || !e.altKey || e.ctrlKey || e.metaKey) return
      const url = linkOf(e.target)
      if (!url) return
      // Taken over: neither the page nor the browser's own Alt+click acts on it.
      e.preventDefault()
      e.stopImmediatePropagation()
      try {
        ext.runtime.sendMessage({ type: 'modifier_click', url: url.slice(0, 8192), bypass: e.shiftKey }, () => void ext.runtime.lastError)
      } catch (_) {}
    },
    true
  )
})()
