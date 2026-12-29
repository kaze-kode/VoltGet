// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The VoltGet Guide: articles bundled with the app, in every language VoltGet
 * speaks, so help works offline and says the same as the product.
 *
 * An article is two messages, `help.<id>.title` and `help.<id>.body`. A body
 * is plain text with four conventions a translator can read:
 *
 *   a blank line          → a new paragraph
 *   "§ Heading"           → a small heading
 *   "- item"              → a bulleted list
 *   "1. step"             → a numbered list
 *
 * Only concepts that exist in the product are described, and an article that
 * has a window to go with it offers the way there (`ARTICLE_ACTIONS`).
 */

import type { MessageKey, T } from '../i18n'
import type { ToolWindow } from '../tauri/native'

export type ArticleId =
  | 'gettingStarted'
  | 'howItWorks'
  | 'browser'
  | 'boost'
  | 'queues'
  | 'torrent'
  | 'organize'
  | 'insights'
  | 'security'
  | 'proxy'
  | 'backup'
  | 'cloud'
  | 'tStart'
  | 'tResume'
  | 'tBrowser'
  | 'tSpeed'
  | 'tProxy'
  | 'tDrive'
  | 'tPeers'
  | 'tScan'
  | 'legal'

export type HelpSectionId = 'start' | 'features' | 'trouble' | 'legal'

export const HELP_SECTIONS: readonly { id: HelpSectionId; label: MessageKey; articles: readonly ArticleId[] }[] = [
  { id: 'start', label: 'help.section.start', articles: ['gettingStarted', 'howItWorks'] },
  { id: 'features', label: 'help.section.features', articles: ['browser', 'boost', 'queues', 'torrent', 'organize', 'insights', 'security', 'proxy', 'backup', 'cloud'] },
  { id: 'trouble', label: 'help.section.trouble', articles: ['tStart', 'tResume', 'tBrowser', 'tSpeed', 'tProxy', 'tDrive', 'tPeers', 'tScan'] },
  // The copyright line and every open-source component's notice (About › Legal notices opens it).
  { id: 'legal', label: 'help.section.legal', articles: ['legal'] }
]

export const ALL_ARTICLES: readonly ArticleId[] = HELP_SECTIONS.flatMap((s) => s.articles)

export const isArticle = (v: unknown): v is ArticleId => typeof v === 'string' && (ALL_ARTICLES as readonly string[]).includes(v)

export const titleKey = (id: ArticleId): MessageKey => `help.${id}.title` as MessageKey
export const bodyKey = (id: ArticleId): MessageKey => `help.${id}.body` as MessageKey

/** The window an article is about, where there is one; Options with its page. */
export const ARTICLE_ACTIONS: Partial<Record<ArticleId, { window: ToolWindow; focus?: string; name: MessageKey }>> = {
  browser: { window: 'browser', name: 'window.browser' },
  tBrowser: { window: 'browser', name: 'window.browser' },
  boost: { window: 'network', name: 'window.network' },
  tSpeed: { window: 'network', name: 'window.network' },
  queues: { window: 'queues', name: 'window.queues' },
  tStart: { window: 'queues', name: 'window.queues' },
  insights: { window: 'insights', name: 'window.insights' },
  organize: { window: 'options', focus: 'rules', name: 'options.page.rules' },
  proxy: { window: 'options', focus: 'proxy', name: 'options.page.proxy' },
  tProxy: { window: 'options', focus: 'proxy', name: 'options.page.proxy' },
  backup: { window: 'options', focus: 'data', name: 'options.page.data' },
  cloud: { window: 'options', focus: 'cloud', name: 'options.page.cloud' },
  security: { window: 'insights', focus: 'security', name: 'insights.tab.security' },
  tScan: { window: 'insights', focus: 'security', name: 'insights.tab.security' }
}

/** One block of an article body. */
export type Block = { kind: 'p'; text: string } | { kind: 'h'; text: string } | { kind: 'ul'; items: string[] } | { kind: 'ol'; items: string[] }

/** Parse a body by the conventions above. Lines of a list run until a blank line or another kind of line. */
export function blocks(body: string): Block[] {
  const out: Block[] = []
  let para: string[] = []
  const flush = (): void => {
    if (para.length) out.push({ kind: 'p', text: para.join(' ') })
    para = []
  }
  for (const raw of body.split(/\r?\n/)) {
    const line = raw.trim()
    if (!line) {
      flush()
      continue
    }
    const bullet = /^[-•]\s+(.*)$/.exec(line)
    const step = /^\d+[.)]\s+(.*)$/.exec(line)
    if (line.startsWith('§')) {
      flush()
      out.push({ kind: 'h', text: line.replace(/^§\s*/, '') })
    } else if (bullet || step) {
      flush()
      const kind = bullet ? 'ul' : 'ol'
      const text = (bullet ?? step)![1]
      const last = out[out.length - 1]
      if (last && last.kind === kind) last.items.push(text)
      else out.push({ kind, items: [text] })
    } else {
      para.push(line)
    }
  }
  flush()
  return out
}

const fold = (s: string): string => s.toLocaleLowerCase().normalize('NFKD').replace(/\p{M}/gu, '')

/**
 * The articles matching a search, best first: every word must appear in the
 * title or the body; a match in the title ranks above one only in the body.
 * Local and immediate — the whole guide is a few thousand words.
 */
export function searchArticles(query: string, t: T): ArticleId[] {
  const words = fold(query).split(/\s+/).filter(Boolean)
  if (!words.length) return [...ALL_ARTICLES]
  const scored: { id: ArticleId; score: number }[] = []
  for (const id of ALL_ARTICLES) {
    const title = fold(t(titleKey(id)))
    const body = fold(t(bodyKey(id)))
    if (!words.every((w) => title.includes(w) || body.includes(w))) continue
    scored.push({ id, score: words.filter((w) => title.includes(w)).length })
  }
  return scored.sort((a, b) => b.score - a.score).map((s) => s.id)
}
