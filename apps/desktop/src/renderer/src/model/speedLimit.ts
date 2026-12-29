// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Speed limits as people type them: a number and a unit.
 *
 * Every size and speed in VoltGet is shown in binary units (1 MB = 1024 KB,
 * as Windows Explorer shows them), so a limit is stored the same way: "5 MB/s"
 * is 5 × 1,048,576 bytes a second and reads back as exactly "5 MB/s", never
 * "4.77 MB/s".
 *
 * The number may use the locale's decimal separator or a point, and the
 * locale's own digits (Arabic-Indic, Persian): what a keyboard in that
 * language produces is what is accepted.
 */

import { KB, MB } from './downloads'

export type LimitUnit = 'KB' | 'MB'

export const UNIT_BYTES: Record<LimitUnit, number> = { KB, MB }

/** The smallest and largest limit a person can type. */
export const MIN_LIMIT = 1 * KB
export const MAX_LIMIT = 10 * 1024 * MB

export type ParsedLimit = { ok: true; bps: number } | { ok: false; reason: 'empty' | 'number' | 'range' }

const DIGITS: Record<string, string> = {}
for (let i = 0; i < 10; i++) {
  DIGITS[String.fromCharCode(0x0660 + i)] = String(i) // Arabic-Indic
  DIGITS[String.fromCharCode(0x06f0 + i)] = String(i) // Extended (Persian)
}

/** The locale's decimal separator: "," in German, "." in English. */
export function decimalSeparator(locale: string): string {
  try {
    return new Intl.NumberFormat(locale).formatToParts(1.5).find((p) => p.type === 'decimal')?.value ?? '.'
  } catch {
    return '.'
  }
}

/** A typed amount as a plain number, or NaN when it is not one. */
export function parseAmount(text: string, locale: string): number {
  let s = text.trim().replace(/[\s  ]/g, '')
  s = s.replace(/[٠-٩۰-۹]/g, (c) => DIGITS[c])
  // The Arabic decimal separator, the locale's, and a comma or point: one of
  // them, once. Grouping separators are not accepted — "1,5" in German is
  // one and a half, and guessing otherwise would set the wrong limit.
  s = s.replace(/٫/g, '.')
  const sep = decimalSeparator(locale)
  if (sep !== '.') s = s.split(sep).join('.')
  s = s.replace(/,/g, '.')
  if (!/^\d+(\.\d+)?$|^\.\d+$/.test(s)) return NaN
  return Number(s)
}

/** A typed amount and unit as bytes per second, or why not. */
export function parseLimit(text: string, unit: LimitUnit, locale: string): ParsedLimit {
  if (!text.trim()) return { ok: false, reason: 'empty' }
  const n = parseAmount(text, locale)
  if (!Number.isFinite(n) || n <= 0) return { ok: false, reason: 'number' }
  const bps = Math.round(n * UNIT_BYTES[unit])
  if (bps < MIN_LIMIT || bps > MAX_LIMIT) return { ok: false, reason: 'range' }
  return { ok: true, bps }
}

/**
 * A stored limit as the dialog's starting value: megabytes where that reads
 * cleanly, kilobytes below one megabyte.
 */
export function splitLimit(bps: number | null | undefined, locale: string): { text: string; unit: LimitUnit } {
  if (!bps || bps <= 0) return { text: '', unit: 'MB' }
  const unit: LimitUnit = bps >= MB ? 'MB' : 'KB'
  const v = bps / UNIT_BYTES[unit]
  return { text: new Intl.NumberFormat(locale, { maximumFractionDigits: 2, useGrouping: false }).format(v), unit }
}
