// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The VoltGet Guide: getting started, how VoltGet works, each feature, and
 * troubleshooting — bundled, translated and searchable offline
 * (`help/articles.ts`). An article about a window offers the way there.
 * Support information is copied from here and from the Help menu.
 */

import { useEffect, useMemo, useRef, useState } from 'react'
import { ClipboardCopy, Search, X } from 'lucide-react'
import { useI18n } from '../i18n'
import { openTool } from '../app/windows'
import { closeThisWindow, currentWindow, onWindowArgs } from '../tauri/native'
import { ARTICLE_ACTIONS, blocks, bodyKey, HELP_SECTIONS, isArticle, searchArticles, titleKey, type ArticleId } from '../help/articles'
import { useSupportInfo } from '../help/useSupportInfo'
import { ThirdPartyNotices } from '../help/ThirdPartyNotices'
import { Frame } from './Frame'
import { ICON } from '../ui/icons'

const articleFrom = (args: unknown): ArticleId | null => {
  const a = (args as { article?: unknown } | null)?.article
  return isArticle(a) ? a : null
}

export function HelpWindow(): JSX.Element {
  const { t } = useI18n()
  const [article, setArticle] = useState<ArticleId>(() => articleFrom(currentWindow().args) ?? 'gettingStarted')
  const [query, setQuery] = useState('')
  const copySupport = useSupportInfo()
  const body = useRef<HTMLDivElement>(null)
  // Asked again with another article (the Help menu): show that one.
  useEffect(() => {
    let off: (() => void) | undefined
    void onWindowArgs((a) => {
      const next = articleFrom(a)
      if (next) {
        setQuery('')
        setArticle(next)
      }
    }).then((u) => (off = u))
    return () => off?.()
  }, [])
  // A block body: Chromium's scrollTo now returns a promise, which React would take for a cleanup.
  useEffect(() => {
    body.current?.scrollTo?.({ top: 0 })
  }, [article])

  const found = useMemo(() => (query.trim() ? searchArticles(query, t) : null), [query, t])
  const action = ARTICLE_ACTIONS[article]
  const open = (id: ArticleId): void => setArticle(id)

  return (
    <Frame
      kind="help"
      className="help"
      buttons={
        <>
          <button className="btn" onClick={() => void copySupport()}>
            <ClipboardCopy size={ICON.inline} aria-hidden="true" /> {t('help.support.copy')}
          </button>
          <span className="spacer" />
          <button className="btn btn-primary" onClick={() => void closeThisWindow()}>{t('common.close')}</button>
        </>
      }
    >
      <div className="split help-split">
        <nav className="pages help-nav" aria-label={t('window.help')}>
          <div className="search" role="search">
            <Search size={ICON.inline} aria-hidden="true" />
            <input type="search" value={query} placeholder={t('help.search')} aria-label={t('help.search')} spellCheck={false} onChange={(e) => setQuery(e.target.value)} onKeyDown={(e) => e.key === 'Escape' && query && (e.stopPropagation(), setQuery(''))} />
            {query && (
              <button className="clear" aria-label={t('filter.clear')} title={t('filter.clear')} onClick={() => setQuery('')}>
                <X size={ICON.inline} />
              </button>
            )}
          </div>
          {found ? (
            <div className="page-group" role="group" aria-label={t('help.results')}>
              <div className="page-group-title" aria-live="polite">{found.length ? t('help.resultsCount', { count: found.length }) : t('help.noResults')}</div>
              {found.map((id) => (
                <button key={id} className={'page-tab' + (id === article ? ' active' : '')} aria-current={id === article ? 'page' : undefined} onClick={() => open(id)}>
                  {t(titleKey(id))}
                </button>
              ))}
            </div>
          ) : (
            HELP_SECTIONS.map((s) => (
              <div key={s.id} className="page-group" role="group" aria-labelledby={`hs-${s.id}`}>
                <div className="page-group-title" id={`hs-${s.id}`}>{t(s.label)}</div>
                {s.articles.map((id) => (
                  <button key={id} className={'page-tab' + (id === article ? ' active' : '')} aria-current={id === article ? 'page' : undefined} onClick={() => open(id)}>
                    {t(titleKey(id))}
                  </button>
                ))}
              </div>
            ))
          )}
        </nav>
        <article className="page help-article" ref={body} aria-labelledby="help-title" tabIndex={0}>
          <h1 id="help-title" className="help-title">{t(titleKey(article))}</h1>
          {blocks(t(bodyKey(article))).map((b, i) =>
            b.kind === 'h' ? (
              <h2 key={i} className="section-title">{b.text}</h2>
            ) : b.kind === 'p' ? (
              <p key={i}>{b.text}</p>
            ) : b.kind === 'ul' ? (
              <ul key={i}>{b.items.map((x, j) => <li key={j}>{x}</li>)}</ul>
            ) : (
              <ol key={i}>{b.items.map((x, j) => <li key={j}>{x}</li>)}</ol>
            )
          )}
          {article === 'legal' && <ThirdPartyNotices />}
          {action && (
            <div className="section-actions start">
              <button className="btn btn-sm" onClick={() => void openTool(action.window, t, action.focus ? { args: { focus: action.focus } } : {})}>
                {t('help.open', { name: t(action.name) })}
              </button>
            </div>
          )}
          {HELP_SECTIONS.find((s) => s.id === 'trouble')!.articles.includes(article) && (
            <section className="panel-section help-support">
              <h2 className="section-title">{t('help.support.title')}</h2>
              <p className="muted">{t('help.support.body')}</p>
              <div className="section-actions start">
                <button className="btn btn-sm" onClick={() => void copySupport()}>
                  <ClipboardCopy size={ICON.inline} aria-hidden="true" /> {t('help.support.copy')}
                </button>
              </div>
            </section>
          )}
        </article>
      </div>
    </Frame>
  )
}
