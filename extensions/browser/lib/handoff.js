// SPDX-License-Identifier: AGPL-3.0-only
// VoltGet extension — durable handoff of browser downloads.
//
//   onCreated ─► record(stage=pausing) ─► pause* ─► record(stage=sent) ─► handoff
//     accepted  ─► record(stage=accepted) ─► cancel + erase ─► drop record
//     rejected / unauthorized / app unavailable ─► resume browser download ─► drop
//     no answer (timeout, port lost) ─► resend the SAME handoff id (idempotent)
//                 ─► still nothing ─► resume browser download, keep as "uncertain"
//
// * Not in Firefox, where pausing can cancel for good (see VG.pauseDuringHandoff).
//
// The browser download is never cancelled before VoltGet has answered
// `handoff_accepted`, which it only sends after the job is synced to disk.
// Every stage is written to storage.local before acting, so a service-worker
// stop, a browser crash or a VoltGet crash at any point is finished by
// `reconcile()` on the next start. Cookies are read fresh for each send and
// never stored in the record.
//
// Which address is sent (to a VoltGet that lists `observed`):
//
// * `url` is the address the browser was asked for, before any redirect:
//   the one VoltGet keeps, shows and resumes by. Where the bytes actually
//   came from (often a signed, expiring CDN link) goes in `observed`, which
//   VoltGet holds in memory only and never stores.
// * A download whose request was a form's POST (or any other non-GET) is
//   never handed over: VoltGet would repeat it as a GET. When a POST was
//   redirected to a GET, that GET is the repeatable request and is `url`.
// * An older VoltGet gets what it always got: the final address, no
//   `observed`.
'use strict'

var VG = globalThis.VG || (globalThis.VG = {})

VG.handoff = (() => {
  const ext = VG.ext
  const RECORD_TTL_MS = 24 * 60 * 60 * 1000
  const SEND_ATTEMPTS = 3

  /**
   * Settle a browser download call without letting it hold the handoff up.
   * Firefox's `downloads.resume()` resolves only when the download finishes,
   * so awaiting it stalled reconcile for every record behind it. The request
   * itself is made either way; only the wait is bounded.
   */
  function bounded(promise, ms = 3000) {
    return Promise.race([Promise.resolve(promise), new Promise((resolve) => setTimeout(resolve, ms))])
  }

  async function findItem(id) {
    try {
      const [item] = await ext.downloads.search({ id })
      return item || null
    } catch (_) {
      return null
    }
  }

  /**
   * A download paused (by us or anyone) that can carry on. Chromium reports it
   * as `in_progress` + `paused`; Firefox as `interrupted` + `paused` +
   * `canResume`. A cancelled download is never paused in either.
   */
  function isPaused(item) {
    if (!item.paused) return false
    return item.state === 'in_progress' || (item.state === 'interrupted' && item.canResume !== false)
  }

  function fileNameOf(item) {
    if (!item.filename) return null
    const name = item.filename.split(/[\\/]/).pop()
    return name && name.length <= 255 ? name : null
  }

  /** Should this browser download go to VoltGet at all? */
  async function wanted(item) {
    const url = item.finalUrl || item.url
    if (!VG.isHttp(url)) return false
    // Downloads this extension started itself ("Download with the browser",
    // the offline fallback): by the browser's word when it gives it, else by
    // the mark left just before starting it.
    if (item.byExtensionId && item.byExtensionId === ext.runtime.id) return false
    if (await VG.store.takeOwn([item.url, item.finalUrl].filter(Boolean))) return false
    if (item.state && item.state !== 'in_progress') return false
    // The bytes are the answer to a POST (or another non-GET): only the
    // browser can make that request; VoltGet must never repeat it as a GET.
    if (await VG.requests.methodOf(url)) return false
    if (!(await VG.store.token())) return false
    const settings = await VG.store.settings()
    const typed = settings.ignoreTypes.length > 0 || settings.onlyTypes.length > 0
    const named = typed && !item.filename ? await withFileName(item) : item
    return VG.policy.decide(named, settings, await VG.store.sites(), Date.now(), VG.hostOf) === null
  }

  /**
   * The item once the browser has chosen its file name. Chromium often has
   * none yet when a download is created, and a type rule needs one when the
   * address has no extension. Waits at most about a second and a half.
   */
  async function withFileName(item) {
    for (let i = 0; i < 6; i++) {
      await sleep(250)
      try {
        const [now] = await bounded(ext.downloads.search({ id: item.id }))
        if (now && now.filename) return Object.assign({}, item, { filename: now.filename })
      } catch (_) {
        break
      }
    }
    return item
  }

  /**
   * A browser download of a link the person sent to VoltGet a moment ago
   * (VG.store.markSent): VoltGet is already fetching it, so the browser's
   * copy is cancelled and erased instead of becoming a second transfer. Only
   * for a download capture would take anyway, and never one this extension
   * started itself.
   */
  async function duplicate(item) {
    if (!VG.isHttp(item.finalUrl || item.url)) return false
    if (item.byExtensionId && item.byExtensionId === ext.runtime.id) return false
    if (!(await VG.store.takeSent([item.url, item.finalUrl].filter(Boolean)))) return false
    try {
      await bounded(ext.downloads.cancel(item.id))
    } catch (_) {}
    try {
      await bounded(ext.downloads.erase({ id: item.id }))
    } catch (_) {}
    return true
  }

  async function onCreated(item) {
    try {
      if (!(await wanted(item))) return
      if (await duplicate(item)) return
    } catch (_) {
      return
    }
    const record = {
      handoffId: VG.uuid(),
      downloadId: item.id,
      stage: 'pausing',
      createdAt: Date.now(),
      private: !!item.incognito
    }
    await VG.store.putPending(record)
    record.pausedByUs = false
    if (VG.pauseDuringHandoff()) {
      try {
        await bounded(ext.downloads.pause(item.id))
        record.pausedByUs = true
      } catch (_) {
        // Not pausable yet (no response) or not resumable: the handoff still
        // goes ahead, the browser simply keeps receiving until it is cancelled.
      }
    }
    await send(record)
  }

  async function send(record) {
    const item = await findItem(record.downloadId)
    // Round 97 (B4): a download the browser already finished is not handed
    // over: VoltGet would start it only to delete it, or keep a duplicate.
    if (!item || item.state === 'complete') {
      await VG.store.dropPending(record.handoffId)
      return
    }
    const final = item.finalUrl || item.url
    const referrer = VG.isHttp(item.referrer) ? item.referrer : null
    const settings = await VG.store.settings()
    const store = VG.cookieStoreFor(item)
    const evidence = await VG.native.supports('observed')
    // With evidence: the address asked for, unless that was a POST
    // redirected to a GET (then the GET is the one that can be repeated).
    const url = evidence && VG.isHttp(item.url) && !(await VG.requests.methodOf(item.url)) ? item.url : final
    const body = {
      type: 'handoff',
      data: {
        handoff_id: record.handoffId,
        url,
        referrer,
        file_name: fileNameOf(item),
        mime: item.mime ? String(item.mime).slice(0, 127) : null,
        total_bytes: item.totalBytes > 0 ? item.totalBytes : null,
        private: !!item.incognito,
        cookies: await VG.cookiesFor(url, store, referrer, await VG.native.supports('partitioned_cookies'))
      }
    }
    if (evidence) {
      const observed = await observedFor(item, final, url, store, referrer)
      if (observed) body.data.observed = observed
    }
    if (await VG.native.supports('user_agent')) body.data.user_agent = VG.userAgent()
    record.stage = 'sent'
    await VG.store.putPending(record)

    for (let attempt = 1; attempt <= SEND_ATTEMPTS; attempt++) {
      let answer
      try {
        answer = await VG.native.request(body, { launch: settings.launchApp, timeoutMs: 25000 })
      } catch (_) {
        // Outcome unknown. The same handoff id makes a resend safe.
        await sleep(attempt * 1000)
        continue
      }
      switch (answer.type) {
        case 'handoff_accepted':
          return accepted(record)
        case 'unauthorized':
          await VG.native.handleUnauthorized(answer)
          return giveBack(record, 'VoltGet no longer recognises this browser')
        case 'handoff_rejected':
          return giveBack(record, answer.data && answer.data.message)
        default:
          // app_unavailable or a protocol error: definitely not accepted.
          return giveBack(record, answer.type)
      }
    }
    // No answer at all. Let the browser carry on, but remember the handoff:
    // if VoltGet did accept it, reconcile() releases VoltGet's copy.
    record.stage = 'uncertain'
    await VG.store.putPending(record)
    await resumeBrowser(record)
  }

  /** The resolver's bound on an evidence URL (validate::MAX_OBSERVED_URL_BYTES). */
  const MAX_OBSERVED_URL = 4096

  /**
   * What the browser fetched, as memory-only evidence for VoltGet: the final
   * address, that it was a GET, what came back. Cookies only when the final
   * address is on another origin than `url` (else they are the handoff's
   * own). Nothing when the final address could not be taken as evidence
   * (too long, not http/https): the handoff goes ahead without it.
   */
  async function observedFor(item, final, url, store, referrer) {
    if (!VG.isHttp(final) || final.length > MAX_OBSERVED_URL) return null
    let sameOrigin = false
    try {
      sameOrigin = new URL(final).origin === new URL(url).origin
    } catch (_) {}
    return {
      final_url: final,
      method: 'get',
      relation: 'download',
      mime: item.mime ? String(item.mime).slice(0, 127) : null,
      total_bytes: item.totalBytes > 0 ? item.totalBytes : null,
      cookies: sameOrigin ? [] : await VG.cookiesFor(final, store, referrer)
    }
  }

  async function accepted(record) {
    record.stage = 'accepted'
    await VG.store.putPending(record)
    try {
      await bounded(ext.downloads.cancel(record.downloadId))
    } catch (_) {}
    const item = await findItem(record.downloadId)
    if (item && item.state === 'complete') {
      // The browser finished first. Keep its file, drop VoltGet's copy.
      return release(record)
    }
    try {
      await bounded(ext.downloads.erase({ id: record.downloadId }))
    } catch (_) {}
    await VG.store.dropPending(record.handoffId)
    flashBadge('✓')
  }

  async function release(record) {
    record.stage = 'release_pending'
    await VG.store.putPending(record)
    try {
      const answer = await VG.native.request({ type: 'handoff_release', data: { handoff_id: record.handoffId } }, { timeoutMs: 10000 })
      if (answer.type === 'handoff_released' || answer.type === 'unauthorized') {
        await VG.store.dropPending(record.handoffId)
      }
    } catch (_) {
      // Kept; reconcile() tries again.
    }
  }

  async function resumeBrowser(record) {
    // `pausedByUs` is unknown when a crash came between recording the handoff
    // and recording the pause; then the download's own state decides, so it
    // is never left paused on a guess. A download we know we did not pause is
    // left as the user has it.
    if (record.pausedByUs === false) return
    const item = await findItem(record.downloadId)
    if (!item || !isPaused(item)) return
    try {
      await bounded(ext.downloads.resume(record.downloadId).catch(() => {}))
    } catch (_) {}
  }

  async function giveBack(record, _why) {
    await resumeBrowser(record)
    await VG.store.dropPending(record.handoffId)
  }

  /** Finish whatever a previous run left half-done. Runs once at a time. */
  let reconciling = null
  function reconcile() {
    if (!reconciling) reconciling = reconcileOnce().finally(() => (reconciling = null))
    return reconciling
  }

  async function reconcileOnce() {
    const pending = await VG.store.pending()
    for (const record of Object.values(pending)) {
      if (!record || typeof record.handoffId !== 'string') continue
      if (Date.now() - (record.createdAt || 0) > RECORD_TTL_MS) {
        await VG.store.dropPending(record.handoffId)
        continue
      }
      if (record.stage === 'accepted') {
        await accepted(record)
        continue
      }
      if (record.stage === 'release_pending') {
        await release(record)
        continue
      }
      // pausing / sent / uncertain: ask VoltGet what it knows.
      let known
      try {
        const answer = await VG.native.request({ type: 'handoff_status', data: { handoff_id: record.handoffId } }, { timeoutMs: 8000 })
        if (answer.type !== 'handoff_state') throw new Error(answer.type)
        known = answer.data.download_id
      } catch (_) {
        // VoltGet unreachable: never leave a browser download paused on a guess.
        if (record.stage !== 'uncertain') {
          record.stage = 'uncertain'
          await VG.store.putPending(record)
          await resumeBrowser(record)
        }
        continue
      }
      if (known !== null && known !== undefined) {
        // Round 97 (B2): an uncertain handoff is released (VoltGet's copy
        // dropped) only while the browser's own copy is alive or done; when
        // the browser's copy stopped or is gone, VoltGet's is the one kept.
        if (record.stage === 'uncertain' && (await browserKeepsIt(record))) await release(record)
        else await accepted(record)
      } else {
        await giveBack(record, 'not accepted')
      }
    }
  }

  async function browserKeepsIt(record) {
    const item = await findItem(record.downloadId)
    return !!item && (item.state === 'complete' || item.state === 'in_progress' || isPaused(item))
  }

  function sleep(ms) {
    return new Promise((r) => setTimeout(r, ms))
  }

  function flashBadge(text) {
    try {
      ext.action.setBadgeBackgroundColor({ color: '#FFD60A' })
      ext.action.setBadgeText({ text })
      setTimeout(() => ext.action.setBadgeText({ text: '' }), 2500)
    } catch (_) {}
  }

  return { onCreated, reconcile, wanted, duplicate }
})()
