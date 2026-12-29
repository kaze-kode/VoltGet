// SPDX-License-Identifier: AGPL-3.0-only
// VoltGet extension — settings page: size, file types and site rules.
//
// DOM APIs and textContent only; host names are shown, never parsed as HTML.
// The background validates everything again when it stores it.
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

const MB = 1024 * 1024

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

async function loadSites() {
  const r = await send({ type: 'site_list' })
  const sites = (r && r.sites) || {}
  const list = $('sites')
  list.replaceChildren()
  const hosts = Object.keys(sites).sort()
  for (const host of hosts) {
    const remove = el('button', { className: 'btn btn-ghost btn-sm', type: 'button', text: 'Remove', 'aria-label': 'Remove the rule for ' + host })
    remove.addEventListener('click', async () => {
      await send({ type: 'site_set', host, rule: null })
      loadSites()
    })
    const what = el('div', { className: 'sub', text: sites[host] ? 'Always captured' : 'Left with the browser' })
    list.appendChild(el('li', { className: 'item' }, [el('div', { className: 'meta' }, [el('div', { className: 'title', text: host }), what]), el('div', { className: 'actions' }, [remove])]))
  }
  $('noSites').hidden = hosts.length > 0
}

async function addSite(rule) {
  const host = VG.policy.normHost($('siteHost').value)
  if (!host) {
    $('siteHost').setAttribute('aria-invalid', 'true')
    return
  }
  $('siteHost').removeAttribute('aria-invalid')
  await send({ type: 'site_set', host, rule })
  $('siteHost').value = ''
  loadSites()
}

async function init() {
  const r = await send({ type: 'settings_get' })
  const s = (r && r.settings) || VG.DEFAULT_SETTINGS || {}
  $('minMb').value = String(Math.round(((s.minBytes || 0) / MB) * 10) / 10)
  $('ignoreTypes').value = (s.ignoreTypes || []).join(', ')
  $('onlyTypes').value = (s.onlyTypes || []).join(', ')
  $('save').onclick = async () => {
    const mb = Math.max(0, Number($('minMb').value) || 0)
    const saved = await send({
      type: 'settings_set',
      patch: {
        minBytes: Math.round(mb * MB),
        ignoreTypes: VG.policy.parseTypes($('ignoreTypes').value),
        onlyTypes: VG.policy.parseTypes($('onlyTypes').value)
      }
    })
    if (saved && saved.settings) {
      $('ignoreTypes').value = saved.settings.ignoreTypes.join(', ')
      $('onlyTypes').value = saved.settings.onlyTypes.join(', ')
      $('saved').textContent = 'Saved'
    } else {
      $('saved').textContent = "Couldn't save"
    }
  }
  $('siteNever').onclick = () => addSite(false)
  $('siteAlways').onclick = () => addSite(true)
  await loadSites()
}

init()
