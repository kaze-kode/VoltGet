// SPDX-License-Identifier: AGPL-3.0-only
// The VoltGet video tab (grabber.js) in a DOM (jsdom, from apps/desktop's
// dev dependencies): what it shows for each answer the background gives,
// and what it sends. Two test-only measures, neither in the product: the
// closed shadow root is captured as it is made, and events are marked
// trusted and dispatched through jsdom's own implementation objects (the tab ignores
// untrusted input, as it must).
//
// Regression for the Stage A finding: a playing video whose player gives no
// downloadable source was told "Play the video first, then try again".
//
//   node --test extensions/tests/*.test.js   (needs `npm ci` in apps/desktop)
'use strict'
const test = require('node:test')
const assert = require('node:assert/strict')
const fs = require('node:fs')
const path = require('node:path')

const DESKTOP = path.join(__dirname, '..', '..', 'apps', 'desktop', 'node_modules')
let JSDOM, utils
try {
  ;({ JSDOM } = require(path.join(DESKTOP, 'jsdom')))
  utils = require(path.join(DESKTOP, 'jsdom', 'lib', 'jsdom', 'living', 'generated', 'utils.js'))
} catch (e) {
  // Not skipped: a missing dependency fails these tests and says how to fix it.
  throw new Error('grabber.test.js needs jsdom: run `npm ci` in apps/desktop first (' + e.message + ')')
}

// Every window opened, closed after each test: the tab's own timer would keep Node alive.
const opened = []
test.afterEach(() => {
  while (opened.length) opened.pop().window.close()
})

const GRABBER = fs.readFileSync(path.join(__dirname, '..', 'browser', 'grabber.js'), 'utf8')
const READY = {
  analysis_id: 'c'.repeat(32),
  state: 'ready',
  video: [
    { id: 'v1', kind: 'video', label: '1080p · H.264 · AAC', recommended: true, height: 1080, size: { exactness: 'estimated', bytes: 90_000_000 } },
    { id: 'v2', kind: 'video', label: '720p · VP9 · Opus', recommended: false, height: 720, size: { exactness: 'exact', bytes: 40_000_000 } }
  ],
  audio: [
    { id: 'a1', kind: 'audio_original', label: 'Original audio · Opus 160 kbps', size: { exactness: 'unknown' } },
    { id: 'm1', kind: 'audio_mp3', preset: 'standard', label: 'MP3 · Standard (~190 kbps)', size: { exactness: 'estimated', bytes: 5_000_000 } }
  ],
  audio_languages: ['en', 'ar'],
  subtitles: [{ key: 'en', language: 'en', automatic: false, formats: ['vtt'] }, { key: 'ar-orig', language: 'ar', automatic: true, formats: ['vtt'] }]
}

/** A page with one video, the grabber loaded, and a background answering `answers`. */
function page(answers, { videoSrc = 'blob:https://site.example/1', playing = true } = {}) {
  const dom = new JSDOM(`<!doctype html><title>A clip</title><body><video src="${videoSrc}"></video></body>`, { url: 'https://site.example/watch/1', runScripts: 'outside-only', pretendToBeVisual: true })
  opened.push(dom)
  const w = dom.window
  const sent = []
  const ports = []
  let root = null
  const attach = w.Element.prototype.attachShadow
  w.Element.prototype.attachShadow = function (o) {
    root = attach.call(this, o)
    return root
  }
  w.chrome = {
    runtime: {
      id: 'ext',
      lastError: undefined,
      sendMessage(msg, cb) {
        sent.push(JSON.parse(JSON.stringify(msg)))
        const a = answers[msg.type]
        setTimeout(() => cb(typeof a === 'function' ? a(msg) : a), 0)
      },
      // A reading: `answers.grabber_analyze` is its last answer, or a
      // function given the request and the port's other end (`post`, `gone`).
      connect({ name }) {
        assert.equal(name, 'voltget-media')
        const on = []
        const end = { closed: false, post: (m) => end.closed || on.forEach((f) => f(JSON.parse(JSON.stringify(m)))), drops: [], gone: () => end.drops.forEach((f) => f()) }
        ports.push(end)
        return {
          onMessage: { addListener: (f) => on.push(f) },
          onDisconnect: { addListener: (f) => end.drops.push(f) },
          disconnect: () => (end.closed = true),
          postMessage(msg) {
            sent.push({ ...JSON.parse(JSON.stringify(msg)), type: 'grabber_analyze' })
            const a = answers.grabber_analyze
            const r = typeof a === 'function' ? a(msg, end) : a
            if (r) setTimeout(() => end.post({ type: 'done', ...r }), 0)
          }
        }
      },
      onMessage: { addListener() {} }
    },
    i18n: { getMessage: () => '' }
  }
  w.Intl = Intl
  const video = w.document.querySelector('video')
  video.getBoundingClientRect = () => ({ left: 0, top: 0, right: 640, bottom: 360, width: 640, height: 360 })
  Object.defineProperty(video, 'paused', { get: () => !playing })
  w.eval(GRABBER)
  const fire = (target, type, init = {}) => {
    const E = type.startsWith('key') ? w.KeyboardEvent : type === 'click' || type.startsWith('mouse') ? w.MouseEvent : w.Event
    const ev = new E(type, { bubbles: true, cancelable: true, composed: true, ...init })
    // dispatchEvent() marks every event untrusted (as the DOM says); the
    // implementation's own dispatch is what a real user's input goes through.
    const impl = utils.implForWrapper(ev)
    impl.isTrusted = true
    utils.implForWrapper(target)._dispatch(impl)
  }
  const ui = () => ({
    main: root.querySelector('.main'),
    caret: root.querySelector('.caret'),
    menu: root.querySelector('.menu'),
    toast: root.querySelector('.toast'),
    status: root.querySelector('.menu .status'),
    act: root.querySelector('.menu .head [role="menuitem"]'),
    items: () => [...root.querySelectorAll('[role^="menuitem"]')].map((b) => b.querySelector('.text').textContent),
    labels: () => [...root.querySelectorAll('.menu .label')].map((l) => l.textContent),
    focused: () => root.activeElement && root.activeElement.querySelector && root.activeElement.querySelector('.text') && root.activeElement.querySelector('.text').textContent
  })
  return { dom, w, video, sent, ports, fire, ui }
}

const tick = (ms = 20) => new Promise((r) => setTimeout(r, ms))

test('a playing video whose player gives no downloadable source is never told to play first', async () => {
  const p = page({
    grabber_settings: { ok: true, grabber: true },
    grabber_media: { ok: true, items: [] },
    grabber_analyze: { ok: true, analysis: { analysis_id: 'd'.repeat(32), state: 'unsupported', video: [], audio: [], reason: null } }
  })
  await tick()
  p.fire(p.video, 'playing')
  p.fire(p.ui().main, 'click')
  await tick(60)
  const text = p.ui().status.textContent
  assert.equal(text, "VoltGet can't download this player's video")
  assert.doesNotMatch(text, /play the video|start the video|play first/i)
  assert.ok(p.sent.some((m) => m.type === 'grabber_analyze'), 'it asked VoltGet instead of guessing')
})

test('only a video that has not played, with nothing loaded for it, is waiting', async () => {
  const p = page({ grabber_settings: { ok: true, grabber: true }, grabber_media: { ok: true, items: [] } }, { playing: false })
  await tick()
  // The pointer over the video is what shows the tab.
  p.w.document.elementsFromPoint = () => [p.video]
  p.fire(p.w.document, 'mousemove', { clientX: 100, clientY: 100 })
  p.fire(p.ui().main, 'click')
  await tick(40)
  assert.equal(p.ui().status.textContent, 'Start the video to find its source')
  assert.ok(!p.sent.some((m) => m.type === 'grabber_analyze'))
})

test('every failure says what it is', async () => {
  for (const [answer, expected] of [
    [{ ok: false, state: 'disconnected' }, "VoltGet isn't running"],
    [{ ok: false, state: 'not_installed' }, "VoltGet isn't installed for this browser"],
    [{ ok: false, state: 'unpaired' }, 'Connect VoltGet from the toolbar button first'],
    [{ ok: false, state: 'update_voltget' }, 'Update VoltGet to download videos'],
    [{ ok: true, analysis: { analysis_id: 'e'.repeat(32), state: 'protected', video: [], audio: [] } }, 'This video is protected (DRM)'],
    [{ ok: true, analysis: { analysis_id: 'e'.repeat(32), state: 'unavailable', video: [], audio: [], reason: 'This video needs a sign-in VoltGet does not have.' } }, 'This video needs a sign-in VoltGet does not have.']
  ]) {
    const p = page({ grabber_settings: { ok: true, grabber: true }, grabber_analyze: answer })
    await tick()
    p.fire(p.video, 'playing')
    p.fire(p.ui().main, 'click')
    await tick(40)
    assert.equal(p.ui().status.textContent, expected)
    assert.ok(!p.ui().menu.hidden, 'said in the menu, which stays')
  }
})

test('the arrow lists exactly what VoltGet found, in sections, and the keyboard moves through it', async () => {
  const p = page({ grabber_settings: { ok: true, grabber: true }, grabber_analyze: { ok: true, analysis: READY }, grabber_download: { ok: true, confirmation: 'shown' } })
  await tick()
  p.fire(p.video, 'playing')
  p.fire(p.ui().caret, 'click')
  await tick(40)
  const ui = p.ui()
  assert.equal(ui.menu.hidden, false)
  assert.deepEqual(ui.labels(), ['Recommended', 'Video', 'Audio only', 'Audio language', 'Subtitles'])
  const items = ui.items()
  assert.deepEqual(items.slice(0, 4), ['1080p · H.264 · AAC', '720p · VP9 · Opus', 'Original audio · Opus 160 kbps', 'MP3 · Standard (~190 kbps)'])
  assert.ok(!items.some((t) => /2160p|1440p|480p|360p/.test(t)), 'no quality the source does not have')
  assert.equal(items.length, 8, '4 choices, 2 languages, 2 subtitle tracks')
  assert.ok(items.includes('Arabic (auto)'), 'automatic captions are labelled')
  // Sizes: estimated marked, exact plain, unknown absent.
  const sizes = [...ui.menu.querySelectorAll('.size')].map((s) => s.textContent)
  assert.deepEqual(sizes, ['≈ 90 MB', '40 MB', '≈ 5 MB'])
  // Keyboard: first item focused; down, up, end, escape back to the arrow.
  assert.equal(ui.focused(), '1080p · H.264 · AAC')
  p.fire(ui.menu, 'keydown', { key: 'ArrowDown' })
  assert.equal(ui.focused(), '720p · VP9 · Opus')
  p.fire(ui.menu, 'keydown', { key: 'End' })
  assert.equal(ui.focused(), 'Arabic (auto)')
  p.fire(ui.menu, 'keydown', { key: 'Escape' })
  assert.equal(ui.menu.hidden, true)

  // A language and a subtitle chosen, then a quality: all sent together.
  p.fire(ui.caret, 'click')
  await tick(20)
  const byText = (t, role = 'menuitem') => [...ui.menu.querySelectorAll(`[role="${role}"]`)].find((b) => b.querySelector('.text').textContent === t)
  p.fire(byText('Arabic', 'menuitemradio'), 'click')
  assert.equal(byText('Arabic', 'menuitemradio').getAttribute('aria-checked'), 'true')
  p.fire(byText('English', 'menuitemcheckbox'), 'click')
  assert.equal(byText('English', 'menuitemcheckbox').getAttribute('aria-checked'), 'true')
  p.fire(byText('720p · VP9 · Opus'), 'click')
  await tick(40)
  const sent = p.sent.find((m) => m.type === 'grabber_download')
  assert.deepEqual(sent.choice, { analysis_id: READY.analysis_id, option_id: 'v2', audio_language: 'ar', subtitles: ['en'] })
  assert.equal(p.ui().toast.textContent, 'VoltGet will ask you to confirm')
})

test('the first click only opens the menu; once the button names a choice, one click downloads exactly that', async () => {
  const p = page({ grabber_settings: { ok: true, grabber: true }, grabber_analyze: { ok: true, analysis: READY }, grabber_download: { ok: true, confirmation: 'started' } })
  await tick()
  p.fire(p.video, 'playing')
  p.fire(p.ui().main, 'click')
  assert.equal(p.ui().menu.hidden, false, 'open at once, before any answer')
  assert.equal(p.ui().status.textContent, 'Reading qualities…')
  await tick(40)
  assert.ok(!p.sent.some((m) => m.type === 'grabber_download'), 'opening the menu downloads nothing')
  p.fire(p.ui().menu, 'keydown', { key: 'Escape' })
  assert.match(p.ui().main.textContent, /1080p/)
  p.fire(p.ui().main, 'click')
  await tick(40)
  assert.equal(p.sent.find((m) => m.type === 'grabber_download').choice.option_id, 'v1')
})

const OUT = (...ids) => ids.map((id) => ({ id, container: id === 'original' ? 'ts' : id, processing: id === 'original' ? 'none' : 'remux' }))
const EARLY = {
  analysis_id: 'f'.repeat(32),
  state: 'ready',
  partial: true,
  video: [
    { id: 'v1', kind: 'video', label: '1080p · H.264 · AAC', recommended: true, height: 1080, outputs: OUT('original', 'mp4', 'mkv') },
    { id: 'v2', kind: 'video', label: '720p · VP9 · Opus', recommended: false, height: 720, outputs: OUT('original', 'mkv') }
  ],
  audio: []
}

test('choices can be taken while more are looked for, and what comes later goes below them', async () => {
  let end
  const p = page({
    grabber_settings: { ok: true, grabber: true },
    grabber_analyze: (_m, e) => {
      end = e
    },
    grabber_download: { ok: true, confirmation: 'started' }
  })
  await tick()
  p.fire(p.video, 'playing')
  p.fire(p.ui().main, 'click')
  end.post({ type: 'progress', analysis: EARLY })
  const ui = p.ui()
  assert.equal(ui.status.textContent, 'You can choose now; looking for more…')
  const rows = () => [...ui.menu.querySelectorAll('[role="menuitem"]')].filter((b) => !b.closest('.head'))
  const before = rows()
  p.fire(ui.menu, 'keydown', { key: 'ArrowDown' })
  assert.equal(ui.focused(), '720p · VP9 · Opus')
  const full = { ...EARLY, partial: false, video: [...EARLY.video, { id: 'v3', kind: 'video', label: '1080p · one file', height: 1080, one_file: true, outputs: OUT('original') }] }
  end.post({ type: 'done', ok: true, analysis: full })
  assert.deepEqual(rows().slice(0, 2), before, 'the same rows, in the same place')
  assert.equal(ui.focused(), '720p · VP9 · Opus', 'the keyboard is where it was')
  assert.equal(rows().length, 3)
  assert.ok(ui.labels().includes('More choices'))
  assert.equal(ui.status.textContent, 'Choose what to download')
  assert.ok(end.closed)

  // The file type is chosen by name; one a choice cannot be is refused, not replaced.
  const type = (t) => [...ui.menu.querySelectorAll('.types [role="menuitemradio"]')].find((b) => b.querySelector('.text').textContent === t)
  assert.equal(type('Original').getAttribute('aria-checked'), 'true', 'the source’s own by default')
  p.fire(type('MP4'), 'click')
  assert.equal(rows()[1].getAttribute('aria-disabled'), 'true')
  p.fire(rows()[1], 'click')
  await tick()
  assert.ok(!p.sent.some((m) => m.type === 'grabber_download'))
  p.fire(rows()[0], 'click')
  await tick()
  assert.equal(p.sent.find((m) => m.type === 'grabber_download').choice.output, 'mp4')
})

test('a reading can be cancelled and tried again, and closing the menu ends it', async () => {
  const p = page({ grabber_settings: { ok: true, grabber: true }, grabber_analyze: () => null })
  await tick()
  p.fire(p.video, 'playing')
  p.fire(p.ui().main, 'click')
  assert.equal(p.ui().act.textContent, 'Cancel')
  p.fire(p.ui().act, 'click')
  assert.ok(p.ports[0].closed)
  assert.equal(p.ui().status.textContent, 'Cancelled')
  assert.equal(p.ui().act.textContent, 'Try again')
  p.fire(p.ui().act, 'click')
  assert.equal(p.ports.length, 2)
  p.fire(p.ui().menu, 'keydown', { key: 'Escape' })
  assert.ok(p.ports[1].closed)
  // The worker went away in the middle of one: said, not waited for.
  p.fire(p.ui().main, 'click')
  p.ports[2].gone()
  assert.equal(p.ui().status.textContent, "VoltGet isn't running")
})

test('each video has its own reading, and a new source in one forgets only its own', async () => {
  let n = 0
  const p = page({ grabber_settings: { ok: true, grabber: true }, grabber_analyze: () => ({ ok: true, analysis: { ...READY, analysis_id: String(++n).repeat(32) } }), grabber_download: { ok: true, confirmation: 'started' } })
  const two = p.w.document.createElement('video')
  two.getBoundingClientRect = p.video.getBoundingClientRect
  Object.defineProperty(two, 'paused', { get: () => false })
  p.w.document.body.appendChild(two)
  await tick()
  const readOne = async (v) => {
    p.fire(v, 'playing')
    p.fire(p.ui().main, 'click')
    await tick()
    p.fire(p.ui().menu, 'keydown', { key: 'Escape' })
  }
  await readOne(p.video)
  await readOne(two)
  const asked = p.sent.filter((m) => m.type === 'grabber_analyze')
  assert.notEqual(asked[0].player, asked[1].player)
  p.fire(p.video, 'playing')
  p.fire(p.ui().main, 'click')
  await tick()
  assert.equal(p.sent.filter((m) => m.type === 'grabber_download').at(-1).choice.analysis_id, '1'.repeat(32), 'back at the first: its own choice')
  p.fire(p.video, 'loadstart')
  assert.doesNotMatch(p.ui().main.textContent, /1080p/)
  p.fire(two, 'playing')
  assert.match(p.ui().main.textContent, /1080p/)
})

test('a single-page navigation forgets the last video’s analysis', async () => {
  let n = 0
  const p = page({ grabber_settings: { ok: true, grabber: true }, grabber_analyze: () => ({ ok: true, analysis: { ...READY, analysis_id: String(++n).repeat(32) } }), grabber_download: { ok: true, confirmation: 'shown' } })
  await tick()
  p.fire(p.video, 'playing')
  p.fire(p.ui().main, 'click')
  await tick(40)
  p.fire(p.ui().menu, 'keydown', { key: 'Escape' })
  p.w.history.pushState({}, '', '/watch/2')
  p.fire(p.ui().main, 'click')
  await tick(40)
  assert.equal(p.sent.filter((m) => m.type === 'grabber_analyze').length, 2, 'the next video is read afresh')
  assert.ok(!p.sent.some((m) => m.type === 'grabber_download'), 'and the last one is not sent')
})

test('a player inside an open shadow root is found under the pointer', async () => {
  const p = page({ grabber_settings: { ok: true, grabber: true } })
  p.video.remove()
  const box = p.w.document.createElement('x-player')
  p.w.document.body.appendChild(box)
  const inner = box.attachShadow({ mode: 'open' })
  const v = p.w.document.createElement('video')
  v.getBoundingClientRect = p.video.getBoundingClientRect
  inner.appendChild(v)
  p.w.document.elementsFromPoint = () => [box]
  inner.elementsFromPoint = () => [v]
  await tick()
  p.fire(v, 'mousemove', { clientX: 50, clientY: 50 })
  assert.ok(p.w.document.querySelector('voltget-grabber'), 'shown')
})

// ── ENG-084: what the tab costs a frame that does not show it ───────────────

/** A frame with `html` and the grabber loaded, counting the timers it starts
 *  and the hit tests it makes. */
function frame(answers, html) {
  const dom = new JSDOM(`<!doctype html><title>A page</title><body>${html}</body>`, { url: 'https://site.example/page', runScripts: 'outside-only', pretendToBeVisual: true })
  opened.push(dom)
  const w = dom.window
  const counts = { intervals: 0, hits: 0 }
  const setInterval = w.setInterval.bind(w)
  w.setInterval = (...a) => {
    counts.intervals++
    return setInterval(...a)
  }
  w.document.elementsFromPoint = () => {
    counts.hits++
    return [...w.document.getElementsByTagName('video')]
  }
  let root = null
  const attach = w.Element.prototype.attachShadow
  w.Element.prototype.attachShadow = function (o) {
    root = attach.call(this, o)
    return root
  }
  w.chrome = {
    runtime: {
      id: 'ext',
      lastError: undefined,
      sendMessage(msg, cb) {
        setTimeout(() => cb(answers[msg.type]), 0)
      },
      onMessage: { addListener() {} }
    },
    i18n: { getMessage: () => '' }
  }
  w.Intl = Intl
  for (const v of w.document.getElementsByTagName('video')) {
    v.getBoundingClientRect = () => ({ left: 0, top: 0, right: 640, bottom: 360, width: 640, height: 360 })
  }
  w.eval(GRABBER)
  const fire = (target, type, init = {}) => {
    const E = type.startsWith('mouse') ? w.MouseEvent : w.Event
    const ev = new E(type, { bubbles: true, cancelable: true, composed: true, ...init })
    const impl = utils.implForWrapper(ev)
    impl.isTrusted = true
    utils.implForWrapper(target)._dispatch(impl)
  }
  return { w, counts, fire, root: () => root, host: () => w.document.querySelector('voltget-grabber') }
}

test('an idle frame runs no timer and looks for no video', async () => {
  for (const [grabber, html] of [
    [false, '<p>no video here</p>'],
    [true, '<p>no video here</p>'],
    [false, '<video src="blob:https://site.example/1"></video>']
  ]) {
    const f = frame({ grabber_settings: { ok: true, grabber } }, html)
    await tick()
    for (let i = 0; i < 5; i++) {
      f.fire(f.w.document, 'mousemove', { clientX: 100 + i * 200, clientY: 100 })
      await tick(130)
    }
    f.fire(f.w.document, 'fullscreenchange')
    if (f.w.document.querySelector('video')) f.fire(f.w.document.querySelector('video'), 'playing')
    assert.equal(f.counts.intervals, 0, `no interval timer (grabber ${grabber}, ${html})`)
    assert.equal(f.counts.hits, 0, `no hit test (grabber ${grabber}, ${html})`)
    assert.equal(f.host(), null, 'nothing added to the page')
  }
})

test('the tab leaves the page once it has hidden, and comes back for the next video', async () => {
  const f = frame({ grabber_settings: { ok: true, grabber: true } }, '<video src="blob:https://site.example/1"></video>')
  await tick()
  const video = f.w.document.querySelector('video')
  f.fire(video, 'playing')
  assert.ok(f.host(), 'shown over the playing video')
  f.fire(f.root().querySelector('.bar'), 'mouseleave')
  await tick(1200 + 400 + 200)
  assert.equal(f.host(), null, 'gone from the page after it hid')
  f.fire(f.w.document, 'mousemove', { clientX: 100, clientY: 100 })
  assert.ok(f.host(), 'back for the video under the pointer')
  assert.equal(f.counts.intervals, 0)
})
