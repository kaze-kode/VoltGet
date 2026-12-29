// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Source presentation: one table from what the Core says about a download's
 * source (`CoreSourcePresentation`) to how it reads.
 *
 * The Core decides who serves a download (its label: a provider's or site's
 * name, or a domain) and how that source is doing (its health), from what
 * the resolver and the job know. This table only turns those into words, an
 * icon and a tone. Nothing here looks at a URL, a host or a provider name:
 * a site nobody has seen before reads correctly because the Core names it.
 *
 *   MediaFire · ⛨ Source verified  example.com · Verifying source…
 *   Direct HTTP · ⛨ Source verified  Source unavailable
 *
 * "Verified" is the source's health, never the file's: the source answered
 * as the file (its length and validator known) and every link a network
 * uses was proven to serve it (`source_view::SourceHealth::Verified`). Where
 * the line stands alone it says so ("Source verified"); the short "Verified"
 * only under a heading that names the source (the table's column).
 */

import { KeyRound, Loader, RefreshCw, ShieldEllipsis, TriangleAlert, X, type LucideIcon } from 'lucide-react'
import { STATUS_ICON } from '../ui/icons'
import type { MessageKey, T } from '../i18n'
import type { CoreSourcePresentation, SourceHealth, SourceOrigin } from '../tauri/contract'
import type { Tone } from './status'

export interface SourceHealthDef {
  /** What the health reads as; none while nothing is known yet. */
  label: MessageKey | null
  icon: LucideIcon | null
  tone: Tone
  /**
   * The health says everything: the source's name is left out ("Source
   * unavailable" rather than "example.com · Source unavailable").
   */
  alone?: true
  /** Something is happening now (resolving, refreshing, verifying). */
  busy?: true
}

export const SOURCE_HEALTH: Readonly<Record<SourceHealth, SourceHealthDef>> = {
  pending: { label: null, icon: null, tone: 'neutral' },
  resolving: { label: 'source.health.resolving', icon: Loader, tone: 'active', busy: true },
  refreshing: { label: 'source.health.refreshing', icon: RefreshCw, tone: 'active', busy: true },
  verifying: { label: 'source.health.verifying', icon: ShieldEllipsis, tone: 'active', busy: true },
  verified: { label: 'source.health.verified', icon: STATUS_ICON.verified, tone: 'ok' },
  waiting_sign_in: { label: 'source.health.waitingSignIn', icon: KeyRound, tone: 'warn' },
  sign_in_required: { label: 'source.health.signInRequired', icon: KeyRound, tone: 'warn' },
  unavailable: { label: 'source.health.unavailable', icon: X, tone: 'error', alone: true },
  mismatch: { label: 'source.health.mismatch', icon: TriangleAlert, tone: 'error', alone: true }
}

/** What a source with no label is called: its origin says what it is. */
export const ORIGIN_LABEL: Readonly<Record<SourceOrigin, MessageKey>> = {
  site: 'source.origin.site',
  address: 'source.origin.address',
  torrent: 'source.origin.torrent',
  local: 'source.origin.local'
}

/** The source's name as a person reads it. */
export const sourceName = (s: CoreSourcePresentation, t: T): string => s.label || t(ORIGIN_LABEL[s.origin])

/** The health's words, or null when there is nothing to say yet. */
export const healthText = (s: CoreSourcePresentation, t: T): string | null => {
  const k = SOURCE_HEALTH[s.health].label
  return k ? t(k) : null
}

/**
 * A shorter word for a health, for a slot too narrow for the full one (the
 * compact Progress window's Source figure) or under a heading that already
 * names the source (the table's Source column): "Verified" for "Source
 * verified" (German's "Geprüft" for "Quelle verifiziert").
 */
const HEALTH_SHORT: Partial<Record<SourceHealth, MessageKey>> = {
  verified: 'source.healthShort.verified'
}

export const healthShort = (s: CoreSourcePresentation, t: T): string | null => {
  const k = HEALTH_SHORT[s.health]
  return k ? t(k) : healthText(s, t)
}

/** "MediaFire · Verified", "Source unavailable", "GitHub": the whole line as text (tooltips, sorting, screen readers). */
export function sourceText(s: CoreSourcePresentation, t: T): string {
  const def = SOURCE_HEALTH[s.health]
  const h = healthText(s, t)
  if (def.alone && h) return h
  return h ? `${sourceName(s, t)} · ${h}` : sourceName(s, t)
}
