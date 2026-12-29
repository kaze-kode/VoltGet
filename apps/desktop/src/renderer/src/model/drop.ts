// SPDX-License-Identifier: AGPL-3.0-only
/**
 * What something dropped on the main window (or pasted into its list) asks
 * VoltGet to add. Pure: the drop handler reads the files, this decides, and
 * the windows that already add things do the adding — Add Download for one
 * link, Batch Download for several or for a list of them, the Torrent window
 * (through the shell's launch queue) for torrent files and magnet links. A
 * Metalink file (`.meta4`, `.metalink`) goes to the Core, which adds a
 * download for each file it names.
 *
 * Only descriptors of a download are taken: links, `.torrent` and Metalink
 * files, `.url` Internet Shortcuts and text files of links. Any other file is
 * already on this PC; it is named back to the user rather than ignored or
 * "added".
 */

/** How a dropped file is treated, from its name alone. */
export type DroppedFileKind = 'torrent' | 'metalink' | 'shortcut' | 'list' | 'local'

/** Larger than any list of links someone means to import. */
export const MAX_LIST_BYTES = 4 * 1024 * 1024
/** The shell refuses a torrent larger than this (`torrent::MAX_TORRENT`). */
export const MAX_TORRENT_BYTES = 32 * 1024 * 1024
/** The Core reads no more of a Metalink document (`metalink::MAX_DOCUMENT`). */
export const MAX_METALINK_BYTES = 1024 * 1024
/** A `.url` file is a few lines; anything larger is not one. */
export const MAX_SHORTCUT_BYTES = 64 * 1024
/** As the shell's launch parser: more is not a user's intent. */
export const MAX_LINKS = 1000
const MAX_LINK_LEN = 8192

export function fileKind(name: string): DroppedFileKind {
  const ext = /\.([^.\\/]+)$/.exec(name)?.[1]?.toLowerCase()
  if (ext === 'torrent') return 'torrent'
  if (ext === 'meta4' || ext === 'metalink') return 'metalink'
  if (ext === 'url') return 'shortcut'
  if (ext === 'txt') return 'list'
  return 'local'
}

/** A dropped file, with its text once read (shortcuts and lists only). */
export interface DroppedFile {
  name: string
  kind: DroppedFileKind
  text?: string
}

export interface Links {
  /** Web links, in order, each once. */
  urls: string[]
  magnets: string[]
}

// A link starts at a scheme and runs to whitespace or to a character no
// unencoded link carries.
const LINK = /(?:https?:\/\/|magnet:\?)[^\s<>"'`]+/gi
const TRAILING = /[.,;:!?]+$/

/** Trim what prose puts after a link: a full stop, a closing bracket it did not open. */
function tidy(raw: string): string {
  let s = raw.replace(TRAILING, '')
  for (const [open, close] of [['(', ')'], ['[', ']'], ['{', '}']] as const) {
    while (s.endsWith(close) && s.split(open).length < s.split(close).length) s = s.slice(0, -1).replace(TRAILING, '')
  }
  return s
}

export function isWebLink(s: string): boolean {
  if (s.length > MAX_LINK_LEN || !/^https?:\/\//i.test(s)) return false
  try {
    const u = new URL(s)
    return (u.protocol === 'http:' || u.protocol === 'https:') && !!u.hostname
  } catch {
    return false
  }
}

/** A magnet link the Torrent window can take; the shell checks it fully. */
export function isMagnet(s: string): boolean {
  return s.length <= MAX_LINK_LEN && /^magnet:\?/i.test(s) && /[?&]xt=urn:bt[im]h:/i.test(s)
}

/**
 * The links in some text: a `text/uri-list` (comment lines skipped), a
 * browser's dragged link, or a paragraph that happens to contain some.
 */
export function linksIn(text: string): Links {
  const urls: string[] = []
  const magnets: string[] = []
  const body = text
    .split(/\r?\n/)
    .filter((l) => !l.startsWith('#'))
    .join('\n')
  for (const m of body.matchAll(LINK)) {
    const s = tidy(m[0])
    if (isMagnet(s)) {
      if (!magnets.includes(s)) magnets.push(s)
    } else if (isWebLink(s) && !urls.includes(s) && urls.length < MAX_LINKS) urls.push(s)
  }
  return { urls, magnets }
}

/**
 * The link of a Windows Internet Shortcut: `URL=` in its
 * `[InternetShortcut]` section. `null` when there is none, or when it points
 * at something VoltGet cannot download (`file:`, `javascript:` and the like).
 */
export function shortcutUrl(text: string): string | null {
  let inSection = false
  for (const raw of text.split(/\r?\n/)) {
    const line = raw.trim()
    if (line.startsWith('[')) {
      inSection = line.toLowerCase() === '[internetshortcut]'
      continue
    }
    if (!inSection) continue
    const m = /^url\s*=\s*(.*)$/i.exec(line)
    if (!m) continue
    const url = m[1].trim()
    return isWebLink(url) || isMagnet(url) ? url : null
  }
  return null
}

/** What a drop adds, and what it names back to the user. */
export interface DropPlan {
  /** Indices into the dropped files. */
  torrents: number[]
  /** Indices into the dropped files: Metalink documents. */
  metalinks: number[]
  magnets: string[]
  /** Links to add: from dragged text and from shortcuts. */
  urls: string[]
  /** Text files of links, to review in Batch Download. */
  lists: { name: string; urls: string[] }[]
  /** Shortcuts and text files with no link VoltGet can add. */
  unusable: string[]
  /** Files that are not descriptors of a download: already on this PC. */
  local: string[]
}

export const planIsEmpty = (p: DropPlan): boolean =>
  !p.torrents.length && !p.metalinks.length && !p.magnets.length && !p.urls.length && !p.lists.length && !p.unusable.length && !p.local.length

/**
 * Decide what a drop adds. `text` is the drop's `text/uri-list`, or its
 * plain text when it has no list.
 *
 * A browser dragging a picture or a link hands over the picture as a file
 * too; when the drop also carries links and every file is an ordinary one,
 * the files are the browser's, not the user's, and are left out.
 */
export function planDrop(files: readonly DroppedFile[], text: string): DropPlan {
  const plan: DropPlan = { torrents: [], metalinks: [], magnets: [], urls: [], lists: [], unusable: [], local: [] }
  const links = linksIn(text)
  const addUrl = (u: string): void => {
    if (!plan.urls.includes(u) && plan.urls.length < MAX_LINKS) plan.urls.push(u)
  }
  const addMagnet = (m: string): void => {
    if (!plan.magnets.includes(m)) plan.magnets.push(m)
  }
  links.urls.forEach(addUrl)
  links.magnets.forEach(addMagnet)
  const browserFiles = (links.urls.length > 0 || links.magnets.length > 0) && files.every((f) => f.kind === 'local')
  files.forEach((f, i) => {
    switch (f.kind) {
      case 'torrent':
        plan.torrents.push(i)
        break
      case 'metalink':
        plan.metalinks.push(i)
        break
      case 'shortcut': {
        const url = f.text === undefined ? null : shortcutUrl(f.text)
        if (url === null) plan.unusable.push(f.name)
        else if (isMagnet(url)) addMagnet(url)
        else addUrl(url)
        break
      }
      case 'list': {
        const found = f.text === undefined ? { urls: [], magnets: [] } : linksIn(f.text)
        if (found.urls.length) plan.lists.push({ name: f.name, urls: found.urls })
        found.magnets.forEach(addMagnet)
        if (!found.urls.length && !found.magnets.length) plan.unusable.push(f.name)
        break
      }
      case 'local':
        if (!browserFiles) plan.local.push(f.name)
        break
    }
  })
  return plan
}

/** Where the links go: none, Add Download for one, Batch Download for more or for a list. */
export type LinkTarget = { kind: 'none' } | { kind: 'add'; url: string } | { kind: 'batch'; text: string }

export function linkTarget(p: Pick<DropPlan, 'urls' | 'lists'>): LinkTarget {
  const all = [...p.urls]
  for (const l of p.lists) for (const u of l.urls) if (!all.includes(u) && all.length < MAX_LINKS) all.push(u)
  if (!all.length) return { kind: 'none' }
  if (all.length === 1 && !p.lists.length) return { kind: 'add', url: all[0] }
  return { kind: 'batch', text: all.join('\n') }
}

/**
 * Whether a drag is one this window might take: from outside VoltGet (a
 * row or a column header dragged inside it starts a drag here first), and
 * carrying files or text.
 */
export function isExternalDrag(types: readonly string[], internal: boolean): boolean {
  if (internal) return false
  return types.includes('Files') || types.includes('text/uri-list') || types.includes('text/plain')
}
