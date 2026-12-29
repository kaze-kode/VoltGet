// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Copy Support Information: what someone helping with a problem needs to
 * know about this VoltGet, and nothing private.
 *
 * Included: the version and channel, Windows and the architecture, the
 * language and detail level, counts of downloads by status, the browser
 * integration summary, whether a proxy and quotas are set, and the typed
 * error codes of recent failures. Never included: a URL, a host name, a file
 * name or path, a cookie, a password, a token, a proxy address or its login.
 * The report is in English, the language support reads, whatever the
 * interface's language; the facts in it are the same either way.
 */

import { presentation } from '../model/status'
import type { DownloadItem } from '../tauri/store'

export interface SystemFacts {
  /** "Windows 11", "Windows 10", or "Windows" when the version is not known. */
  os: string
  /** "x64", "arm64", or "" when not known. */
  arch: string
}

interface HighEntropy {
  platformVersion?: string
  architecture?: string
  bitness?: string
}

/**
 * Windows and the architecture, from the web view's client hints (Windows 11
 * reports a platform version of 13 or more). Unknown rather than guessed.
 */
export async function systemFacts(nav: Navigator = navigator): Promise<SystemFacts> {
  const ua = (nav as Navigator & { userAgentData?: { getHighEntropyValues?: (h: string[]) => Promise<HighEntropy> } }).userAgentData
  try {
    const v = (await ua?.getHighEntropyValues?.(['platformVersion', 'architecture', 'bitness'])) ?? {}
    const major = Number((v.platformVersion ?? '').split('.')[0])
    const os = Number.isFinite(major) && v.platformVersion ? (major >= 13 ? 'Windows 11' : 'Windows 10') : 'Windows'
    const arch = v.architecture === 'arm' ? 'arm64' : v.architecture === 'x86' ? (v.bitness === '64' ? 'x64' : 'x86') : ''
    return { os, arch }
  } catch {
    return { os: 'Windows', arch: '' }
  }
}

export interface SupportInput {
  version: string
  channel: 'release' | 'development'
  system: SystemFacts
  language: string
  detailLevel: string
  contract: number
  downloads: readonly DownloadItem[]
  /** The status bar's browser summary, already free of anything private. */
  browsers: string
  proxy: boolean
  quotas: number
  /** Typed codes of recent failures, e.g. `http_404`. */
  recentErrors: readonly string[]
}

/** The report, as plain text. Pure, so what it may contain is tested. */
export function supportText(i: SupportInput): string {
  const buckets = new Map<string, number>()
  for (const d of i.downloads) {
    const b = presentation(d).bucket
    buckets.set(b, (buckets.get(b) ?? 0) + 1)
  }
  const byStatus = [...buckets.entries()].sort().map(([b, n]) => `${b} ${n}`).join(', ') || 'none'
  // An error code is a short machine word; anything else is not one and is
  // left out rather than risk copying text that came from a server.
  const codes = [...new Set(i.recentErrors.filter((c) => /^[a-z0-9_.-]{1,48}$/i.test(c)))]
  return [
    'VoltGet support information',
    `Version: ${i.version || 'unknown'} (${i.channel})`,
    `Windows: ${i.system.os}${i.system.arch ? ` ${i.system.arch}` : ''}`,
    `Language: ${i.language}`,
    `Detail level: ${i.detailLevel}`,
    `Core contract: ${i.contract}`,
    `Downloads: ${i.downloads.length} (${byStatus})`,
    `Browser integration: ${i.browsers}`,
    `Proxy: ${i.proxy ? 'set' : 'none'}`,
    `Data quotas: ${i.quotas}`,
    `Recent error codes: ${codes.length ? codes.join(', ') : 'none'}`
  ].join('\r\n')
}
