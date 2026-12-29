// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Quick download for trusted sites (GUI-019): a browser download from a site
 * the user chose starts at once, with the current defaults and an Undo,
 * instead of opening Add Download. Only over https, and never for a web page:
 * anything else is asked as before.
 */

import type { ProbeInfo } from '../tauri/native'

/**
 * The site a link is from, when quick download could apply to it: an https
 * host named by name. An address (IPv4 or IPv6) is no site to trust, and a
 * link carrying a user name or password is always asked about.
 */
export function quickSite(url: string): string | null {
  try {
    const u = new URL(url)
    if (u.protocol !== 'https:' || !u.hostname || u.username || u.password) return null
    const host = u.hostname.toLowerCase()
    if (host.startsWith('[') || /^\d{1,3}(\.\d{1,3}){3}$/.test(host)) return null
    return host
  } catch {
    return null
  }
}

/** Whether a link is from a site the user said downloads without asking. */
export const isQuickSite = (url: string, sites: readonly string[] | undefined): boolean => {
  const h = quickSite(url)
  return !!h && (sites ?? []).includes(h)
}

/** A page, not a file: never started without asking. */
export const isWebPage = (p: Pick<ProbeInfo, 'content_type'>): boolean => !!p.content_type && /^(text\/html|application\/xhtml\+xml)\b/i.test(p.content_type)
