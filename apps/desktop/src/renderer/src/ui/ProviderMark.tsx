// SPDX-License-Identifier: AGPL-3.0-only
/**
 * A Cloud service's mark beside its name.
 *
 * Generic WebDAV has VoltGet's own icon: a cloud holding a small server,
 * joined to a network below — blue #2563EB with a cyan #0891B2 accent, no
 * text, drawn on a 24-unit grid so it stays legible from 20 to 48 pixels,
 * and the same in light and dark themes (its colours sit on their own, not
 * on the page's).
 *
 * The other services' official logos are their owners' artwork, used only
 * as their brand guidelines allow and only once the licensed files are in
 * the build (they are not yet). Until then each shows a neutral lettermark:
 * plainly not the brand's logo, and never coloured to look like one. The
 * service is always named in text beside it, so the mark is decorative.
 */

import type { CloudProvider } from '../tauri/cloud'

/** VoltGet's WebDAV icon. `title`: when it stands alone (no name beside it). */
export function WebDavIcon({ size = 24, title }: { size?: number; title?: string }): JSX.Element {
  return (
    <svg
      className="webdav-icon"
      width={size}
      height={size}
      viewBox="0 0 24 24"
      xmlns="http://www.w3.org/2000/svg"
      role={title ? 'img' : undefined}
      aria-label={title}
      aria-hidden={title ? undefined : true}
      focusable="false"
    >
      {/* The cloud. */}
      <path d="M7.4 14.6h9.9a3.7 3.7 0 0 0 .5-7.37A5.3 5.3 0 0 0 7.4 6.1a4.25 4.25 0 0 0 0 8.5z" fill="#2563EB" />
      {/* The server inside it: two drives, each with its light. */}
      <rect x="8.6" y="7.3" width="6.8" height="2.5" rx="0.7" fill="#FFFFFF" />
      <rect x="8.6" y="10.5" width="6.8" height="2.5" rx="0.7" fill="#FFFFFF" />
      <circle cx="10" cy="8.55" r="0.6" fill="#0891B2" />
      <circle cx="10" cy="11.75" r="0.6" fill="#0891B2" />
      {/* The network it is reached over. */}
      <path d="M12 14.6v3.6M5.6 19.6h12.8" stroke="#0891B2" strokeWidth="1.7" strokeLinecap="round" fill="none" />
      <circle cx="5.6" cy="19.6" r="1.55" fill="#0891B2" />
      <circle cx="12" cy="19.6" r="1.55" fill="#0891B2" />
      <circle cx="18.4" cy="19.6" r="1.55" fill="#0891B2" />
    </svg>
  )
}

/** A neutral lettermark until a service's licensed logo is in the build. */
const LETTERS: Record<Exclude<CloudProvider, 'webdav'>, string> = {
  google_drive: 'G',
  one_drive: 'O',
  dropbox: 'D',
  s3: 'S3',
  telegram: 'T',
  nextcloud: 'N',
  mediafire: 'MF',
  box: 'B',
  pcloud: 'P',
  mega: 'M'
}

export function ProviderMark({ provider, size = 24 }: { provider: CloudProvider; size?: number }): JSX.Element {
  if (provider === 'webdav') return <WebDavIcon size={size} />
  const letters = LETTERS[provider]
  return (
    <span className="provider-mark" aria-hidden="true" style={{ width: size, height: size, fontSize: letters.length > 1 ? size * 0.38 : size * 0.5 }}>
      {letters}
    </span>
  )
}
