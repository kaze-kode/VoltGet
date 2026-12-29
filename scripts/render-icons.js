// SPDX-License-Identifier: AGPL-3.0-only
// Renders the VoltGet app icon at every size Windows asks for, from the
// vector in assets/brand/voltget-app-icon.svg.
//
// Why this exists, when make-icons.js deliberately does no image processing:
// that script places *shipped* exports, and the shipped PNG exports had a
// soft drop shadow baked into them that the vector has never had. At 256px
// nobody notices; at 16px the shadow is 17% of the canvas, the silhouette
// goes soft, and the icon reads as a grey smudge with something yellow in
// it. This renders the vector as drawn — no shadow, no gradient — and
// optically sizes the small ends, which is a thing you cannot do by
// resampling one big bitmap.
//
//   node scripts/render-icons.js            # write assets/brand/
//   node scripts/render-icons.js --check    # verify, write nothing
//
// The geometry is read out of the SVG rather than copied here, so a change
// to the artwork is picked up instead of silently ignored.
'use strict'
const fs = require('node:fs')
const path = require('node:path')
const zlib = require('node:zlib')

const ROOT = path.resolve(__dirname, '..')
const SVG = path.join(ROOT, 'assets', 'brand', 'voltget-app-icon.svg')

/** Every size a Windows shell surface asks for, plus the store sizes. 30 and
 *  36 are the taskbar's at 125% and 150%; the app hands those to Windows
 *  itself (brand.rs), so they are not in the ICO. */
const SIZES = [16, 20, 24, 30, 32, 36, 40, 48, 64, 128, 256, 512, 1024]

/**
 * Optical sizing: only the transparent margin around the dark field changes
 * with size. The field's corner radius and the symbol's size and place in it
 * are the approved artwork's, read from the SVG, at every size — the symbol
 * already spans 95% of the field, so there is nothing to grow it into, and
 * moving it would change the approved balance. At 16px the field fills the
 * canvas: a 1px transparent border would cost an eighth of the icon.
 */
const OPTICAL = [
  { max: 16, inset: 0.0 },
  { max: 20, inset: 0.015 },
  { max: 24, inset: 0.025 },
  { max: 30, inset: 0.03 },
  { max: 32, inset: 0.035 },
  { max: 36, inset: 0.04 },
  { max: 40, inset: 0.045 },
  { max: 48, inset: 0.05 },
  { max: 64, inset: 0.057 },
  { max: Infinity, inset: 0.0625 }
]

const opticalFor = (size) => OPTICAL.find((o) => size <= o.max)

// ── the vector ─────────────────────────────────────────────────────────────

function readArtwork() {
  const svg = fs.readFileSync(SVG, 'utf8')
  const canvas = Number(/viewBox="0 0 (\d+)/.exec(svg)[1])
  const r = /<rect x="(\d+)" y="(\d+)" width="(\d+)" height="(\d+)" rx="(\d+)"[^>]*fill="(#[0-9A-Fa-f]{6})"/.exec(svg)
  const tile = { x: +r[1], y: +r[2], w: +r[3], h: +r[4], r: +r[5], fill: r[6] }
  const p = /<path d="([^"]+)"[^>]*fill="(#[0-9A-Fa-f]{6})"[^>]*transform="translate\(([\d.]+) ([\d.]+)\) scale\(([\d.]+)\)"/.exec(svg)
  const points = p[1]
    .replace(/[MLZ]/g, ' ')
    .trim()
    .split(/\s+/)
    .map(Number)
  const mark = { fill: p[2], tx: +p[3], ty: +p[4], scale: +p[5], points: [] }
  for (let i = 0; i + 1 < points.length; i += 2) {
    mark.points.push([points[i] * mark.scale + mark.tx, points[i + 1] * mark.scale + mark.ty])
  }
  // Horizontal edges: consecutive points on the same row.
  const rows = new Map()
  mark.points.forEach((p, i) => {
    const q = mark.points[(i + 1) % mark.points.length]
    if (Math.abs(p[1] - q[1]) < 1e-9) rows.set(p[1], [...(rows.get(p[1]) || []), i])
  })
  mark.flats = [...rows.values()]
  return { canvas, tile, mark }
}

// ── a tiny renderer: rounded rectangle + polygon, supersampled ─────────────

/** Supersample factor; the shapes are flat colour. Small icons get more
 *  samples, because there every edge pixel is a large share of the image. */
const ssFor = (size) => (size <= 64 ? 16 : 4)

function renderSize(art, size) {
  const o = opticalFor(size)
  const SS = ssFor(size)
  const S = size * SS
  const rgba = new Uint8Array(S * S * 4)

  // The field, as a fraction of this canvas rather than of the artwork's.
  // Whole pixels: a fractional margin leaves a half-transparent rim that
  // shows as a grey frame on a light taskbar.
  const inset = Math.round(o.inset * size) * SS
  const tx0 = inset
  const ty0 = inset
  const tw = S - inset * 2
  const k = tw / art.tile.w // artwork units → supersampled pixels
  const rad = art.tile.r * k

  // The symbol keeps the artwork's own place and size inside the field.
  let poly = art.mark.points.map(([x, y]) => [tx0 + (x - art.tile.x) * k, ty0 + (y - art.tile.y) * k])
  if (size <= HINT_MAX) poly = hint(poly, art.mark.flats, SS)

  const tile = hex(art.tile.fill)
  const mark = hex(art.mark.fill)

  for (let y = 0; y < S; y++) {
    for (let x = 0; x < S; x++) {
      const px = x + 0.5
      const py = y + 0.5
      if (!inRoundedRect(px, py, tx0, ty0, tw, tw, rad)) continue
      const i = (y * S + x) * 4
      const c = inPolygon(px, py, poly) ? mark : tile
      rgba[i] = c[0]
      rgba[i + 1] = c[1]
      rgba[i + 2] = c[2]
      rgba[i + 3] = 255
    }
  }
  return downsample(rgba, S, size, SS)
}

/**
 * Hinting, the one optical adjustment: at small sizes each horizontal edge of
 * the symbol (its top, the bolt's two steps, the arrow's barbs) is moved to
 * the nearest pixel row, by less than half a pixel, and the slanted edges
 * between them follow. Straddling a row, a step renders as two half-lit rows
 * and the lightning cut goes soft; on a row, it stays a cut.
 */
const HINT_MAX = 48

function hint(poly, flats, SS) {
  // `flats` are indices of points on horizontal edges, grouped by edge row.
  const ys = [...new Set(poly.map((p) => p[1]))].sort((a, b) => a - b)
  const snapped = new Map()
  for (const group of flats) {
    const y = poly[group[0]][1]
    snapped.set(y, Math.round(y / SS) * SS)
  }
  const anchors = ys.filter((y) => snapped.has(y))
  const map = (y) => {
    if (snapped.has(y)) return snapped.get(y)
    // Between two snapped rows (or beyond the last), keep the proportion.
    const lo = [...anchors].reverse().find((a) => a < y)
    const hi = anchors.find((a) => a > y)
    if (lo === undefined) return y + (snapped.get(hi) - hi)
    if (hi === undefined) return y + (snapped.get(lo) - lo)
    return snapped.get(lo) + ((y - lo) / (hi - lo)) * (snapped.get(hi) - snapped.get(lo))
  }
  return poly.map(([x, y]) => [x, map(y)])
}

const hex = (s) => [parseInt(s.slice(1, 3), 16), parseInt(s.slice(3, 5), 16), parseInt(s.slice(5, 7), 16)]

function inRoundedRect(px, py, x, y, w, h, r) {
  if (px < x || py < y || px > x + w || py > y + h) return false
  const cx = Math.min(Math.max(px, x + r), x + w - r)
  const cy = Math.min(Math.max(py, y + r), y + h - r)
  const dx = px - cx
  const dy = py - cy
  return dx * dx + dy * dy <= r * r
}

/** Nonzero winding, which is what SVG fills with unless told otherwise. */
function inPolygon(px, py, poly) {
  let winding = 0
  for (let i = 0, j = poly.length - 1; i < poly.length; j = i++) {
    const [xi, yi] = poly[i]
    const [xj, yj] = poly[j]
    if (yj <= py) {
      if (yi > py && (xj - xi) * (py - yi) - (px - xi) * (yj - yi) < 0) winding++
    } else if (yi <= py && (xj - xi) * (py - yi) - (px - xi) * (yj - yi) > 0) {
      winding--
    }
  }
  return winding !== 0
}

/** Box-average SSxSS down to one pixel, premultiplied so edges do not fringe. */
function downsample(rgba, S, size, SS) {
  const out = Buffer.alloc(size * size * 4)
  for (let y = 0; y < size; y++) {
    for (let x = 0; x < size; x++) {
      let r = 0
      let g = 0
      let b = 0
      let a = 0
      for (let sy = 0; sy < SS; sy++) {
        for (let sx = 0; sx < SS; sx++) {
          const i = ((y * SS + sy) * S + (x * SS + sx)) * 4
          const av = rgba[i + 3] / 255
          r += rgba[i] * av
          g += rgba[i + 1] * av
          b += rgba[i + 2] * av
          a += rgba[i + 3]
        }
      }
      const n = SS * SS
      const alpha = a / n
      const o = (y * size + x) * 4
      if (a > 0) {
        // `r`, `g` and `b` are premultiplied sums; dividing by the summed
        // alpha fraction puts them back to a straight colour.
        const weight = a / 255
        out[o] = Math.round(Math.min(255, r / weight))
        out[o + 1] = Math.round(Math.min(255, g / weight))
        out[o + 2] = Math.round(Math.min(255, b / weight))
      }
      out[o + 3] = Math.round(alpha)
    }
  }
  return out
}

// ── PNG, written by hand so the build needs nothing installed ──────────────

function png(rgba, size) {
  const raw = Buffer.alloc((size * 4 + 1) * size)
  for (let y = 0; y < size; y++) {
    raw[y * (size * 4 + 1)] = 0 // filter: none
    rgba.copy(raw, y * (size * 4 + 1) + 1, y * size * 4, (y + 1) * size * 4)
  }
  const chunk = (type, data) => {
    const len = Buffer.alloc(4)
    len.writeUInt32BE(data.length)
    const body = Buffer.concat([Buffer.from(type, 'ascii'), data])
    const crc = Buffer.alloc(4)
    crc.writeUInt32BE(crc32(body) >>> 0)
    return Buffer.concat([len, body, crc])
  }
  const ihdr = Buffer.alloc(13)
  ihdr.writeUInt32BE(size, 0)
  ihdr.writeUInt32BE(size, 4)
  ihdr[8] = 8 // bit depth
  ihdr[9] = 6 // RGBA
  return Buffer.concat([
    Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]),
    chunk('IHDR', ihdr),
    chunk('IDAT', zlib.deflateSync(raw, { level: 9 })),
    chunk('IEND', Buffer.alloc(0))
  ])
}

let TABLE = null
function crc32(buf) {
  if (!TABLE) {
    TABLE = new Int32Array(256)
    for (let n = 0; n < 256; n++) {
      let c = n
      for (let k = 0; k < 8; k++) c = c & 1 ? 0xedb88320 ^ (c >>> 1) : c >>> 1
      TABLE[n] = c
    }
  }
  let c = -1
  for (let i = 0; i < buf.length; i++) c = TABLE[(c ^ buf[i]) & 0xff] ^ (c >>> 8)
  return c ^ -1
}

/** A multi-resolution ICO: one PNG-compressed image per size. */
function ico(images) {
  const head = Buffer.alloc(6)
  head.writeUInt16LE(0, 0)
  head.writeUInt16LE(1, 2) // type: icon
  head.writeUInt16LE(images.length, 4)
  const dir = Buffer.alloc(16 * images.length)
  let offset = head.length + dir.length
  const bodies = []
  images.forEach(({ size, data }, i) => {
    const at = i * 16
    dir[at] = size >= 256 ? 0 : size
    dir[at + 1] = size >= 256 ? 0 : size
    dir[at + 2] = 0 // palette
    dir[at + 3] = 0
    dir.writeUInt16LE(1, at + 4) // planes
    dir.writeUInt16LE(32, at + 6) // bits per pixel
    dir.writeUInt32LE(data.length, at + 8)
    dir.writeUInt32LE(offset, at + 12)
    offset += data.length
    bodies.push(data)
  })
  return Buffer.concat([head, dir, ...bodies])
}

// ── go ─────────────────────────────────────────────────────────────────────

const check = process.argv.includes('--check')
const art = readArtwork()
const brand = path.join(ROOT, 'assets', 'brand')
const rendered = new Map()
let changed = 0

for (const size of SIZES) {
  const data = png(renderSize(art, size), size)
  rendered.set(size, data)
  const file = path.join(brand, `icon-${size}.png`)
  if (check) {
    const same = fs.existsSync(file) && fs.readFileSync(file).equals(data)
    if (!same) changed++
    console.log(`${same ? 'ok  ' : 'DIFF'} icon-${size}.png`)
  } else {
    fs.writeFileSync(file, data)
    console.log(`wrote icon-${size}.png  ${data.length} bytes`)
  }
}

// Windows reads these out of the ICO; 512 and 1024 are for other surfaces.
const ICO_SIZES = [16, 20, 24, 32, 40, 48, 64, 128, 256]
const icoData = ico(ICO_SIZES.map((size) => ({ size, data: rendered.get(size) })))
const icoFile = path.join(brand, 'voltget.ico')
if (check) {
  const same = fs.existsSync(icoFile) && fs.readFileSync(icoFile).equals(icoData)
  if (!same) changed++
  console.log(`${same ? 'ok  ' : 'DIFF'} voltget.ico (${ICO_SIZES.join(', ')})`)
  process.exit(changed ? 1 : 0)
} else {
  fs.writeFileSync(icoFile, icoData)
  console.log(`wrote voltget.ico  ${icoData.length} bytes  (${ICO_SIZES.join(', ')})`)
}
