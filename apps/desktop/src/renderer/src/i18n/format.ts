// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Numbers, sizes, speeds and times for display.
 *
 * Units stay the conventional technical ones in every language — KB, MB/s,
 * GB — because translated unit names confuse more than they help. The number
 * itself uses the locale's digits and decimal separator. Remaining time is a
 * clock (`3:42`, `1:05:09`), which reads the same in every language and does
 * not jitter in width the way "3m 42s" does.
 *
 * Callers wrap the results in an LTR isolate (`<span dir="ltr">` or the
 * `.num` class) so an RTL layout never reorders "12.5 MB/s".
 */

const nf = new Map<string, Intl.NumberFormat>()

function fixed(locale: string, digits: number): Intl.NumberFormat {
  const key = `${locale}|${digits}`
  let f = nf.get(key)
  if (!f) nf.set(key, (f = new Intl.NumberFormat(locale, { minimumFractionDigits: digits, maximumFractionDigits: digits })))
  return f
}

/**
 * A Latin run inside a sentence that may be right-to-left: a URL, a path, a
 * file name. Isolation rather than a direction mark, and characters rather
 * than markup, because this goes into a message a translator wrote, where
 * there is no element to put `dir` on.
 */
export const ltr = (s: string): string => `\u2066${s}\u2069`

const UNITS = ['B', 'KB', 'MB', 'GB', 'TB'] as const

/** 1 KB = 1024 B, as Windows Explorer shows sizes. */
export function bytes(n: number, locale: string): string {
  if (!Number.isFinite(n) || n < 0) return '—'
  let i = 0
  let v = n
  while (v >= 1024 && i < UNITS.length - 1) {
    v /= 1024
    i++
  }
  const digits = i === 0 ? 0 : v >= 100 ? 0 : v >= 10 ? 1 : 2
  return `${fixed(locale, digits).format(v)} ${UNITS[i]}`
}

export function speed(bps: number, locale: string): string {
  if (!bps || bps < 0) return ''
  return `${bytes(bps, locale)}/s`
}

const trimmedNf = new Map<string, Intl.NumberFormat>()

/**
 * A speed limit as people say it: "512 KB/s", "10 MB/s", "7.5 MB/s". Unlike a
 * live rate, whose width is kept steady with fixed decimals, a limit is a
 * chosen number and shows no trailing zeros. Empty for no limit.
 */
export function limitSpeed(bps: number | null | undefined, locale: string): string {
  if (!bps || bps < 0 || !Number.isFinite(bps)) return ''
  let i = 0
  let v = bps
  while (v >= 1024 && i < UNITS.length - 1) {
    v /= 1024
    i++
  }
  const digits = v >= 100 ? 0 : v >= 10 ? 1 : 2
  const key = `${locale}|${digits}`
  let f = trimmedNf.get(key)
  if (!f) trimmedNf.set(key, (f = new Intl.NumberFormat(locale, { maximumFractionDigits: digits })))
  return `${f.format(v)} ${UNITS[i]}/s`
}

/** A live rate: like `speed`, but an idle transfer reads 0 B/s, not blank. */
export function rate(bps: number, locale: string): string {
  return speed(bps, locale) || `${bytes(0, locale)}/s`
}

/** Seconds as `m:ss` or `h:mm:ss`; empty when unknown or absurd. */
export function clock(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds < 0 || seconds > 99 * 3600) return ''
  const s = Math.round(seconds)
  const h = Math.floor(s / 3600)
  const m = Math.floor((s % 3600) / 60)
  const ss = String(s % 60).padStart(2, '0')
  return h > 0 ? `${h}:${String(m).padStart(2, '0')}:${ss}` : `${m}:${ss}`
}

/**
 * Seconds as the approved design writes them, "15 min 12 sec", "1 hr 4 min",
 * "48 sec", in the reader's language and digits; empty when unknown or
 * absurd. Two units at most. Callers render it with tabular figures, so the
 * width moves only when a unit does.
 */
export function duration(seconds: number, t: (key: 'duration.hm' | 'duration.ms' | 'duration.s', vars: Record<string, string>) => string, locale: string): string {
  if (!Number.isFinite(seconds) || seconds < 0 || seconds > 99 * 3600) return ''
  const s = Math.round(seconds)
  const n = (v: number): string => integer(v, locale)
  const h = Math.floor(s / 3600)
  const m = Math.floor((s % 3600) / 60)
  if (h > 0) return t('duration.hm', { h: n(h), m: n(m) })
  if (m > 0) return t('duration.ms', { m: n(m), s: n(s % 60) })
  return t('duration.s', { s: n(s) })
}

/**
 * A fraction as it may be shown, at `digits` decimals of a percentage:
 * truncated, never rounded up, so nothing reads 100 % before it is whole —
 * 99.95 % is 99.9 %, and only 1 (or more) is 1. Out of range is clamped; a
 * value that is not a number is 0.
 */
export function shownFraction(fraction: number, digits: number): number {
  if (!Number.isFinite(fraction) || fraction <= 0) return 0
  if (fraction >= 1) return 1
  const steps = 10 ** (digits + 2)
  // The small allowance undoes binary noise (0.57 × 100 is 56.99…), and the
  // cap keeps that allowance from ever reaching the whole.
  return Math.min(Math.floor(fraction * steps + 1e-7), steps - 1) / steps
}

/** Decimals a percentage is shown with: one in the last percent, else none. */
const percentDigits = (fraction: number): number => (fraction > 0.99 && fraction < 1 ? 1 : 0)

/** "42 %", "99.9 %", "100 %" in the reader's language: 100 only when whole. */
export function percent(fraction: number, locale: string): string {
  const digits = percentDigits(fraction)
  return new Intl.NumberFormat(locale, { style: 'percent', maximumFractionDigits: digits }).format(shownFraction(fraction, digits))
}

const dtf = new Map<string, Intl.DateTimeFormat>()

export function dateTime(ms: number, locale: string): string {
  if (!ms) return ''
  let f = dtf.get(locale)
  if (!f) dtf.set(locale, (f = new Intl.DateTimeFormat(locale, { dateStyle: 'short', timeStyle: 'short' })))
  return f.format(new Date(ms))
}

const df = new Map<string, Intl.DateTimeFormat>()

/** A calendar date alone, as the locale writes it. */
export function dateOnly(ms: number, locale: string): string {
  let f = df.get(locale)
  if (!f) df.set(locale, (f = new Intl.DateTimeFormat(locale, { dateStyle: 'medium' })))
  return f.format(new Date(ms))
}

export function integer(n: number, locale: string): string {
  return fixed(locale, 0).format(n)
}

/**
 * A share ratio, as torrent clients write it: two decimals, so a torrent that
 * has given back a little does not read as having given back nothing.
 */
export function ratio(value: number, locale: string): string {
  if (!Number.isFinite(value) || value < 0) return '0.00'
  return fixed(locale, 2).format(value)
}
