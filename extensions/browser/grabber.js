// SPDX-License-Identifier: AGPL-3.0-only
// VoltGet video tab: a small Download button over the video under the
// pointer. The first click opens the menu at once; what VoltGet finds fills
// it as it is found, and any of it can be taken while the rest is still
// being looked for. Once the button itself names a quality and a file type,
// one click downloads exactly that. Opening the menu downloads nothing.
//
// Built for hostile pages:
// * lives in a *closed* shadow root, so page scripts cannot read or restyle it
//   and page CSS cannot bleed in;
// * built with DOM APIs only — no HTML string is ever parsed;
// * reads nothing from the page except where its videos are, whether one is
//   playing, and the page's title (a hint VoltGet sanitises); it asks the
//   background, which validates again, and never sees a media address;
// * acts only on trusted (user) input;
// * the VoltGet symbol is the official path data inlined, so no extension
//   resource has to be exposed to web pages (web_accessible_resources would
//   let any site detect that VoltGet is installed).
//
// Every choice shown comes from VoltGet's analysis of what this frame really
// plays: no quality, language or subtitle is listed that the source does not
// have, and every failure says what it is (docs/VIDEO-INTELLIGENCE.md §3.3).
'use strict'
;(() => {
  if (window.__voltgetVideoTab) return
  window.__voltgetVideoTab = true
  const ext = typeof globalThis.browser !== 'undefined' && globalThis.browser.runtime ? globalThis.browser : globalThis.chrome
  const SVG_NS = 'http://www.w3.org/2000/svg'
  // Official path from assets/brand/voltget-symbol.svg, unchanged.
  const SYMBOL_PATH = 'M 0 0 L 268 445 L 227 445 L 349 574 L 469 445 L 438 445 L 637 176 L 545 176 L 697 0 L 508 0 L 375 267 L 461 267 L 342 445 L 339 320 L 187 0 Z'

  // ── words ────────────────────────────────────────────────────────────────
  const EN = {
    vtDownload: 'Download',
    vtChoices: 'More download choices',
    vtRecommended: 'Recommended',
    vtVideo: 'Video',
    vtAudioOnly: 'Audio only',
    vtAudioLanguage: 'Audio language',
    vtSubtitles: 'Subtitles',
    vtAuto: 'auto',
    vtReading: 'Reading qualities…',
    vtWaiting: 'Start the video to find its source',
    vtAsking: 'VoltGet will ask you to confirm',
    vtStarted: 'Sent to VoltGet',
    vtUnsupported: "VoltGet can't download this player's video",
    vtProtected: 'This video is protected (DRM)',
    vtUnavailable: "This video isn't available to download",
    vtDisconnected: "VoltGet isn't running",
    vtNotInstalled: "VoltGet isn't installed for this browser",
    vtUnpaired: 'Connect VoltGet from the toolbar button first',
    vtUpdate: 'Update VoltGet to download videos',
    vtPrivate: 'Turned off for private windows',
    vtFailed: "Couldn't send it to VoltGet",
    vtLive: 'Live',
    vtMore: 'More choices',
    vtSaveAs: 'Save as',
    vtOriginal: 'Original',
    vtCancel: 'Cancel',
    vtRetry: 'Try again',
    vtSearching: 'You can choose now; looking for more…',
    vtReady: 'Choose what to download',
    vtCancelled: 'Cancelled',
    vtMergeNote: 'Video and audio joined, no quality loss',
    vtRemuxNote: 'Repackaged, no quality loss',
    vtConvertNote: 'Sound converted to MP3',
    vtNotAs: 'Not possible for this one',
    vtOneFile: 'One whole file, often faster',
    vtSignIn: 'This video needs you to sign in on the site',
    vtRegion: "This video isn't available in your region",
    vtRefused: 'The site refused access to this video',
    vtExpired: 'This video link has expired. Reload the page',
    vtGone: 'This video is no longer there',
    vtTimedOut: 'Reading this video took too long',
    vtNetwork: "Couldn't connect. Check your connection",
    vtServerBusy: 'The site is busy. Try again in a moment',
    vtHelperMissing: "VoltGet's video tools aren't ready. See Options, Media",
    vtNotReadable: "VoltGet can't read this video's stream",
    vtNoVideo: 'No video VoltGet can download was found here',
    vtBusy: 'Too many videos are being read. Try again in a moment',
    vtReadFailed: "VoltGet couldn't read this video",
    vtChoiceGone: 'That choice is no longer offered. Choose again',
    vtOriginalFile: 'Original file',
    vtOriginalAudio: 'Original audio',
    vtCopied: 'copied from the video',
    vtHigh: 'High',
    vtStandard: 'Standard',
    vtCompact: 'Compact',
  }
  const t = (key) => {
    try {
      return (ext.i18n && ext.i18n.getMessage(key)) || EN[key] || key
    } catch (_) {
      return EN[key] || key
    }
  }
  // VoltGet's own words in a choice's name, in the reader's language; the
  // rest of it (sizes, codecs, rates) reads the same in any.
  const WORDS = ['vtOriginalFile', 'vtOriginalAudio', 'vtCopied', 'vtHigh', 'vtStandard', 'vtCompact', 'vtVideo']
  const worded = (label) =>
    String(label)
      .split(/( · | ?\(|\))/)
      .map((w) => {
        const key = WORDS.find((k) => EN[k] === w)
        return key ? t(key) : w
      })
      .join('')
  const dir = (() => {
    try {
      return ext.i18n.getMessage('@@bidi_dir') || 'ltr'
    } catch (_) {
      return 'ltr'
    }
  })()

  const ask = (msg) =>
    new Promise((resolve) => {
      try {
        ext.runtime.sendMessage(msg, (r) => resolve(ext.runtime.lastError ? null : r))
      } catch (_) {
        resolve(null)
      }
    })

  let enabled = false
  ask({ type: 'grabber_settings' }).then((r) => {
    enabled = !!(r && r.ok && r.grabber)
  })
  // Live: a frame with no video (most frames) never looks for one under the
  // pointer (ENG-084).
  const videos = document.getElementsByTagName('video')

  // ── UI ───────────────────────────────────────────────────────────────────
  const host = document.createElement('voltget-grabber')
  const root = host.attachShadow({ mode: 'closed' })
  const style = document.createElement('style')
  style.textContent = `
    :host { all: initial; }
    .bar { position: fixed; z-index: 2147483646; display: flex; flex-direction: column; align-items: flex-end; gap: 6px;
      font: 600 12px/1.2 Inter, "Inter Variable", system-ui, -apple-system, "Segoe UI", Tahoma, sans-serif; color: #f7f8fa;
      opacity: 0; transform: translateY(-2px); pointer-events: none; transition: opacity 140ms ease, transform 140ms ease;
      --bg: rgba(17, 18, 20, 0.95); --bg-hover: rgba(255, 214, 10, 0.14); --line: rgba(255, 255, 255, 0.12); --text: #d9dce1; --strong: #fff; --muted: #9aa0aa; --solid: #111214; --accent: #ffd60a; }
    .bar[dir="rtl"] { align-items: flex-start; }
    .bar.show { opacity: 1; transform: none; pointer-events: auto; }
    @media (prefers-reduced-motion: reduce) { .bar { transition: none; } }
    button { all: unset; box-sizing: border-box; cursor: pointer; }
    .split { display: inline-flex; align-items: stretch; height: 30px; border-radius: 9px; overflow: hidden;
      background: rgba(17, 18, 20, 0.92); border: 1px solid rgba(255, 255, 255, 0.12); box-shadow: 0 6px 20px rgba(0, 0, 0, 0.35); backdrop-filter: blur(8px); }
    .split:hover { border-color: rgba(255, 214, 10, 0.45); }
    .main, .caret { display: inline-flex; align-items: center; gap: 7px; }
    .main { padding: 0 10px 0 8px; }
    .caret { padding: 0 8px; border-inline-start: 1px solid rgba(255, 255, 255, 0.12); }
    .main:hover, .caret:hover { background: rgba(26, 28, 32, 0.96); }
    .main:focus-visible, .caret:focus-visible, .menu [role^="menuitem"]:focus-visible { outline: 2px solid #ffd60a; outline-offset: -2px; }
    .main svg.mark { width: 14px; height: 14px; flex: none; }
    .caret svg { width: 10px; height: 10px; opacity: 0.8; }
    .main .hint { font-weight: 500; color: #b8bcc4; }
    .menu { min-width: 220px; max-width: min(340px, 90vw); max-height: min(60vh, 420px); overflow-y: auto; overscroll-behavior: contain;
      padding: 5px; border-radius: 11px; background: var(--bg); border: 1px solid var(--line); box-shadow: 0 12px 32px rgba(0, 0, 0, 0.45);
      display: flex; flex-direction: column; color: var(--text); }
    .menu[hidden] { display: none; }
    .menu .label { padding: 8px 10px 4px; font-size: 10.5px; letter-spacing: 0.06em; text-transform: uppercase; color: var(--muted); }
    .menu [role^="menuitem"] { display: flex; align-items: center; gap: 8px; padding: 7px 10px; border-radius: 7px; font-weight: 500; min-height: 18px; }
    .menu [role^="menuitem"]:hover, .menu [role^="menuitem"]:focus { background: var(--bg-hover); color: var(--strong); }
    .menu .words { flex: 1 1 auto; min-width: 0; display: flex; flex-direction: column; gap: 2px; }
    .menu .text { white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
    .menu .note { font-size: 10.5px; font-weight: 500; color: var(--muted); }
    .menu .type { flex: none; font-size: 10px; letter-spacing: 0.04em; color: var(--muted); border: 1px solid var(--line); border-radius: 4px; padding: 1px 4px; }
    .menu [aria-disabled="true"] { opacity: 0.45; cursor: default; }
    .menu .head { position: sticky; top: -5px; z-index: 1; display: flex; align-items: center; gap: 8px; min-height: 30px; margin: -5px -5px 0; padding: 5px 6px 5px 15px;
      background: var(--solid); border-bottom: 1px solid var(--line); }
    .bar[dir="rtl"] .menu .head { padding: 5px 15px 5px 6px; }
    .menu .head .status { flex: 1 1 auto; font-weight: 500; color: var(--strong); }
    .menu .head [role="menuitem"] { flex: none; color: var(--accent); padding: 5px 8px; }
    .menu .spin { flex: none; width: 10px; height: 10px; border-radius: 50%; border: 2px solid var(--line); border-top-color: var(--accent); animation: vt-spin 0.8s linear infinite; }
    @keyframes vt-spin { to { transform: rotate(360deg); } }
    @media (prefers-reduced-motion: reduce) { .menu .spin { animation-duration: 3s; } }
    .menu:focus { outline: none; }
    .types { display: flex; align-items: center; gap: 4px; padding: 6px 6px 0 10px; }
    .types .label { padding: 0; margin-inline-end: 4px; }
    .types [role="menuitemradio"] { padding: 4px 8px; border: 1px solid var(--line); }
    .types [aria-checked="true"] { border-color: var(--accent); color: var(--strong); }
    .types .tick { display: none; }
    .menu .size { flex: none; color: var(--muted); font-variant-numeric: tabular-nums; }
    .menu .tick { flex: none; width: 12px; text-align: center; color: #ffd60a; }
    .toast { max-width: min(320px, 90vw); padding: 7px 10px; border-radius: 8px; background: var(--bg); border: 1px solid var(--line); font-weight: 500; }
    .toast[hidden] { display: none; }
    @media (prefers-color-scheme: light) {
      .menu, .toast { --bg: rgba(255, 255, 255, 0.98); --bg-hover: rgba(255, 196, 0, 0.18); --line: rgba(0, 0, 0, 0.12); --text: #23262c; --strong: #000; --muted: #5f646d; --solid: #fff; --accent: #7a5c00;
        box-shadow: 0 12px 32px rgba(0, 0, 0, 0.18); }
      .toast { color: #23262c; }
    }
  `
  root.appendChild(style)

  function svg(tag, attrs) {
    const n = document.createElementNS(SVG_NS, tag)
    for (const [k, v] of Object.entries(attrs)) n.setAttribute(k, v)
    return n
  }
  function el(tag, cls, text) {
    const n = document.createElement(tag)
    if (cls) n.className = cls
    if (text !== undefined) n.textContent = text
    return n
  }

  const bar = el('div', 'bar')
  bar.dir = dir
  const split = el('div', 'split')
  const main = el('button', 'main')
  main.setAttribute('aria-label', t('vtDownload'))
  const mark = svg('svg', { class: 'mark', viewBox: '0 0 1024 1024', 'aria-hidden': 'true' })
  mark.appendChild(svg('path', { d: SYMBOL_PATH, fill: '#FFD60A', transform: 'translate(172 232) scale(0.975609756)' }))
  const label = el('span', '', t('vtDownload'))
  const hint = el('span', 'hint')
  main.append(mark, label, hint)
  const caret = el('button', 'caret')
  main.setAttribute('aria-haspopup', 'menu')
  caret.setAttribute('aria-haspopup', 'menu')
  caret.setAttribute('aria-expanded', 'false')
  caret.setAttribute('aria-label', t('vtChoices'))
  const caretIcon = svg('svg', { viewBox: '0 0 24 24', fill: 'none', stroke: 'currentColor', 'stroke-width': '3', 'stroke-linecap': 'round', 'aria-hidden': 'true' })
  caretIcon.appendChild(svg('path', { d: 'M6 9l6 6 6-6' }))
  caret.appendChild(caretIcon)
  split.append(main, caret)

  const menu = el('div', 'menu')
  menu.setAttribute('role', 'menu')
  menu.setAttribute('aria-label', t('vtChoices'))
  menu.tabIndex = -1
  menu.hidden = true
  const toast = el('div', 'toast')
  toast.setAttribute('role', 'status')
  toast.setAttribute('aria-live', 'polite')
  toast.hidden = true
  bar.append(split, menu, toast)
  root.appendChild(bar)

  // ── state ────────────────────────────────────────────────────────────────
  //
  // Each video has its own: what was read for it, what is chosen, and the
  // reading under way. `read` is `idle`, `reading`, `done`, `cancelled` or
  // `failed`; choices can be there (and be taken) in any of them.
  let target = null
  let last = 0
  const known = new WeakMap()
  const played = new WeakSet()

  function of(video) {
    let v = known.get(video)
    if (!v) {
      v = { n: ++last, since: performance.timeOrigin }
      known.set(video, v)
      reset(v)
    }
    return v
  }

  function reset(v) {
    stop(v)
    Object.assign(v, { analysis: null, read: 'idle', failure: null, audioLanguage: null, subtitles: new Set(), output: 'original' })
  }

  /** End a reading under way: VoltGet stops it and whatever it started. */
  function stop(v) {
    if (!v.port) return
    const port = v.port
    v.port = null
    clearTimeout(v.guard)
    try {
      port.disconnect()
    } catch (_) {}
  }

  const MESSAGES = {
    unsupported: 'vtUnsupported',
    protected: 'vtProtected',
    unavailable: 'vtUnavailable',
    disconnected: 'vtDisconnected',
    not_installed: 'vtNotInstalled',
    unpaired: 'vtUnpaired',
    update_voltget: 'vtUpdate',
    private_disabled: 'vtPrivate',
    refused: 'vtFailed',
    error: 'vtFailed',
  }
  /** VoltGet's word for why (MediaAnalysis.code), said in the browser's language. */
  const CODES = {
    protected: 'vtProtected',
    sign_in: 'vtSignIn',
    region: 'vtRegion',
    refused: 'vtRefused',
    expired: 'vtExpired',
    gone: 'vtGone',
    timed_out: 'vtTimedOut',
    network: 'vtNetwork',
    server_busy: 'vtServerBusy',
    helper_missing: 'vtHelperMissing',
    not_readable: 'vtNotReadable',
    unsupported: 'vtUnsupported',
    no_video: 'vtNoVideo',
    busy: 'vtBusy',
    failed: 'vtReadFailed',
  }
  // Asking again cannot change these.
  const FINAL = new Set(['protected', 'unsupported', 'update_voltget', 'private_disabled', 'not_installed', 'unpaired'])

  function size(o) {
    const s = o && o.size
    if (!s || !s.bytes || s.exactness === 'unknown') return ''
    const b = s.bytes
    const text = b >= 1e9 ? (b / 1e9).toFixed(b >= 1e10 ? 0 : 1) + ' GB' : b >= 1e6 ? Math.round(b / 1e6) + ' MB' : Math.max(1, Math.round(b / 1e3)) + ' KB'
    return s.exactness === 'exact' ? text : '≈ ' + text
  }

  function languageName(code) {
    try {
      const names = new Intl.DisplayNames([navigator.language || 'en'], { type: 'language' })
      return names.of(code.replace(/-orig$/, '')) || code
    } catch (_) {
      return code
    }
  }

  function choices(a) {
    return a ? [...(a.video || []), ...(a.audio || [])] : []
  }

  function recommended(v) {
    const a = v && v.analysis
    if (!a) return null
    return (a.video || []).find((o) => o.recommended) || (a.video || [])[0] || (a.audio || [])[0] || null
  }

  function showToast(text, ms = 2600) {
    toast.textContent = text
    toast.hidden = false
    keepOpen(ms)
  }

  /** What to say for a state: by VoltGet's own word when it gave one. */
  function words({ state, code, reason }) {
    if (code && CODES[code]) return t(CODES[code])
    // An older VoltGet's reason (it gives no code) is more exact than ours.
    return reason && typeof reason === 'string' ? reason.slice(0, 220) : t(MESSAGES[state] || 'vtFailed')
  }

  function shortLabel(v, o) {
    const as = outputOf(v, o)
    const type = as && as.container && o.kind === 'video' ? ' · ' + as.container.toUpperCase() : ''
    if (o.kind === 'video') return o.height ? `${o.height}p${type}` : ''
    if (o.kind === 'audio_mp3') return 'MP3'
    return t('vtAudioOnly')
  }

  /** What `o` becomes under the chosen file type; null: it cannot be that. */
  function outputOf(v, o) {
    const list = o.outputs || []
    if (o.kind !== 'video' || !list.length) return list[0] || { id: 'original', container: '', processing: o.processing || 'none' }
    return list.find((x) => x.id === v.output) || null
  }

  function nameButton(v) {
    const rec = v && v.read !== 'failed' ? recommended(v) : null
    const can = rec && outputOf(v, rec)
    hint.textContent = can ? shortLabel(v, rec) : ''
    main.setAttribute('aria-label', hint.textContent ? `${t('vtDownload')} ${hint.textContent}` : t('vtDownload'))
  }

  /**
   * Read what `video` plays. The answers come over a port: every one that
   * can be used, then the last. Closing the port stops the reading.
   */
  async function read(video, fresh) {
    const v = of(video)
    stop(v)
    v.read = 'reading'
    v.failure = null
    changed(v)
    const fail = (f) => {
      stop(v)
      // What was found before it failed stays good.
      v.read = v.analysis ? 'done' : 'failed'
      v.failure = f
      changed(v)
    }
    // Never "start the video" while it plays: only a video that has not
    // played yet, with nothing loaded for it, is waiting.
    if (video.paused && !played.has(video) && !(video.currentSrc || '').startsWith('http')) {
      const turn = (v.port = { disconnect() {} })
      const media = await ask({ type: 'grabber_media' })
      if (v.port !== turn) return
      v.port = null
      if (!(media && media.ok && media.items && media.items.length)) return fail({ state: 'waiting' })
    }
    let port
    try {
      port = ext.runtime.connect({ name: 'voltget-media' })
    } catch (_) {
      return fail({ state: 'disconnected' })
    }
    v.port = port
    // The last resort: whatever happens to the answer, this ends.
    v.guard = setTimeout(() => v.port === port && fail({ state: 'error', code: 'timed_out' }), 125000)
    port.onMessage.addListener((m) => {
      if (v.port !== port || !m) return
      if (m.type === 'progress') return take(v, m.analysis)
      if (m.type !== 'done') return
      if (!m.ok) return fail({ state: m.state, code: m.code, reason: m.reason })
      stop(v)
      take(v, m.analysis)
      const a = m.analysis
      v.read = a.state === 'ready' || a.state === 'live' ? 'done' : 'failed'
      if (v.read === 'failed') v.failure = { state: a.state, code: a.code, reason: a.reason }
      else if (!choices(a).length) Object.assign(v, { read: 'failed', failure: { state: 'unsupported', code: a.code, reason: a.reason } })
      changed(v)
    })
    port.onDisconnect.addListener(() => v.port === port && fail({ state: 'disconnected' }))
    // The video's own file, when it plays one and not a blob; else what helps
    // to tell its stream from another player's: when it started loading, and
    // how long it is.
    const http = /^https?:/i.test(video.currentSrc || '')
    const blobs = [...videos].filter((x) => x !== video && !/^https?:/i.test(x.currentSrc || '') && x.currentSrc)
    port.postMessage({
      type: 'analyze',
      title: window.top === window ? document.title : undefined,
      src: http ? String(video.currentSrc).slice(0, 8192) : undefined,
      loaded: http && video.readyState >= 1,
      player: v.n,
      since: Math.round(v.since),
      duration: Number.isFinite(video.duration) && video.duration > 0 ? Math.round(video.duration * 1000) : undefined,
      several: !http && blobs.length > 0,
      fresh: !!fresh,
    })
  }

  /** An answer: the same analysis with more in it, or another one. */
  function take(v, a) {
    if (!a || !(a.state === 'ready' || a.state === 'live')) return
    const same = v.analysis && v.analysis.analysis_id === a.analysis_id
    v.analysis = a
    if (!same) {
      v.audioLanguage = null
      v.subtitles.clear()
      if (!choices(a).some((o) => (o.outputs || []).some((x) => x.id === v.output))) v.output = 'original'
    }
    changed(v)
  }

  async function send(v, option) {
    const a = v.analysis
    const as = option && outputOf(v, option)
    if (!a || !as) return
    closeMenu(false)
    const choice = {
      analysis_id: a.analysis_id,
      option_id: option.id,
      audio_language: v.audioLanguage || undefined,
      subtitles: [...v.subtitles],
    }
    if ((option.outputs || []).length) choice.output = as.id
    const r = await ask({ type: 'grabber_download', choice })
    if (r && r.ok) {
      showToast(r.confirmation === 'started' ? t('vtStarted') : t('vtAsking'))
    } else if (r && r.state === 'expired') {
      // Read again and shown again: what it named may have changed, so the
      // person chooses once more.
      reset(v)
      if (target && of(target) === v) {
        openMenu()
        showToast(t('vtChoiceGone'), 4000)
      }
    } else {
      showToast(words({ state: r ? r.state : 'disconnected', reason: r && r.reason }), 4000)
    }
  }

  // ── the menu ─────────────────────────────────────────────────────────────
  //
  // The status line is always there, at one height, and choices found later
  // go below the ones already shown: nothing under the pointer or the
  // keyboard's focus moves by itself.
  const head = el('div', 'head')
  const spin = el('span', 'spin')
  const status = el('span', 'status')
  status.setAttribute('role', 'status')
  status.setAttribute('aria-live', 'polite')
  const act = el('button')
  act.setAttribute('role', 'menuitem')
  act.tabIndex = -1
  const actText = el('span', 'text')
  act.appendChild(actText)
  act.addEventListener('click', (e) => {
    e.preventDefault()
    e.stopPropagation()
    if (!e.isTrusted || !target) return
    const v = of(target)
    if (v.read === 'reading') {
      stop(v)
      v.read = 'cancelled'
      changed(v)
    } else {
      if (!v.analysis) shown = null
      read(target, true)
    }
    menu.focus()
  })
  head.append(spin, status)
  menu.appendChild(head)

  /** What the menu shows: whose, which analysis, and a refresher per row. */
  let shown = null

  function item(text, sub, role, onPick, checked) {
    const b = el('button')
    b.setAttribute('role', role || 'menuitem')
    b.tabIndex = -1
    if (role === 'menuitemradio' || role === 'menuitemcheckbox') {
      b.setAttribute('aria-checked', checked ? 'true' : 'false')
      b.appendChild(el('span', 'tick', checked ? '✓' : ''))
    }
    const w = el('span', 'words')
    w.appendChild(el('span', 'text', text))
    b.appendChild(w)
    if (sub) b.appendChild(el('span', 'size', sub))
    b.addEventListener('click', (e) => {
      e.preventDefault()
      e.stopPropagation()
      if (!e.isTrusted || b.getAttribute('aria-disabled') === 'true') return
      onPick(b)
    })
    return b
  }

  function check(b, on) {
    b.setAttribute('aria-checked', on ? 'true' : 'false')
    b.querySelector('.tick').textContent = on ? '✓' : ''
  }

  function section(title) {
    menu.appendChild(el('div', 'label', title))
  }

  /** One choice: its label, what file it becomes and how, and its size. */
  function choice(v, o) {
    const b = item(worded(o.label), '', 'menuitem', () => send(v, o))
    const w = b.querySelector('.words')
    const note = el('span', 'note')
    const type = el('span', 'type')
    const refresh = () => {
      const as = outputOf(v, o)
      const how = !as ? 'vtNotAs' : as.processing === 'merge' ? 'vtMergeNote' : as.processing === 'remux' ? 'vtRemuxNote' : o.kind === 'audio_mp3' ? 'vtConvertNote' : o.one_file ? 'vtOneFile' : ''
      note.textContent = how ? t(how) : ''
      if (how && !note.parentNode) w.appendChild(note)
      else if (!how) note.remove()
      const kind = as && as.container && !['auto', 'audio'].includes(as.container) ? as.container.toUpperCase() : ''
      type.textContent = kind
      if (kind && o.kind === 'video') b.insertBefore(type, w.nextSibling)
      else type.remove()
      b.setAttribute('aria-disabled', as ? 'false' : 'true')
    }
    refresh()
    shown.rows.push(refresh)
    shown.ids.add(o.id)
    const s = size(o)
    if (s) b.appendChild(el('span', 'size', s))
    menu.appendChild(b)
  }

  function types(v) {
    // Offered from the start when VoltGet can repackage at all, so the line
    // does not appear later above the choices.
    const ids = ['original', 'mp4', 'mkv'].filter((id) => (v.analysis.video || []).some((o) => (o.outputs || []).some((x) => x.id === id)))
    if (ids.length < 2) return
    const line = el('div', 'types')
    line.setAttribute('role', 'group')
    line.setAttribute('aria-label', t('vtSaveAs'))
    line.appendChild(el('span', 'label', t('vtSaveAs')))
    const all = ids.map((id) =>
      item(id === 'original' ? t('vtOriginal') : id.toUpperCase(), '', 'menuitemradio', () => {
        v.output = id
        all.forEach((b, i) => check(b, ids[i] === id))
        shown.rows.forEach((f) => f())
        nameButton(v)
      }, v.output === id)
    )
    line.append(...all)
    menu.appendChild(line)
  }

  function build(v) {
    const a = v.analysis
    menu.replaceChildren(head)
    shown = { v, id: a ? a.analysis_id : null, ids: new Set(), rows: [], more: false }
    if (!a) return
    types(v)
    const rec = recommended(v)
    if (rec) {
      section(a.state === 'live' ? t('vtLive') : t('vtRecommended'))
      choice(v, rec)
    }
    for (const [title, list] of [['vtVideo', a.video], ['vtAudioOnly', a.audio]]) {
      const rest = (list || []).filter((o) => o !== rec)
      if (!rest.length) continue
      section(t(title))
      for (const o of rest) choice(v, o)
    }
    const langs = a.audio_languages || []
    if (langs.length > 1) {
      section(t('vtAudioLanguage'))
      const all = langs.map((code) =>
        item(languageName(code), '', 'menuitemradio', () => {
          v.audioLanguage = v.audioLanguage === code ? null : code
          all.forEach((b, i) => check(b, langs[i] === v.audioLanguage))
        }, v.audioLanguage === code)
      )
      menu.append(...all)
    }
    shown.subs = (a.subtitles || []).length > 0
    if (shown.subs) subtitleRows(v)
  }

  function subtitleRows(v) {
    section(t('vtSubtitles'))
    for (const s of v.analysis.subtitles) {
      const name = (s.name && s.name.trim()) || languageName(s.language)
      menu.appendChild(
        item(s.automatic ? `${name} (${t('vtAuto')})` : name, '', 'menuitemcheckbox', (b) => {
          if (v.subtitles.has(s.key)) v.subtitles.delete(s.key)
          else v.subtitles.add(s.key)
          check(b, v.subtitles.has(s.key))
        }, v.subtitles.has(s.key))
      )
    }
  }

  function describe(v) {
    const some = choices(v.analysis).length > 0
    if (v.read === 'reading') return t(some ? 'vtSearching' : 'vtReading')
    if (v.read === 'cancelled') return t(some ? 'vtReady' : 'vtCancelled')
    if (v.read === 'failed' && v.failure) return v.failure.state === 'waiting' ? t('vtWaiting') : words(v.failure)
    return some ? t('vtReady') : ''
  }

  /** Something about `v` changed: the button and an open menu follow. */
  function changed(v) {
    if (!target || of(target) !== v) return
    nameButton(v)
    if (menu.hidden) return
    const say = describe(v)
    if (status.textContent !== say) status.textContent = say
    spin.hidden = v.read !== 'reading'
    spin.style.display = spin.hidden ? 'none' : ''
    const does = v.read === 'reading' ? 'vtCancel' : v.read === 'cancelled' || (v.read === 'failed' && !FINAL.has((v.failure || {}).code) && !FINAL.has((v.failure || {}).state)) ? 'vtRetry' : ''
    if (does) {
      actText.textContent = t(does)
      if (act.parentNode !== head) head.appendChild(act)
    } else {
      const had = root.activeElement === act
      act.remove()
      if (had) menu.focus()
    }
    const id = v.analysis ? v.analysis.analysis_id : null
    if (!shown || shown.v !== v || shown.id !== id) {
      const waiting = !root.activeElement || root.activeElement === menu || !menu.contains(root.activeElement) || !root.activeElement.isConnected
      build(v)
      if ((waiting || !menu.contains(root.activeElement)) && id) focusFirst()
      return
    }
    // The same analysis with more in it.
    const extra = choices(v.analysis).filter((o) => !shown.ids.has(o.id))
    if (extra.length) {
      if (!shown.more) section(t('vtMore'))
      shown.more = true
      for (const o of extra) choice(v, o)
    }
    if (!shown.subs && v.analysis && (v.analysis.subtitles || []).length) {
      shown.subs = true
      subtitleRows(v)
    }
  }

  function items() {
    return [...menu.querySelectorAll('[role^="menuitem"]')]
  }

  function focusFirst() {
    const first = items().find((b) => b !== act && !b.closest('.types')) || menu
    first.focus({ preventScroll: true })
  }

  /** Open at once; what is known is there, the rest arrives. */
  function openMenu() {
    if (!target) return
    const v = of(target)
    toast.hidden = true
    menu.hidden = false
    shown = null
    main.setAttribute('aria-expanded', 'true')
    caret.setAttribute('aria-expanded', 'true')
    clearTimeout(hideTimer)
    place(target)
    changed(v)
    if (v.analysis) focusFirst()
    else menu.focus({ preventScroll: true })
    if (!v.analysis && v.read !== 'reading') read(target)
  }

  /** Closed: nobody waits for more, so a reading under way ends. */
  function closeMenu(focusCaret) {
    if (menu.hidden) return
    menu.hidden = true
    main.setAttribute('aria-expanded', 'false')
    caret.setAttribute('aria-expanded', 'false')
    if (shown && shown.v.read === 'reading') {
      stop(shown.v)
      shown.v.read = 'cancelled'
      nameButton(target && of(target))
    }
    if (focusCaret) caret.focus()
    keepOpen()
  }

  menu.addEventListener('keydown', (e) => {
    const list = items()
    const i = list.indexOf(root.activeElement)
    const go = (n) => {
      e.preventDefault()
      if (list.length) list[(n + list.length) % list.length].focus()
    }
    switch (e.key) {
      case 'ArrowDown':
        return go(i + 1)
      case 'ArrowUp':
        return go(i - 1)
      case 'Home':
        return go(0)
      case 'End':
        return go(list.length - 1)
      case 'Escape':
        e.preventDefault()
        return closeMenu(true)
      case 'Tab':
        return closeMenu(false)
    }
  })

  main.addEventListener('click', (e) => {
    e.preventDefault()
    e.stopPropagation()
    if (!e.isTrusted || !target) return
    samePage()
    const v = of(target)
    // The button names an exact choice: that one. Else the choices.
    if (menu.hidden && hint.textContent && recommended(v)) return void send(v, recommended(v))
    if (menu.hidden) openMenu()
    else closeMenu(true)
  })
  caret.addEventListener('click', (e) => {
    e.preventDefault()
    e.stopPropagation()
    if (!e.isTrusted) return
    if (!menu.hidden) return closeMenu(true)
    samePage()
    openMenu()
  })
  caret.addEventListener('keydown', (e) => {
    if (e.key === 'ArrowDown' && e.isTrusted) {
      e.preventDefault()
      openMenu()
    }
  })

  // ── placement and visibility ─────────────────────────────────────────────
  let hideTimer = null
  function keepOpen(ms = 3000) {
    clearTimeout(hideTimer)
    hideTimer = setTimeout(hide, ms)
  }

  function hide() {
    // An open menu is closed by the person, or with its video.
    if (!menu.hidden && target && target.isConnected) return keepOpen(1200)
    bar.classList.remove('show')
    closeMenu(false)
    clearTimeout(hideTimer)
    toast.hidden = true
    // Out of the page once it has faded: a page cannot find the tab's host
    // element while the tab is not shown (ENG-084).
    hideTimer = setTimeout(() => {
      if (!bar.classList.contains('show') && host.parentNode) host.remove()
    }, 400)
  }

  function place(video) {
    const r = video.getBoundingClientRect()
    if (r.width < 160 || r.height < 90 || r.bottom < 0 || r.top > innerHeight) return false
    bar.style.top = Math.max(8, r.top + 10) + 'px'
    if (dir === 'rtl') {
      bar.style.right = ''
      bar.style.left = Math.max(8, r.left + 10) + 'px'
    } else {
      bar.style.left = ''
      bar.style.right = Math.max(8, innerWidth - r.right + 10) + 'px'
    }
    return true
  }

  /** In fullscreen only what is inside the fullscreen element shows. */
  function attach() {
    const fs = document.fullscreenElement
    const parent = fs && fs.tagName !== 'VIDEO' ? fs : document.documentElement
    if (host.parentNode !== parent) parent.appendChild(host)
  }

  /** The next page view, or another source in the player: read afresh. */
  function forget(video) {
    const v = known.get(video)
    if (!v) return
    reset(v)
    if (video !== target) return
    nameButton(v)
    if (!menu.hidden) {
      shown = null
      changed(v)
      menu.focus({ preventScroll: true })
      read(video)
    }
  }

  function showFor(video) {
    if (!enabled || !video) return
    // The menu is about one video until it is closed.
    if (!menu.hidden && target && target !== video && target.isConnected) return
    samePage()
    target = video
    nameButton(of(video))
    attach()
    if (!place(video)) return
    bar.classList.add('show')
    if (menu.hidden) keepOpen()
  }

  // ── players inside shadow roots ──────────────────────────────────────────
  // Media events do not leave a shadow root and `videos` does not see into
  // one. Its videos are found when the pointer is over it, and it is listened
  // to from then on. A closed one opens only through the browser's own
  // function for extensions, where there is one.
  const roots = new WeakSet()

  function shadowOf(n) {
    if (n === host) return null
    if (n.shadowRoot) return n.shadowRoot
    try {
      if (!n.localName || !n.localName.includes('-')) return null
      if (typeof n.openOrClosedShadowRoot === 'object') return n.openOrClosedShadowRoot
      return ext.dom && ext.dom.openOrClosedShadowRoot ? ext.dom.openOrClosedShadowRoot(n) : null
    } catch (_) {
      return null
    }
  }

  function listen(where) {
    if (roots.has(where)) return
    roots.add(where)
    where.addEventListener('playing', onPlaying, true)
    where.addEventListener('loadstart', onSource, true)
  }

  /** The video under the pointer, through any overlay the player puts on it. */
  function videoAt(x, y, where = document, depth = 0) {
    for (const n of where.elementsFromPoint(x, y)) {
      if (n.tagName === 'VIDEO') return n
      if (n === host) return target
      const inner = depth < 6 ? shadowOf(n) : null
      if (inner && inner !== where) {
        listen(inner)
        const v = videoAt(x, y, inner, depth + 1)
        if (v) return v
      }
    }
    return null
  }

  /** Whether the pointer is over a shadow root: cheap, from the event itself. */
  function overShadow(e) {
    const path = typeof e.composedPath === 'function' ? e.composedPath() : []
    return path.some((n) => n && n.nodeType === 11 && n !== root) || !!(e.target && e.target.nodeType === 1 && shadowOf(e.target))
  }

  let lastMove = 0
  document.addEventListener(
    'mousemove',
    (e) => {
      if (!enabled) return
      const now = Date.now()
      if (now - lastMove < 120) return
      lastMove = now
      if (videos.length === 0 && !overShadow(e)) return
      const v = videoAt(e.clientX, e.clientY)
      if (v) showFor(v)
    },
    { passive: true }
  )
  function onPlaying(e) {
    if (e.target && e.target.tagName === 'VIDEO') {
      played.add(e.target)
      showFor(e.target)
    }
  }
  /** The player loads another source: what was read is for the last one. */
  function onSource(e) {
    if (!e.target || e.target.tagName !== 'VIDEO') return
    of(e.target).since = Date.now()
    forget(e.target)
  }
  document.addEventListener('playing', onPlaying, true)
  document.addEventListener('loadstart', onSource, true)
  // A click anywhere else closes the menu; the page still gets the click.
  document.addEventListener('pointerdown', (e) => !menu.hidden && e.isTrusted && e.target !== host && closeMenu(false), { capture: true, passive: true })
  document.addEventListener('fullscreenchange', () => {
    // Only a tab that is showing follows the video into fullscreen.
    if (!enabled || !target || !bar.classList.contains('show')) return
    attach()
    place(target)
  })
  window.addEventListener('scroll', () => target && bar.classList.contains('show') && place(target), { passive: true })
  window.addEventListener('resize', () => target && bar.classList.contains('show') && place(target), { passive: true })
  bar.addEventListener('mouseenter', () => clearTimeout(hideTimer))
  bar.addEventListener('mouseleave', () => menu.hidden && keepOpen(1200))
  // A notice from the context menu, about the video the user right-clicked.
  try {
    ext.runtime.onMessage.addListener((msg, sender) => {
      if (!sender || sender.id !== ext.runtime.id || !msg || msg.type !== 'voltget_notice') return
      samePage()
      clearTimeout(hideTimer)
      if (!host.isConnected) attach()
      if (!(target && place(target))) {
        bar.style.top = '12px'
        bar.style.left = dir === 'rtl' ? '12px' : ''
        bar.style.right = dir === 'rtl' ? '' : '12px'
      }
      bar.classList.add('show')
      if (msg.state === 'asking') showToast(t('vtAsking'))
      else if (msg.state === 'started') showToast(t('vtStarted'))
      else showToast(words({ state: String(msg.state || 'error'), code: typeof msg.code === 'string' ? msg.code : undefined, reason: msg.reason }), 4000)
    })
  } catch (_) {}

  // A single-page app's next video: what was read is for the last one. The
  // address is compared when the tab is about to show, not on a timer, so an
  // idle frame runs nothing (ENG-084).
  window.addEventListener('popstate', samePage)
  let lastHref = location.href.split('#')[0]
  function samePage() {
    const now = location.href.split('#')[0]
    if (now === lastHref) return
    lastHref = now
    if (target) forget(target)
  }
})()
