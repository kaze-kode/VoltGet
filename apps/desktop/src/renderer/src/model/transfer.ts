// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The protocol-neutral transfer model.
 *
 * Every row in VoltGet is a transfer with a protocol, and what the UI offers
 * for it follows from that protocol's capabilities — never from "is this
 * HTTP?" checks scattered through components. A column, a Properties tab, a
 * filter or a command that only makes sense for some transfers names the
 * capability it needs; a protocol that has it gets it.
 *
 * HTTP, HTTPS, streamed media (HLS/DASH, video pages) and BitTorrent. Each
 * arrived by adding a row here and the data behind it, not by teaching the
 * windows a new kind of download: the Torrents section of the sidebar, the
 * protocol filter, the Seeds, Peers and Ratio columns and the Files, Peers
 * and Trackers tabs are all consequences of this table.
 *
 * A **route** is the second axis, and a smaller one. A debrid-assisted
 * download is the same protocol reached a different way: a debrid torrent is
 * still a torrent, but VoltGet is not in its swarm, so it has no peers, no
 * trackers and nothing to upload. Rather than invent a fifth protocol for
 * every combination, a route says which capabilities it takes away and which
 * it adds. `hasCapability` reads both.
 */

import type { MessageKey } from '../i18n'

export type TransferProtocol = 'http' | 'https' | 'ftp' | 'media' | 'bittorrent'

/**
 * What a protocol can do, as the UI needs to know it. Adding a capability is
 * cheap; checking a protocol id in a component is not allowed.
 */
export type Capability =
  /** Several connections to one source (Volt Boost); has a connection count. */
  | 'connections'
  /** Can spread over several network adapters (Multi-WAN). */
  | 'multiLink'
  /** Has one source URL the user can copy or download again. */
  | 'sourceUrl'
  /** The Core reports HTTP-level facts: final URL, content type, validator. */
  | 'httpDetails'
  /** Charged to the priority-weighted bandwidth budgets. */
  | 'priority'
  /** Several files, of which the user chooses. */
  | 'files'
  /** Other people are on the other end, and there are a number of them. */
  | 'peers'
  /** It is found through trackers. */
  | 'trackers'
  /** It is fetched and verified in pieces. */
  | 'pieces'
  /** It sends as well as receives. */
  | 'upload'
  /** A service somewhere else did part of the work, and can say how it went. */
  | 'remote'

/** How protocols are grouped for filtering: HTTP and HTTPS are one kind of download. */
export type ProtocolGroup = 'web' | 'media' | 'torrent'

/** How a transfer reaches its source. */
export type TransferRoute = 'native' | 'debrid'

export interface ProtocolDef {
  id: TransferProtocol
  label: MessageKey
  group: ProtocolGroup
  capabilities: ReadonlySet<Capability>
  /** A backend for it exists in this build. */
  available: boolean
}

const caps = (...c: Capability[]): ReadonlySet<Capability> => new Set(c)

const HTTP_CAPS = caps('connections', 'multiLink', 'sourceUrl', 'httpDetails', 'priority')

export const PROTOCOLS: Readonly<Record<TransferProtocol, ProtocolDef>> = {
  http: { id: 'http', label: 'protocol.http', group: 'web', capabilities: HTTP_CAPS, available: true },
  https: { id: 'https', label: 'protocol.https', group: 'web', capabilities: HTTP_CAPS, available: true },
  // FTP, FTPS and FTP over explicit TLS: one connection, resumed with REST.
  ftp: { id: 'ftp', label: 'protocol.ftp', group: 'web', capabilities: caps('sourceUrl', 'priority'), available: true },
  // Media is fetched segment by segment through the same budgets, one link.
  media: { id: 'media', label: 'protocol.media', group: 'media', capabilities: caps('sourceUrl', 'priority'), available: true },
  // A torrent has no connection count or adapter list of its own: those are
  // the file engine's, and a swarm is neither. Priority still orders which
  // torrent a queue starts first.
  bittorrent: { id: 'bittorrent', label: 'protocol.bittorrent', group: 'torrent', capabilities: caps('files', 'peers', 'trackers', 'pieces', 'upload', 'priority'), available: true }
}

export const PROTOCOL_GROUP_LABEL: Readonly<Record<ProtocolGroup, MessageKey>> = {
  web: 'filter.protocol.web',
  media: 'filter.protocol.media',
  torrent: 'filter.protocol.torrent'
}

/** The groups a filter offers: those with a backend in this build. */
export const availableGroups = (): ProtocolGroup[] => [...new Set(availableProtocols().map((p) => p.group))]

/** Protocols with a backend, in the order filters list them. */
export const availableProtocols = (): ProtocolDef[] => Object.values(PROTOCOLS).filter((p) => p.available)

/** Whether any available protocol offers `c`: a column or tab for it is worth listing. */
export const anyProtocolHas = (c: Capability): boolean => availableProtocols().some((p) => p.capabilities.has(c))

/**
 * The protocol of a Core job. A torrent is one the Core reports torrent facts
 * for; its URL is a magnet link, which is the same answer read another way.
 */
export function protocolFor(url: string, media: string | null | undefined, torrent?: unknown): TransferProtocol {
  if (torrent) return 'bittorrent'
  if (media) return 'media'
  if (/^magnet:/i.test(url)) return 'bittorrent'
  if (/^ftp(e?s)?:/i.test(url)) return 'ftp'
  // Windows Media streams are recorded as media, whatever the Core says.
  if (/^mms[ht]?:/i.test(url)) return 'media'
  return /^http:/i.test(url) ? 'http' : 'https'
}

/** Whether text is a magnet link, without parsing it. */
export const isMagnet = (text: string): boolean => /^\s*magnet:\?/i.test(text)

/** Whether a path names a `.torrent` file. */
export const isTorrentFile = (path: string): boolean => /\.torrent$/i.test(path.trim())

/**
 * What a route changes about a transfer.
 *
 * A debrid torrent is fetched by the provider and handed to VoltGet as plain
 * HTTP links: there is no swarm on this machine, so peers, trackers, pieces
 * and uploading are not facts about it, and showing empty columns for them
 * would be worse than not showing them. What it gains is a remote side worth
 * reporting.
 */
const ROUTE_REMOVES: Readonly<Record<TransferRoute, ReadonlySet<Capability>>> = {
  native: caps(),
  debrid: caps('peers', 'trackers', 'pieces', 'upload')
}

const ROUTE_ADDS: Readonly<Record<TransferRoute, ReadonlySet<Capability>>> = {
  native: caps(),
  debrid: caps('remote')
}

export const hasCapability = (d: { protocol: TransferProtocol; route?: TransferRoute }, c: Capability): boolean => {
  const route = d.route ?? 'native'
  if (ROUTE_ADDS[route].has(c)) return true
  if (ROUTE_REMOVES[route].has(c)) return false
  return PROTOCOLS[d.protocol].capabilities.has(c)
}

const MANIFEST_TYPES = ['application/vnd.apple.mpegurl', 'application/x-mpegurl', 'audio/mpegurl', 'audio/x-mpegurl', 'application/dash+xml']

/**
 * Whether a link is an HLS playlist or a DASH manifest — a stream the Core
 * downloads segment by segment — by its path or by what the server said it
 * is. A video site's page is not: that needs a resolver.
 */
export function isStreamManifest(url: string, contentType?: string | null): boolean {
  const type = (contentType ?? '').split(';')[0].trim().toLowerCase()
  if (MANIFEST_TYPES.includes(type)) return true
  try {
    return /\.(m3u8|mpd)$/i.test(new URL(url).pathname)
  } catch {
    return false
  }
}
