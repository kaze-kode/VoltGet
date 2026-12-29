// SPDX-License-Identifier: AGPL-3.0-only
// Installs every icon the app ships, from the official brand pack in assets/brand/:
//   extensions/browser/icons/ and the Tauri app icons.
//
// These files are copied VERBATIM. They are not resized, recoloured or redrawn
// here. An older version of this script rasterised build/logo-source.jpg at
// each size, which meant a build silently replaced the official artwork with
// its own approximation of it — and because the outputs are gitignored, nobody
// would see it happen. The right job here is placement, not image processing.
//
// The app icons themselves are produced by `scripts/render-icons.js`, from the
// vector in assets/brand/voltget-app-icon.svg, and committed. That is a
// separate step on purpose: it runs from the vector, it is deterministic, and
// `npm run check-icons` fails if the committed exports have drifted from it.
'use strict'
const fs = require('node:fs')
const path = require('node:path')

const ROOT = path.resolve(__dirname, '..')
const BRAND = path.join(ROOT, 'assets', 'brand')

/** src (relative to build/brand) → dest (relative to repo root) */
const PLACEMENTS = [
  ['icon-16.png', 'extensions/browser/icons/icon-16.png'],
  ['icon-32.png', 'extensions/browser/icons/icon-32.png'],
  ['icon-48.png', 'extensions/browser/icons/icon-48.png'],
  ['icon-128.png', 'extensions/browser/icons/icon-128.png'],
  // The popup header: the approved icon, yellow on its dark field in both
  // colour schemes. The renderer takes its own from assets/brand directly.
  ['voltget-app-icon.svg', 'extensions/browser/icons/voltget-app-icon.svg'],
  ['voltget.ico', 'apps/desktop/src-tauri/icons/icon.ico'],
  ['icon-512.png', 'apps/desktop/src-tauri/icons/icon.png']
]

if (!fs.existsSync(BRAND)) {
  console.error(`make-icons: missing ${path.relative(ROOT, BRAND)} — the official brand pack must be present`)
  process.exit(1)
}

let written = 0
for (const [from, to] of PLACEMENTS) {
  const src = path.join(BRAND, from)
  if (!fs.existsSync(src)) {
    console.error(`make-icons: brand pack is missing ${from}`)
    process.exit(1)
  }
  const dest = path.join(ROOT, to)
  fs.mkdirSync(path.dirname(dest), { recursive: true })
  fs.copyFileSync(src, dest)
  written++
}
console.log(`make-icons: placed ${written} official brand icons`)
