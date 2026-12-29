// SPDX-License-Identifier: AGPL-3.0-only
// VoltGet extension — Video Intelligence (contract `media_v2`).
//
// The video tab and the context menu ask VoltGet what a page's media really
// is (`media_analyze`), then send the person's choice (`media_download`),
// which VoltGet confirms before anything is created. Choices are ids into
// VoltGet's own analysis: no media address is chosen here, and none comes
// back from VoltGet.
//
// What is sent is what this frame was seen loading in the current page
// view (cleared on navigation, including single-page navigation), the
// frame's address and title, and cookies scoped by VoltGet's own rules.
'use strict'

var VG = globalThis.VG || (globalThis.VG = {})

VG.videos = (() => {
  // How long the same reading is not asked for again, and how long its
  // choices can be sent (VoltGet keeps them for 15 minutes).
  const TTL = 2 * 60 * 1000
  const CHOICE_TTL = 14 * 60 * 1000
  const MAX_KEPT = 8

  // What was read, per tab, newest first: { key, analysis, at }. In
  // storage.session (memory, never disk), so a choice can still be sent after
  // the browser stopped and restarted this worker.
  const keyOf = (tabId) => 'videos:' + tabId
  const turns = new Map()

  async function kept(tabId) {
    const k = keyOf(tabId)
    const got = (await VG.ext.storage.session.get(k))[k]
    return (Array.isArray(got) ? got : []).filter((e) => e && e.analysis && Date.now() - e.at < CHOICE_TTL)
  }

  /** One change at a time per tab, or two readings ending together lose one. */
  function inTurn(tabId, fn) {
    const next = (turns.get(tabId) || Promise.resolve()).then(fn, fn).catch(() => {})
    turns.set(tabId, next)
    return next
  }

  function keep(tabId, key, analysis) {
    return inTurn(tabId, async () => {
      const list = (await kept(tabId)).filter((e) => e.analysis.analysis_id !== analysis.analysis_id && e.key !== key)
      list.unshift({ key, analysis, at: Date.now() })
      await VG.ext.storage.session.set({ [keyOf(tabId)]: list.slice(0, MAX_KEPT) })
    })
  }

  /** One of the extension's states (docs/VIDEO-INTELLIGENCE.md §3.3). */
  function stateOf(analysis) {
    switch (analysis && analysis.state) {
      case 'ready':
        return 'ready'
      case 'live':
        return 'live'
      case 'protected':
        return 'protected'
      case 'unavailable':
        return 'unavailable'
      case 'unsupported':
        return 'unsupported'
      default:
        return 'error'
    }
  }

  async function canAnalyze() {
    if (!(await VG.store.token())) return { ok: false, state: 'unpaired' }
    if (!(await VG.native.supports('media_v2'))) {
      // Features are learnt from hello; ask once before deciding.
      try {
        await VG.native.hello({ launch: true })
      } catch (_) {
        return { ok: false, state: VG.native.state === 'host_missing' ? 'not_installed' : 'disconnected' }
      }
      if (!(await VG.native.supports('media_v2'))) return { ok: false, state: 'update_voltget' }
    }
    return { ok: true }
  }

  const MANIFEST = new Set(['hls', 'dash'])

  /**
   * Which of the media `list` (a tab's, as lib/media.js keeps it) is the
   * asked-about video's, newest first, and whether that is certain
   * (`several`: another player may have loaded some of it, and only the
   * video's length can tell).
   *
   * `prefer` is the address the video itself plays, `loaded` that the browser
   * has read it as media; `since` when the player last began to load a
   * source; `origin` the frame's own, for media its service worker fetched
   * (`tabless`) and for a frame its parent page filled in (`blank`).
   */
  function pick(list, frameId, { prefer, loaded, since, tabless, store, origin, blank, timed } = {}) {
    // A frame's own: never what another site's document asked for in the same
    // frame before (a file opened by itself was asked for by the page before).
    const media = (m) => m && !m.series && ['hls', 'dash', 'video', 'audio'].includes(m.kind) && !foreign(m, origin)
    let mine = list.filter((m) => media(m) && m.frameId === frameId)
    let several = false
    if (!mine.length && blank) {
      mine = list.filter((m) => media(m) && !m.past && originOf(m.doc) === origin)
      several = true
    }
    // The video's own file is the answer for it, when the frame loaded it (by
    // resource: a player may have re-signed it): only it is sent, so the
    // stream of another player on the same page is not taken instead.
    const want = prefer ? VG.sources.identity(prefer) : ''
    const own = want ? mine.filter((m) => VG.sources.identity(m.url) === want) : []
    if (own.length) return { candidates: shape(own), several: false }
    // Not seen, though the browser plays it (from its cache, or through the
    // page's service worker): the video element's own word for it. Only for
    // one it has read as media, never an address a page merely names; and as
    // only the frame says so, it goes without that site's cookies (`unseen`).
    if (prefer && loaded) {
      const kind = VG.media.classify(prefer, '', 'media')
      if (kind) return { candidates: [{ url: prefer, kind }], several: false, unseen: true }
    }
    if (since) {
      // Loaded for the source it plays now, whatever the page's address did
      // meanwhile; a player may ask for the manifest shortly before.
      const now = mine.filter((m) => m.at >= since - 10000)
      if (now.length) mine = now
      else {
        mine = mine.filter((m) => !m.past)
        several = several || mine.length > 0
      }
    } else mine = mine.filter((m) => !m.past)
    if (!mine.some((m) => MANIFEST.has(m.kind)) && timed && origin && (tabless || []).length) {
      const theirs = tabless.filter((m) => media(m) && originOf(m.doc) === origin && (m.store || '0') === store && (!since || m.at >= since - 10000))
      if (theirs.length) return { candidates: shape([...theirs, ...mine]), several: true }
    }
    return { candidates: shape(mine), several }
  }

  function shape(list) {
    return list.slice(0, 30).map((m) => {
      const c = { url: m.url, kind: m.kind }
      if (m.mime) c.mime = String(m.mime).slice(0, 120)
      if (m.size) c.size = m.size
      return c
    })
  }

  /**
   * Whether another site's document loaded this in the frame, so a frame of
   * `origin` ('' for one with none of its own) is not told of it.
   */
  function foreign(m, origin) {
    const doc = originOf(m.doc)
    return origin !== undefined && !!doc && doc !== origin && (!origin || originOf(m.url) !== origin)
  }

  function originOf(u) {
    try {
      return VG.isHttp(u) ? new URL(u).origin : ''
    } catch (_) {
      return ''
    }
  }

  /**
   * Analyse what `frameId` of `tab` plays. `pageUrl` is the frame's own
   * address (an embedded player's, for an iframe); `title` a hint. `player`
   * tells the frame's videos apart, `since`, `duration` (ms) and `several`
   * are what the video itself says (see `pick`). `onProgress` gets every
   * usable answer before the last one; `signal` stops the reading.
   */
  async function analyze(tab, frameId, pageUrl, title, { fresh = false, prefer, loaded, player, since, duration, several = false, blank = false, onProgress, signal } = {}) {
    if (!VG.isHttp(pageUrl)) return { ok: false, state: 'unsupported' }
    const settings = await VG.store.settings()
    if (tab.incognito && !settings.capturePrivate) return { ok: false, state: 'private_disabled' }
    const can = await canAnalyze()
    if (!can.ok) return can
    const picked = pick(await VG.store.mediaRaw(tab.id), frameId, {
      prefer,
      loaded,
      since,
      blank,
      origin: originOf(pageUrl),
      timed: duration > 0,
      store: VG.cookieStoreFor(tab),
      tabless: tab.incognito ? [] : await VG.store.mediaRaw(-1),
    })
    const candidates = picked.candidates
    const key = JSON.stringify([frameId, player || 0, pageUrl.split('#')[0], candidates.map((c) => c.url)])
    const hit = (await kept(tab.id)).find((e) => e.key === key && Date.now() - e.at < TTL)
    if (!fresh && hit && !hit.analysis.partial) return { ok: true, analysis: hit.analysis }

    const storeId = VG.cookieStoreFor(tab)
    // SameSite against the top page's site: a frame another site embeds is
    // read without its own site's Strict cookies, as the browser loads it
    // (audit run 5). The top frame is its own site.
    const site = frameId === 0 ? pageUrl : VG.siteForCookies(pageUrl, tab.url)
    const data = {
      page_url: pageUrl.split('#')[0].slice(0, 8192),
      candidates: [],
      cookies: await VG.cookiesFor(pageUrl, storeId, site),
      private: !!tab.incognito,
    }
    for (const c of candidates) {
      const own = picked.unseen || VG.hostOf(c.url) === VG.hostOf(pageUrl) ? [] : await VG.cookiesFor(c.url, storeId, site)
      data.candidates.push(Object.assign(c, { cookies: own }))
    }
    const t = typeof title === 'string' ? title.replace(/[\u0000-\u001f\u007f]/g, ' ').trim().slice(0, 300) : ''
    if (t) data.page_title = t
    // An embedded player's frame: the tab's own address, which VoltGet sends
    // (as its origin) as the referer the player expects. The browser's word,
    // never the page's.
    const top = stripHash(tab.url)
    if (VG.isHttp(top) && top !== data.page_url && (await VG.native.supports('media_embedder'))) data.embedder_url = top.slice(0, 8192)
    if (await VG.native.supports('user_agent')) data.user_agent = VG.userAgent()
    if (await VG.native.supports('media_progress')) {
      if (onProgress) data.progress = true
      if (fresh) data.fresh = true
      data.target = `t${tab.id}:f${frameId}:v${player || 0}`
      if (duration > 0) data.duration_ms = duration
      if (several || picked.several) data.several = true
    }
    let answer
    try {
      // VoltGet ends an analysis itself well before this.
      answer = await VG.native.request(
        { type: 'media_analyze', data },
        {
          launch: true,
          timeoutMs: 120000,
          signal,
          onProgress: (body) => {
            const a = body.data && body.data.analysis
            if (!a || (signal && signal.aborted)) return
            keep(tab.id, key, a).then(() => onProgress && !(signal && signal.aborted) && onProgress(a))
          },
        }
      )
    } catch (e) {
      if (e.message === 'cancelled') return { ok: false, state: 'cancelled' }
      if (e.message === 'timeout') return { ok: false, state: 'error', code: 'timed_out' }
      return { ok: false, state: VG.native.state === 'host_missing' ? 'not_installed' : 'disconnected', reason: String(e.message) }
    }
    if (answer.type === 'media_analysis') {
      const analysis = answer.data.analysis
      await keep(tab.id, key, analysis)
      return { ok: true, analysis }
    }
    await VG.native.handleUnauthorized(answer)
    if (answer.type === 'unauthorized') return { ok: false, state: 'unpaired' }
    if (answer.type === 'app_unavailable') return { ok: false, state: 'disconnected' }
    return { ok: false, state: 'refused', code: answer.data && answer.data.code === 'busy' ? 'busy' : undefined, reason: answer.data && answer.data.message }
  }

  /** An analysis this tab was given, while its choices can be sent. */
  async function cached(tabId, analysisId) {
    const hit = (await kept(tabId)).find((e) => e.analysis.analysis_id === analysisId)
    return hit ? hit.analysis : null
  }

  function offered(analysis, optionId) {
    return [...(analysis.video || []), ...(analysis.audio || [])].find((o) => o.id === optionId)
  }

  function stripHash(u) {
    return typeof u === 'string' ? u.split('#')[0] : ''
  }

  /**
   * Send a choice. `start`: the person asked for it with one click (the
   * video tab's Download, the right-click on a video), so it starts at once
   * and its Progress window opens; otherwise VoltGet confirms it first.
   */
  async function download(tab, choice) {
    const analysis = await cached(tab.id, choice.analysis_id)
    if (!analysis) return { ok: false, state: 'expired' }
    const option = offered(analysis, choice.option_id)
    if (!option) return { ok: false, state: 'refused' }
    // The file it becomes: the one asked for by name, else the source's own.
    const outputs = Array.isArray(option.outputs) ? option.outputs.map((o) => o.id) : []
    const output = choice.output === undefined ? 'original' : choice.output
    if (outputs.length && !outputs.includes(output)) return { ok: false, state: 'refused' }
    const data = {
      analysis_id: analysis.analysis_id,
      option_id: choice.option_id,
      subtitles: (choice.subtitles || []).filter((k) => (analysis.subtitles || []).some((s) => s.key === k)).slice(0, 32),
      subtitle_mode: choice.subtitle_mode === 'embed' ? 'embed' : 'sidecar',
      confirm: choice.start !== true,
      private: !!tab.incognito,
    }
    if (outputs.length && (await VG.native.supports('media_output'))) data.output = output
    if (choice.audio_language && (analysis.audio_languages || []).includes(choice.audio_language)) data.audio_language = choice.audio_language
    try {
      const answer = await VG.native.request({ type: 'media_download', data }, { launch: true, timeoutMs: 30000 })
      if (answer.type === 'media_queued') return { ok: true, confirmation: answer.data.confirmation, download_id: answer.data.download_id || null }
      await VG.native.handleUnauthorized(answer)
      const said = (answer.data && answer.data.message) || undefined
      // VoltGet was restarted since: it no longer has the choices.
      if (said && /has expired/.test(said)) {
        await forget(tab.id)
        return { ok: false, state: 'expired' }
      }
      return { ok: false, state: answer.type === 'unauthorized' ? 'unpaired' : 'refused', reason: said }
    } catch (e) {
      return { ok: false, state: 'disconnected', reason: String(e.message) }
    }
  }

  function forget(tabId) {
    return inTurn(tabId, () => VG.ext.storage.session.remove(keyOf(tabId)))
  }

  return { analyze, download, cached, forget, stateOf, pick, foreign, originOf }
})()
