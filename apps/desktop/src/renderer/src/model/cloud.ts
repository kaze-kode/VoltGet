// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The Cloud page's plain-language model: which services are shown, what
 * state each is in, and what an export's failure means to a person. Pure
 * functions over what the Core reports, so every surface says the same thing.
 *
 * Nothing here touches a download's own numbers: an export's progress lives
 * in its own record, never in the download's speed, progress or the four
 * Progress window measures.
 */

import type { MessageKey } from '../i18n'
import type { CloudConnection, CloudDestination, CloudProvider, CloudProviderInfo, ConnectionState, S3Preset } from '../tauri/cloud'

/**
 * A service card's or a place's state, as the user reads it: the Core's
 * connection status (`ConnectionState`), or Connect (nothing connected yet),
 * or Not offered in this version. Never "connected" because something is
 * saved: only the Core says that, from a check (Cloud Connection
 * Intelligence, Rule A).
 */
export type CloudStatus = 'connect' | 'unavailable' | ConnectionState

/**
 * The services this build actually ships, in the Core's order. MEGA (and
 * anything else the Core marks `shipped: false`) is never shown.
 */
export function shippedProviders(list: CloudProviderInfo[]): CloudProviderInfo[] {
  return list.filter((p) => p.facts?.shipped ?? p.provider !== 'mega')
}

/**
 * One place's state: the Core's status for it, or, before the Core has said
 * anything this run, "Sign-in required" when its saved record says the
 * provider refused it, else "Not checked yet".
 */
export function destinationStatus(d: CloudDestination, c: CloudConnection | undefined): ConnectionState {
  if (c) return c.state
  return d.attention === 'sign_in_again' ? 'auth_required' : 'unverified'
}

/** Which state a service card shows when it has several places: the most useful to see first. */
const CARD_ORDER: ConnectionState[] = ['connected', 'testing', 'auth_required', 'limited', 'offline', 'failed', 'unverified', 'disconnecting']

/**
 * A service card's state: Connect (nothing connected yet), Not offered in
 * this version (this build cannot sign in to it), or its places' status —
 * Connected when the Core verified any of them. Two different things, two
 * different words (GUI-107).
 */
export function providerStatus(info: CloudProviderInfo, destinations: readonly CloudDestination[], connections: ReadonlyMap<number, CloudConnection>): CloudStatus {
  const mine = destinations.filter((d) => d.target.provider === info.provider)
  if (mine.length === 0) return info.sign_in === 'unavailable' ? 'unavailable' : 'connect'
  const states = new Set(mine.map((d) => destinationStatus(d, connections.get(d.id))))
  return CARD_ORDER.find((s) => states.has(s)) ?? 'unverified'
}

/** What the place's access line says, from the Core's last check. */
export function accessKey(c: CloudConnection | undefined): MessageKey | null {
  if (!c?.access || (c.state !== 'connected' && c.state !== 'testing')) return null
  switch (c.access.kind) {
    case 'writable':
      return 'cloud.access.writable'
    case 'will_be_created':
      return 'cloud.access.willCreate'
    case 'exists':
      return 'cloud.access.unconfirmed'
    default:
      return null
  }
}

/**
 * The sentence a test's result is said with, from the Core's evidence only
 * (Cloud Connection Intelligence §7). `twoFactor`: a server whose accounts
 * may need an app password (WebDAV, Nextcloud).
 */
export function testMessageKey(c: CloudConnection, provider: CloudProvider): MessageKey {
  switch (c.state) {
    case 'connected':
      return 'cloud.test.ok'
    case 'limited':
      return 'cloud.test.limited'
    case 'offline':
      return 'cloud.test.offline'
    case 'auth_required':
      if (provider === 'webdav' || provider === 'nextcloud') return 'cloud.test.twoFactor'
      return signsInOnItsPage(provider) ? 'cloud.test.expired' : 'cloud.test.auth'
    default:
      return c.error?.code === 'untrusted' ? 'cloud.test.untrusted' : 'cloud.test.failed'
  }
}

/** The codes an export can stop with (`CloudError::code`, and the Core's own). */
const KNOWN_ERRORS = [
  'not_configured',
  'auth_required',
  'quota_exceeded',
  'rate_limited',
  'invalid_destination',
  'too_large',
  'already_exists',
  'local_file_changed',
  'local_file',
  'mismatch',
  'temporary',
  'permanent',
  'cancelled',
  'destination_removed',
  'scan',
  'untrusted'
] as const

/**
 * What an export's failure means, in the user's language. A code this build
 * does not know yet reads as the generic refusal (`cloud.error.permanent`).
 */
export function exportErrorKey(code: string): MessageKey {
  return ((KNOWN_ERRORS as readonly string[]).includes(code) ? `cloud.error.${code}` : 'cloud.error.permanent') as MessageKey
}

/** Whether the provider is signed in to on its own web page (not with keys). */
export const signsInOnItsPage = (p: CloudProvider): boolean => p === 'google_drive' || p === 'one_drive' || p === 'dropbox' || p === 'box' || p === 'pcloud' || p === 'nextcloud'

/** A label a host name can hold: what the Core accepts in an address. */
const label = (v: string): boolean => /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/.test(v)

/**
 * A preset's endpoint for a region and account id, as the Core builds it
 * (`S3Preset::endpoint_for`); `null` when a value could not be part of a
 * host name, or when the user types the address.
 */
export function presetEndpoint(p: S3Preset, region: string, account: string): string | null {
  if (!p.endpoint) return null
  const r = region.trim()
  const a = account.trim().toLowerCase()
  if (p.endpoint.includes('{region}') && !label(r)) return null
  if (p.needs_account && !label(a)) return null
  return p.endpoint.replace('{region}', r).replace('{account}', a)
}
