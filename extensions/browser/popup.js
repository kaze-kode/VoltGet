// SPDX-License-Identifier: AGPL-3.0-only
// VoltGet extension — popup.
//
// Built with DOM APIs and textContent only: page titles, file names and URLs
// shown here come from websites and are never parsed as HTML.
'use strict'

const ext = VG.ext
const $ = (id) => document.getElementById(id)
const send = (msg) =>
  new Promise((resolve) => {
    try {
      ext.runtime.sendMessage(msg, (r) => resolve(ext.runtime.lastError ? null : r))
    } catch (_) {
      resolve(null)
    }
  })

const PANELS = ['panelHost', 'panelPair', 'panelMain', 'panelPermission']
function show(panel) {
  for (const p of PANELS) $(p).hidden = p !== panel
}

function setStatus(kind, text) {
  $('dot').className = 'dot ' + kind
  $('statusText').textContent = text
}

function el(tag, props = {}, children = []) {
  const node = document.createElement(tag)
  for (const [k, v] of Object.entries(props)) {
    if (k === 'text') node.textContent = v
    else if (k === 'className') node.className = v
    else node.setAttribute(k, v)
  }
  for (const c of children) node.appendChild(c)
  return node
}

// ── pairing ────────────────────────────────────────────────────────────────

let pollTimer = null

async function startPairing() {
  $('pairBtn').disabled = true
  $('pairText').textContent = 'Asking VoltGet…'
  const r = await send({ type: 'pair_start' })
  if (!r || !r.ok) {
    $('pairBtn').disabled = false
    $('pairText').textContent =
      r && r.reason === 'host_missing'
        ? "VoltGet isn't installed for this browser."
        : r && r.reason === 'app_unavailable'
          ? "VoltGet didn't start. Open it, then try again."
          : "Couldn't reach VoltGet. Make sure it is running, then try again."
    return
  }
  const pending = r.pending
  await ext.storage.session.set({ pairing: { id: pending.pairing_id, code: pending.code, until: Date.now() + pending.expires_in_secs * 1000 } })
  showCode(pending.code)
  poll(pending.pairing_id)
}

function showCode(code) {
  $('pairText').textContent = 'VoltGet is asking you to approve this browser.'
  $('pairCode').textContent = code
  $('pairCode').hidden = false
  $('pairHint').hidden = false
  $('pairBtn').hidden = true
}

function poll(pairingId) {
  clearTimeout(pollTimer)
  pollTimer = setTimeout(async () => {
    const r = await send({ type: 'pair_poll', pairingId })
    if (r && r.ok && r.state === 'pair_pending') return poll(pairingId)
    await ext.storage.session.remove('pairing')
    if (r && r.ok && r.state === 'paired') return init()
    $('pairCode').hidden = true
    $('pairHint').hidden = true
    $('pairBtn').hidden = false
    $('pairBtn').disabled = false
    $('pairText').textContent =
      r && r.state === 'pair_denied' ? 'The request was declined in VoltGet.' : 'The request expired. Try again.'
  }, 1500)
}

// ── page media ─────────────────────────────────────────────────────────────

/** Runs in the page (injected on demand). Must be self-contained. */
function collectPageMedia() {
  const MEDIA = /\.(mp4|mkv|webm|mov|m4v|mp3|m4a|flac|wav|ogg|pdf|epub|zip|rar|7z|tar|gz|exe|msi|iso|dmg|apk)(\?|#|$)/i
  const seen = new Set()
  const out = []
  const push = (url, name, meta, kind) => {
    if (!url || seen.has(url) || !/^https?:/i.test(url) || out.length >= 60) return
    seen.add(url)
    out.push({ url, name: String(name || '').slice(0, 200), meta: String(meta || '').slice(0, 40), kind })
  }
  for (const m of document.querySelectorAll('video, audio, video source, audio source')) {
    const src = m.currentSrc || m.src || m.getAttribute('src')
    if (src && !src.startsWith('blob:')) {
      const v = m.closest('video')
      // Safari-style players put the HLS playlist itself in src.
      const manifest = /\.m3u8(\?|#|$)/i.test(src) ? 'hls' : /\.mpd(\?|#|$)/i.test(src) ? 'dash' : null
      push(src, '', v && v.videoHeight ? v.videoHeight + 'p' : m.tagName === 'AUDIO' ? 'Audio' : 'Video', manifest || (v ? 'video' : 'audio'))
    }
  }
  // Links the page shows: a hidden link is not something the user can see
  // they are downloading.
  for (const a of document.querySelectorAll('a[href]')) {
    if (MEDIA.test(a.href) && a.getClientRects().length > 0) push(a.href, (a.getAttribute('download') || a.textContent || '').trim(), '', 'file')
  }
  return { title: document.title.slice(0, 200), items: out }
}

// Lucide-style line icons (24 × 24, 2 px stroke), drawn with DOM calls.
const ICONS = {
  film: ['M3 5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z', 'M7 3v18', 'M17 3v18', 'M3 12h18', 'M3 7.5h4', 'M3 16.5h4', 'M17 7.5h4', 'M17 16.5h4'],
  music: ['M9 18V5l12-2v13', 'M3 18a3 3 0 1 0 6 0a3 3 0 1 0-6 0', 'M15 16a3 3 0 1 0 6 0a3 3 0 1 0-6 0'],
  file: ['M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7z', 'M14 2v4a2 2 0 0 0 2 2h4'],
  layers: ['M12 2 2 7l10 5 10-5-10-5z', 'M2 17l10 5 10-5', 'M2 12l10 5 10-5'],
  download: ['M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4', 'M7 10l5 5 5-5', 'M12 15V3'],
  chevron: ['M6 9l6 6 6-6'],
  lock: ['M7 11V7a5 5 0 0 1 10 0v4', 'M5 13a2 2 0 0 1 2-2h10a2 2 0 0 1 2 2v7a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2z'],
  live: ['M12 12h.01', 'M16.24 7.76a6 6 0 0 1 0 8.49', 'M7.76 16.24a6 6 0 0 1 0-8.49', 'M19.07 4.93a10 10 0 0 1 0 14.14', 'M4.93 19.07a10 10 0 0 1 0-14.14'],
  alert: ['M12 22a10 10 0 1 0 0-20 10 10 0 0 0 0 20z', 'M12 8v4', 'M12 16h.01'],
  clock: ['M12 22a10 10 0 1 0 0-20 10 10 0 0 0 0 20z', 'M12 6v6l4 2'],
  check: ['M20 6 9 17l-5-5'],
  refresh: ['M3 12a9 9 0 0 1 9-9 9.75 9.75 0 0 1 6.74 2.74L21 8', 'M21 3v5h-5', 'M21 12a9 9 0 0 1-9 9 9.75 9.75 0 0 1-6.74-2.74L3 16', 'M8 16H3v5']
}
const SVG = 'http://www.w3.org/2000/svg'
function icon(name, size = 16) {
  const svg = document.createElementNS(SVG, 'svg')
  for (const [k, v] of Object.entries({ viewBox: '0 0 24 24', width: size, height: size, fill: 'none', stroke: 'currentColor', 'stroke-width': 2, 'stroke-linecap': 'round', 'stroke-linejoin': 'round', 'aria-hidden': 'true', class: 'icon' })) {
    svg.setAttribute(k, String(v))
  }
  for (const d of ICONS[name] || []) {
    const p = document.createElementNS(SVG, 'path')
    p.setAttribute('d', d)
    svg.appendChild(p)
  }
  return svg
}

const KIND_ICON = { hls: 'layers', dash: 'layers', video: 'film', audio: 'music', file: 'file' }
/** Manifests read at most per popup opening. */
const MAX_MANIFESTS = 8

let tab = null
let items = []
/** Per item: a parsed manifest, `null` (could not be read), or `undefined` (reading). */
let infos = []
/** Items whose manifest is not read here: a signed or expiring link (`mayRead`). */
let unread = new Set()
/** Per item: { open, quality, sent }. Survives a re-render when a manifest arrives. */
let rows = []
/** VoltGet can combine separate video and audio (it has FFmpeg). */
let canMux = true
/** VoltGet reads the streams itself; else (an older one) they are read here. */
let voltgetReads = false
/** Readings under way, one port each: closed by the next scan, or with the popup. */
let ports = []
/** Bumped by every scan; late answers from an earlier scan are dropped. */
let loadGeneration = 0

async function sendItem(i, quality, button) {
  const m = items[i]
  const generation = loadGeneration
  button.disabled = true
  const r = await send({ type: 'add', tabId: tab.id, items: [{ url: m.url, kind: VG.panel.protocolKind(m.kind), quality }] })
  // A rescan while this was on its way replaced the rows.
  if (generation !== loadGeneration) return
  if (r && r.ok) {
    rows[i].sent = true
    render()
  } else {
    button.disabled = false
    notice(failureText(r))
  }
}

function actionButton(label, iconName, className, onClick, extra = {}) {
  const b = el('button', Object.assign({ className: 'btn btn-sm ' + className, type: 'button' }, extra))
  if (iconName) b.appendChild(icon(iconName, 14))
  b.appendChild(el('span', { text: label }))
  b.addEventListener('click', onClick)
  return b
}

// ── streams, as VoltGet reads them ─────────────────────────────────────────
//
// The same reading and the same choices as the button over the video
// (lib/videos.js), so the two never disagree about what can be had.

const isStream = (m) => m.kind === 'hls' || m.kind === 'dash'

function readStream(i) {
  const state = rows[i]
  state.read = 'reading'
  state.why = ''
  const port = ext.runtime.connect({ name: 'voltget-media' })
  ports.push(port)
  const end = (read, why) => {
    if (state.read !== 'reading') return
    state.read = read
    state.why = why || ''
    port.disconnect()
    if (rows[i] === state) render()
  }
  port.onMessage.addListener((r) => {
    if (r.type === 'progress') state.analysis = r.analysis
    if (r.type === 'done') {
      if (!r.ok) return end(state.analysis ? 'done' : 'failed', r.reason || READ_FAILED[r.code || r.state] || READ_FAILED.error)
      if (r.analysis.state !== 'ready' && r.analysis.state !== 'live') return end('failed', r.analysis.reason || READ_FAILED.error)
      state.analysis = r.analysis
      return end('done')
    }
    if (rows[i] === state) render()
  })
  port.onDisconnect.addListener(() => end(state.analysis ? 'done' : 'failed', READ_FAILED.disconnected))
  port.postMessage({ type: 'analyze', tabId: tab.id, url: items[i].url })
}

const READ_FAILED = {
  disconnected: "Couldn't reach VoltGet. Make sure it is running.",
  timed_out: 'Reading this video took too long.',
  busy: 'Too many videos are being read. Try again in a moment.',
  private_disabled: 'Sending from private windows is turned off.',
  unpaired: 'This browser is no longer connected to VoltGet.',
  error: "VoltGet couldn't read this stream."
}

const PROCESS_NOTE = { merge: 'video and audio joined, no quality loss', remux: 'repackaged, no quality loss' }

function sizeText(s) {
  if (!s || !s.bytes || s.exactness === 'unknown') return ''
  const b = s.bytes
  const text = b >= 1e9 ? (b / 1e9).toFixed(1) + ' GB' : b >= 1e6 ? Math.round(b / 1e6) + ' MB' : Math.max(1, Math.round(b / 1e3)) + ' KB'
  return s.exactness === 'exact' ? text : '≈ ' + text
}

function optionsOf(a) {
  return [...((a && a.video) || []), ...((a && a.audio) || [])]
}

async function sendChoice(i, option, output, button) {
  const state = rows[i]
  button.disabled = true
  const choice = { analysis_id: state.analysis.analysis_id, option_id: option.id }
  if ((option.outputs || []).length) choice.output = output
  const r = await send({ type: 'media_choice', tabId: tab.id, choice })
  if (rows[i] !== state) return
  if (r && r.ok) state.sent = true
  else {
    button.disabled = false
    if (r && r.state === 'expired') readStream(i)
    notice(r && r.state === 'expired' ? 'Those choices had expired. Reading them again.' : (r && r.reason) || "Couldn't reach VoltGet. Make sure it is running.")
  }
  render()
}

/** The rest of a stream's card, from VoltGet's own reading. */
function streamBody(i, li) {
  const state = rows[i]
  const all = optionsOf(state.analysis)
  if (!all.length) {
    if (state.read === 'reading') li.appendChild(el('div', { className: 'line line-muted' }, [el('span', { className: 'spinner', 'aria-hidden': 'true' }), el('span', { text: 'Reading qualities…' })]))
    else {
      if (state.why) li.appendChild(el('div', { className: 'line line-warn' }, [icon('alert', 13), el('span', { text: state.why })]))
      li.appendChild(el('div', { className: 'card-actions' }, [actionButton(state.read === 'failed' ? 'Try again' : 'Read qualities', state.read === 'failed' ? 'refresh' : 'layers', 'btn-secondary', () => {
        readStream(i)
        render()
      })]))
    }
    return li
  }
  const best = all.find((o) => o.recommended) || all[0]
  const line = (o, id) => {
    const as = (o.outputs || []).find((x) => x.id === id) || (o.outputs || [])[0]
    const type = as && as.container && !['auto', 'audio'].includes(as.container) ? as.container.toUpperCase() : ''
    return [type, sizeText(o.size), as && PROCESS_NOTE[as.processing]].filter(Boolean).join(' · ')
  }
  li.appendChild(el('div', { className: 'line line-best' }, [el('span', { className: 'best-label', text: [best.label, line(best, 'original')].filter(Boolean).join(' · ') })]))
  const toggle = actionButton('Choose quality', 'chevron', 'btn-secondary toggle', () => {
    state.open = !state.open
    render()
  }, { 'aria-expanded': String(!!state.open) })
  li.appendChild(el('div', { className: 'card-actions' }, [actionButton('Download Best', 'download', 'btn-primary', (e) => sendChoice(i, best, 'original', e.currentTarget)), toggle]))
  if (!state.open) return li

  const picked = all.find((o) => o.id === state.option) || best
  const group = el('div', { className: 'qualities', role: 'radiogroup', 'aria-label': 'Quality' })
  const radio = (name, value, on, words, change) => {
    const input = el('input', { type: 'radio', name, value })
    input.checked = on
    input.addEventListener('change', change)
    return el('label', { className: 'q' }, [input, el('span', { className: 'q-text' }, words.filter(Boolean).map((w, n) => el('span', { className: n ? 'q-note' : 'q-label', text: w })))])
  }
  for (const o of all) {
    group.appendChild(radio('q' + i, o.id, o === picked, [o.label, line(o, state.output || 'original')], () => {
      state.option = o.id
      if (!(o.outputs || []).some((x) => x.id === state.output)) state.output = 'original'
      render()
    }))
  }
  if (state.read === 'reading') group.appendChild(el('p', { className: 'q-hint', text: 'Looking for more choices…' }))
  li.appendChild(group)
  const outputs = picked.outputs || []
  if (outputs.length > 1) {
    const types = el('div', { className: 'qualities', role: 'radiogroup', 'aria-label': 'Save as' })
    types.appendChild(el('p', { className: 'q-hint', text: 'Save as' }))
    for (const x of outputs) {
      types.appendChild(radio('o' + i, x.id, x.id === (state.output || 'original'), [x.id === 'original' ? `Original (${x.container.toUpperCase()})` : x.id.toUpperCase(), PROCESS_NOTE[x.processing]], () => {
        state.output = x.id
        render()
      }))
    }
    li.appendChild(types)
  }
  li.appendChild(el('div', { className: 'card-actions' }, [actionButton('Send to VoltGet', 'download', 'btn-primary', (e) => sendChoice(i, picked, state.output || 'original', e.currentTarget))]))
  return li
}

function renderCard(i) {
  const m = items[i]
  const state = rows[i]
  const reading = (m.kind === 'hls' || m.kind === 'dash') && infos[i] === undefined
  const c = VG.panel.card(m, infos[i] === undefined ? null : infos[i], { canMux })
  const head = el('div', { className: 'card-head' }, [
    el('span', { className: 'kind ' + (c.sendKind === 'stream' ? 'kind-stream' : '') }, [icon(KIND_ICON[m.kind] || 'file', 16)]),
    el('div', { className: 'meta' }, [
      el('div', { className: 'title-row' }, [
        // The tooltip shows where the file is, never the query: that is where
        // signatures, tokens and session ids live.
        el('span', { className: 'title', text: c.title, title: c.where }),
        el('span', { className: 'tag', text: c.badge })
      ]),
      el('div', { className: 'sub', text: c.details.join(' · ') })
    ])
  ])
  const li = el('li', { className: 'card' + (state.sent ? ' sent' : '') }, [head])
  if (c.link) {
    li.appendChild(el('div', { className: 'line ' + (c.link === 'Link expired' ? 'line-warn' : 'line-muted') }, [icon('clock', 13), el('span', { text: c.link })]))
  }

  const o = c.offer
  if (state.sent) {
    li.appendChild(el('div', { className: 'line line-ok' }, [icon('check', 13), el('span', { text: 'Sent to VoltGet' })]))
    return li
  }
  if (voltgetReads && m.seen && isStream(m)) return streamBody(i, li)
  if (!o) {
    li.appendChild(el('div', { className: 'card-actions' }, [actionButton('Send to VoltGet', 'download', 'btn-secondary', (e) => sendItem(i, null, e.currentTarget))]))
    return li
  }
  if (reading) {
    li.appendChild(el('div', { className: 'line line-muted' }, [el('span', { className: 'spinner', 'aria-hidden': 'true' }), el('span', { text: 'Reading qualities…' })]))
  } else if (!o.best) {
    li.appendChild(el('div', { className: 'line line-warn' }, [icon(o.status === 'live' ? 'live' : o.status === 'drm' ? 'lock' : 'alert', 13), el('span', { text: o.reason })]))
    return li
  } else {
    const unknown = unread.has(i)
      ? 'Signed link: VoltGet reads its qualities when the download starts'
      : infos[i] === null
        ? 'Qualities not readable here; VoltGet picks the best'
        : 'VoltGet picks the best'
    const parts = [o.status === 'unknown' ? unknown : o.best.label]
    if (o.best.note) parts.push(o.best.note)
    li.appendChild(el('div', { className: 'line line-best' }, [el('span', { className: 'best-label', text: parts.join(' · ') })]))
  }

  const actions = el('div', { className: 'card-actions' })
  actions.appendChild(actionButton('Download Best', 'download', 'btn-primary', (e) => sendItem(i, 'best', e.currentTarget), reading ? { disabled: 'disabled' } : {}))
  if (o.choices.length) {
    const toggle = actionButton('Choose quality', 'chevron', 'btn-secondary toggle', () => {
      state.open = !state.open
      render()
    }, { 'aria-expanded': String(!!state.open) })
    actions.appendChild(toggle)
  }
  li.appendChild(actions)

  if (state.open && o.choices.length) {
    const name = 'q' + i
    if (!o.choices.some((ch) => ch.quality === state.quality)) state.quality = o.choices[0].quality
    const group = el('div', { className: 'qualities', role: 'radiogroup', 'aria-label': 'Quality' })
    for (const ch of o.choices) {
      const input = el('input', { type: 'radio', name, value: ch.quality })
      input.checked = ch.quality === state.quality
      input.addEventListener('change', () => {
        state.quality = ch.quality
      })
      const text = [el('span', { className: 'q-label', text: ch.label })]
      if (ch.quality === 'best') text.push(el('span', { className: 'tag tag-accent', text: 'Best' }))
      if (ch.note) text.push(el('span', { className: 'q-note', text: ch.note }))
      group.appendChild(el('label', { className: 'q' }, [input, el('span', { className: 'q-text' }, text)]))
    }
    if (o.hidden) {
      group.appendChild(el('p', { className: 'q-hint', text: o.hidden === 1 ? '1 more quality is on this page; VoltGet can only be asked for the ones above.' : `${o.hidden} more qualities are on this page; VoltGet can only be asked for the ones above.` }))
    }
    if (o.tracks.audio > 1 || o.tracks.subtitles) {
      group.appendChild(el('p', { className: 'q-hint', text: 'VoltGet picks the audio language; subtitles are not taken from the browser yet.' }))
    }
    group.appendChild(el('div', { className: 'card-actions' }, [actionButton('Send to VoltGet', 'download', 'btn-primary', (e) => sendItem(i, state.quality, e.currentTarget))]))
    li.appendChild(group)
  }
  return li
}

function renderGroup(listId, sectionId, countId, indexes) {
  const list = $(listId)
  // A re-render (more was found) keeps the keyboard where it was.
  const at = document.activeElement
  const again = at && list.contains(at) && at.name ? `input[name="${CSS.escape(at.name)}"][value="${CSS.escape(at.value)}"]` : null
  list.replaceChildren(...indexes.map(renderCard))
  const now = again && list.querySelector(again)
  if (now) now.focus()
  $(sectionId).hidden = indexes.length === 0
  $(countId).textContent = String(indexes.length)
}

/** A stream VoltGet reads is chosen on its own card, not sent with the rest. */
function inSendAll(i) {
  return !rows[i].sent && !(voltgetReads && items[i].seen && isStream(items[i]))
}

function render() {
  const indexes = items.map((_, i) => i)
  const { media, files } = VG.panel.group(items.map((m, i) => Object.assign({}, m, { i })))
  renderGroup('mediaList', 'mediaGroup', 'mediaCount', media.map((m) => m.i))
  renderGroup('fileList', 'fileGroup', 'fileCount', files.map((m) => m.i))
  const unsent = indexes.filter(inSendAll)
  const sendable = VG.panel.sendAll(unsent.map((i) => items[i]), unsent.map((i) => (infos[i] === undefined ? null : infos[i])))
  $('empty').hidden = items.length > 0
  $('all').disabled = sendable.length === 0
  $('allText').textContent = sendable.length > 1 ? `Send all to VoltGet (${sendable.length})` : 'Send all to VoltGet'
  $('all').hidden = items.length < 2
}

function failureText(r) {
  if (!r) return "Couldn't reach VoltGet."
  if (r.reason === 'private_disabled') return 'Sending from private windows is turned off.'
  if (r.reason === 'unpaired' || r.reason === 'unauthorized') return 'This browser is no longer connected to VoltGet.'
  if (r.results) return (r.results.find((x) => x.error) || {}).error || 'VoltGet could not add that.'
  return "Couldn't reach VoltGet. Make sure it is running."
}

function notice(text) {
  $('notice').textContent = text
  $('notice').hidden = !text
}

/**
 * Reads the qualities of the detected manifests, a few at a time, and
 * re-renders as each arrives. Not in private windows: the popup's requests
 * would leave the private session (see lib/panel.js readManifest).
 */
function readManifests(generation) {
  let budget = MAX_MANIFESTS
  items.forEach((m, i) => {
    if (m.kind !== 'hls' && m.kind !== 'dash') return
    if (voltgetReads && m.seen) {
      // A single-use or short-lived address is not spent on looking: that one
      // is read when the person asks.
      if (VG.panel.mayRead(m) && budget-- > 0) readStream(i)
      return
    }
    // A signed or expiring link is left for VoltGet to fetch: reading it
    // here could spend a single-use or short-lived address.
    if (!VG.panel.mayRead(m)) {
      infos[i] = null
      unread.add(i)
      return
    }
    if (tab.incognito || budget-- <= 0) {
      infos[i] = null
      return
    }
    VG.panel.readManifest(m).then((info) => {
      if (generation !== loadGeneration) return
      infos[i] = info
      render()
    })
  })
}

async function loadMedia() {
  const generation = ++loadGeneration
  for (const p of ports) p.disconnect()
  ports = []
  items = []
  infos = []
  unread = new Set()
  rows = []
  notice('')
  if (!tab || !VG.isHttp(tab.url)) return render()
  // A video site's page itself is not listed here: VoltGet reads such a page
  // with its site reader through the right-click video choice (menus.js).
  // What the page actually plays (a file or a stream) is below.
  const found = []
  try {
    const [res] = await ext.scripting.executeScript({ target: { tabId: tab.id }, func: collectPageMedia })
    const page = res && res.result
    for (const m of (page && page.items) || []) found.push({ url: m.url, kind: m.kind, name: m.name, meta: m.meta })
  } catch (_) {
    // Pages the browser does not let extensions script (store pages, PDFs).
  }
  const sniffed = await send({ type: 'tab_media', tabId: tab.id })
  for (const m of (sniffed && sniffed.items) || []) {
    found.push({ url: m.url, kind: m.kind, size: m.size, name: '', meta: '', signed: m.signed, expiring: m.expiring, expiresAt: m.expiresAt })
  }
  if (generation !== loadGeneration) return
  // One row per resource: the page's link and the request the player made
  // for it, or two signatures of one manifest, are the same download.
  items = VG.sources.dedupe(found)
  // Only what the browser saw the tab load can be read by VoltGet's analysis.
  const loaded = new Set(((sniffed && sniffed.items) || []).map((m) => VG.sources.identity(m.url) || m.url))
  for (const m of items) m.seen = loaded.has(VG.sources.identity(m.url) || m.url)
  infos = items.map(() => undefined)
  unread = new Set()
  rows = items.map(() => ({ open: false, quality: 'best', sent: false }))
  render()
  readManifests(generation)
}

// ── settings ───────────────────────────────────────────────────────────────

async function bindToggles(settings) {
  const host = tab && VG.isHttp(tab.url) ? VG.hostOf(tab.url) : ''
  $('host').textContent = host || 'this site'
  const siteRule = host ? (await send({ type: 'site_get', host })).rule : undefined
  $('siteToggle').checked = siteRule !== undefined ? siteRule : settings.capture
  $('siteToggle').disabled = !host
  $('captureToggle').checked = settings.capture
  $('privateToggle').checked = settings.capturePrivate
  $('grabberToggle').checked = settings.grabber
  $('clicksToggle').checked = settings.modifierClicks

  $('siteToggle').onchange = (e) => send({ type: 'site_set', host, rule: e.target.checked })
  $('captureToggle').onchange = (e) => send({ type: 'settings_set', patch: { capture: e.target.checked } })
  $('privateToggle').onchange = (e) => send({ type: 'settings_set', patch: { capturePrivate: e.target.checked } })
  $('grabberToggle').onchange = (e) => send({ type: 'settings_set', patch: { grabber: e.target.checked } })
  $('clicksToggle').onchange = (e) => send({ type: 'settings_set', patch: { modifierClicks: e.target.checked } })
  bindSnooze(settings)
  $('more').onclick = () => ext.runtime.openOptionsPage()
}

/** A break from capture: every download stays with the browser for a while. */
const SNOOZE_MINUTES = 10

function bindSnooze(settings) {
  const until = settings.snoozeUntil || 0
  const on = until > Date.now()
  $('snoozeText').textContent = on
    ? 'Browser downloads until ' + new Date(until).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' })
    : ''
  $('snooze').textContent = on ? 'Capture again now' : `Let the browser download for ${SNOOZE_MINUTES} min`
  $('snooze').onclick = async () => {
    const r = await send({ type: 'settings_set', patch: { snoozeUntil: on ? 0 : Date.now() + SNOOZE_MINUTES * 60_000 } })
    if (r && r.settings) bindSnooze(r.settings)
  }
}

// ── start ──────────────────────────────────────────────────────────────────

async function init() {
  $('version').textContent = 'v' + VG.VERSION + ' · KazeKode'
  clearTimeout(pollTimer)

  // Firefox grants MV3 host access only when the user agrees to it.
  const hostAccess = await ext.permissions.contains({ origins: ['http://*/*', 'https://*/*'] }).catch(() => true)
  if (!hostAccess) {
    setStatus('warn', 'Needs access')
    show('panelPermission')
    $('grantBtn').onclick = async () => {
      const granted = await ext.permissions.request({ origins: ['http://*/*', 'https://*/*'] }).catch(() => false)
      if (granted) init()
    }
    return
  }

  const status = await send({ type: 'status' })
  if (!status) {
    setStatus('off', 'Unavailable')
    show('panelHost')
    return
  }
  if (status.reason === 'host_missing' || status.hostState === 'host_missing') {
    setStatus('off', 'Not installed')
    show('panelHost')
    return
  }

  $('unpair').hidden = !status.paired
  if (!status.paired) {
    setStatus(status.reachable ? 'warn' : 'off', status.reachable ? 'Not connected' : 'Not running')
    show('panelPair')
    $('pairBtn').onclick = startPairing
    const { pairing } = await ext.storage.session.get('pairing')
    if (pairing && pairing.until > Date.now()) {
      showCode(pairing.code)
      poll(pairing.id)
    }
    return
  }

  voltgetReads = status.reads === true
  canMux = status.ffmpeg !== false || !status.reachable
  setStatus(status.reachable ? 'ok' : 'warn', status.reachable ? 'Connected' : 'VoltGet not running')
  show('panelMain')
  ;[tab] = await ext.tabs.query({ active: true, currentWindow: true })
  await bindToggles(status.settings)
  if (!$('refresh').querySelector('svg')) $('refresh').prepend(icon('refresh', 14))
  $('refresh').onclick = loadMedia
  $('all').onclick = async () => {
    $('all').disabled = true
    // Files as they are, streams at Best, never one the panel marked as not
    // downloadable (DRM, live), never one already sent.
    const unsent = items.map((_, i) => i).filter(inSendAll)
    const sent = VG.panel.sendAll(unsent.map((i) => items[i]), unsent.map((i) => (infos[i] === undefined ? null : infos[i])))
    const r = await send({ type: 'add', tabId: tab.id, items: sent })
    const after = VG.panel.afterSendAll(sent, r)
    if (after.close) window.close()
    else {
      // Round 97 (B11): what VoltGet took is marked; the refusal is shown.
      for (const i of unsent) if (after.isTaken(items[i].url)) rows[i].sent = true
      render()
      notice(failureText(r))
    }
  }
  $('unpair').onclick = async () => {
    await send({ type: 'unpair' })
    init()
  }
  await loadMedia()
}

init()
