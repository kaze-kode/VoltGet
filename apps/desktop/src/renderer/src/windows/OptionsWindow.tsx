// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Options. Only pages backed by working features are listed; features still
 * to be migrated (updates, site logins) have no page until they do.
 *
 * Pages are grouped by task (audit §19.3) — General; Downloads & files;
 * Network; Sources; Cloud & services; Automation; Privacy & data — in one
 * navigation list: the arrows move through every page, and each group is a
 * labelled group for a screen reader. A search above the list finds any
 * setting by its label, its help or a common other word for it, and opens
 * the page at it (GUI-082).
 *
 * The detail level hides only the pages that belong to a higher level; the
 * pages every user needs (Proxy, Speed & connections) show at Simple, with
 * their finer settings folded away there (GUI-086).
 *
 * Saving follows one rule (optionsModel): a page with a form that holds
 * unsaved input keeps the window from closing, or switching page, without
 * asking (GUI-073); and a window whose settings could not be read shows
 * that, with Retry, instead of defaults that a Save would write (GUI-075).
 */

import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from 'react'
import { Search } from 'lucide-react'
import { nextIndex } from '../ui/roving'
import { useI18n, type MessageKey } from '../i18n'
import { currentWindow, onWindowArgs } from '../tauri/native'
import { Frame } from './Frame'
import { ArchivesPanel, BrowserPagePanel, CategoriesPanel, ConnectionsPanel, DownloadsPanel, GeneralPanel, IntegrationsPanel, MediaPanel, NetworksPanel, NotificationsPanel, PrivacyPanel, ProxyPanel, TorrentsPanel } from './OptionsPanels'
import { QuotasPanel } from './QuotasPanel'
import { CloudPanel } from './CloudPanel'
import { DataPanel, LocalApiPanel, OrganizationPanel, ProvidersPanel, RulesPanel } from './PlatformPanels'
import { useCore, usePrefs, useStore } from '../app/context'
import { shows, type DetailLevel } from '../tauri/platform'
import { requestClose, useCloseGuard } from '../ui/closeGuard'
import { useConfirm } from '../ui/ConfirmDialog'
import { DraftContext, useDraftRegistry } from './optionsModel'
import { searchSettings, type SettingHit } from './optionsIndex'
import { ICON } from '../ui/icons'

export type OptionsPage =
  | 'general'
  | 'downloads'
  | 'notifications'
  | 'connections'
  | 'networks'
  | 'quotas'
  | 'rules'
  | 'organization'
  | 'archives'
  | 'media'
  | 'proxy'
  | 'browser'
  | 'integrations'
  | 'providers'
  | 'cloud'
  | 'torrents'
  | 'categories'
  | 'privacy'
  | 'data'
  | 'localApi'

export type OptionsGroup = 'general' | 'files' | 'network' | 'sources' | 'services' | 'automation' | 'privacy'

export const OPTIONS_GROUP_LABEL: Record<OptionsGroup, MessageKey> = {
  general: 'options.group.general',
  files: 'options.group.files',
  network: 'options.group.network',
  sources: 'options.group.sources',
  services: 'options.group.services',
  automation: 'options.group.automation',
  privacy: 'options.group.privacy'
}

/**
 * Every page, and the least detail level it shows at (Stage B disclosure):
 * the same settings underneath, only fewer pages at Simple.
 */
export const OPTIONS_PAGES: { id: OptionsPage; group: OptionsGroup; label: MessageKey; level: DetailLevel; render: () => ReactNode }[] = [
  { id: 'general', group: 'general', label: 'options.page.general', level: 'simple', render: () => <GeneralPanel /> },
  { id: 'notifications', group: 'general', label: 'options.page.notifications', level: 'simple', render: () => <NotificationsPanel /> },
  { id: 'downloads', group: 'files', label: 'options.page.downloads', level: 'simple', render: () => <DownloadsPanel /> },
  { id: 'categories', group: 'files', label: 'options.page.categories', level: 'simple', render: () => <CategoriesPanel /> },
  { id: 'archives', group: 'files', label: 'options.page.archives', level: 'simple', render: () => <ArchivesPanel /> },
  { id: 'connections', group: 'network', label: 'options.page.speed', level: 'simple', render: () => <ConnectionsPanel /> },
  { id: 'networks', group: 'network', label: 'options.page.networks', level: 'advanced', render: () => <NetworksPanel /> },
  { id: 'proxy', group: 'network', label: 'options.page.proxy', level: 'simple', render: () => <ProxyPanel /> },
  { id: 'quotas', group: 'network', label: 'options.page.quotas', level: 'advanced', render: () => <QuotasPanel /> },
  { id: 'browser', group: 'sources', label: 'options.page.browserClipboard', level: 'simple', render: () => <BrowserPagePanel /> },
  // The settings every torrent shares (the toolbar's Torrent, Tools › Torrent Settings).
  { id: 'torrents', group: 'sources', label: 'options.page.torrents', level: 'simple', render: () => <TorrentsPanel /> },
  { id: 'media', group: 'sources', label: 'options.page.media', level: 'advanced', render: () => <MediaPanel /> },
  { id: 'cloud', group: 'services', label: 'options.page.cloud', level: 'simple', render: () => <CloudPanel /> },
  { id: 'integrations', group: 'services', label: 'options.page.integrations', level: 'advanced', render: () => <IntegrationsPanel /> },
  { id: 'providers', group: 'services', label: 'options.page.providers', level: 'advanced', render: () => <ProvidersPanel /> },
  { id: 'rules', group: 'automation', label: 'options.page.rules', level: 'advanced', render: () => <RulesPanel /> },
  { id: 'organization', group: 'automation', label: 'options.page.organization', level: 'advanced', render: () => <OrganizationPanel /> },
  { id: 'privacy', group: 'privacy', label: 'options.page.privacy', level: 'simple', render: () => <PrivacyPanel /> },
  { id: 'data', group: 'privacy', label: 'options.page.data', level: 'simple', render: () => <DataPanel /> },
  { id: 'localApi', group: 'privacy', label: 'options.page.localApi', level: 'expert', render: () => <LocalApiPanel /> }
]

/** Pages asked for by an older name: Interface and Advanced are part of General now. */
const RENAMED: Record<string, OptionsPage> = { advanced: 'general', interface: 'general' }

const pageFrom = (args: unknown): OptionsPage | null => {
  const raw = (args as { focus?: unknown } | null)?.focus
  const f = typeof raw === 'string' ? RENAMED[raw] ?? raw : raw
  return OPTIONS_PAGES.some((p) => p.id === f) ? (f as OptionsPage) : null
}

/** Where a search result points: the page, the section's title, and the matched label. */
interface Target {
  page: OptionsPage
  section: string
  label: string | null
}

/**
 * Bring a section into view: unfold any "More settings" around it, scroll
 * it to the top of the page, mark it for a moment and put the keyboard on its
 * first control (or on the control whose label matched).
 */
function reveal(target: Target): boolean {
  const page = document.getElementById('options-page')
  if (!page) return false
  const sections = Array.from(page.querySelectorAll<HTMLElement>('.opt-section'))
  const section = sections.find((s) => s.querySelector('.opt-title')?.textContent?.trim() === target.section)
  if (!section) return false
  for (let d = section.closest('details'); d; d = d.parentElement?.closest('details') ?? null) d.open = true
  section.scrollIntoView?.({ block: 'start' })
  section.classList.add('search-hit')
  window.setTimeout(() => section.classList.remove('search-hit'), 1600)
  let control: HTMLElement | null = null
  if (target.label) {
    const label = Array.from(section.querySelectorAll<HTMLElement>('label, .field-label, legend')).find((l) => l.textContent?.trim().startsWith(target.label ?? ''))
    const id = label?.getAttribute('for')
    control = (id ? document.getElementById(id) : null) ?? label?.querySelector<HTMLElement>('input, select, textarea, button') ?? null
  }
  control ??= section.querySelector<HTMLElement>('input:not([disabled]), select:not([disabled]), textarea:not([disabled]), button:not([disabled])')
  control?.focus({ preventScroll: true })
  return true
}

export function OptionsWindow(): JSX.Element {
  const { t } = useI18n()
  const { prefs } = usePrefs()
  const view = useCore()
  const store = useStore()
  const ask = useConfirm()
  // A page asked for by name (Rules… from the menu) shows whatever the level.
  const [asked, setAsked] = useState<OptionsPage | null>(() => pageFrom(currentWindow().args))
  const pages = OPTIONS_PAGES.filter((p) => shows(prefs.detailLevel, p.level) || p.id === asked)
  const [page, setPage] = useState<OptionsPage>(() => pageFrom(currentWindow().args) ?? 'general')

  // Forms with unsaved input on the page shown (GUI-073).
  const [registry, dirty] = useDraftRegistry()
  useCloseGuard(dirty)
  const dirtyRef = useRef(dirty)
  dirtyRef.current = dirty
  // A search result: the page opens at its section.
  const [target, setTarget] = useState<Target | null>(null)

  /** Leave the page only when it holds no draft, or the user lets it go. */
  const go = useCallback(
    async (next: OptionsPage, target: Target | null = null): Promise<boolean> => {
      if (next !== page && dirtyRef.current) {
        const i = await ask({
          title: t('options.leaveTitle'),
          body: t('options.leaveBody'),
          tone: 'warn',
          buttons: [
            { label: t('draft.keep'), kind: 'secondary' },
            { label: t('draft.discard'), kind: 'danger' }
          ],
          cancelIndex: 0
        })
        if (i !== 1) return false
      }
      setPage(next)
      setTarget(target)
      return true
    },
    [ask, page, t]
  )

  useEffect(() => {
    let off: (() => void) | undefined
    void onWindowArgs((a) => {
      const p = pageFrom(a)
      if (p) {
        setAsked(p)
        void go(p)
      }
    }).then((u) => (off = u))
    return () => off?.()
  }, [go])

  useEffect(() => {
    if (!target || target.page !== page) return
    // After the page's first paint.
    const h = window.setTimeout(() => {
      if (reveal(target)) setTarget(null)
    }, 0)
    return () => window.clearTimeout(h)
  }, [target, page])

  const [query, setQuery] = useState('')
  const hits: SettingHit[] = useMemo(() => (query.trim() ? searchSettings(query, t) : []), [query, t])
  const open = (h: SettingHit): void => {
    // A hit on a page above the detail level opens that page anyway, as a deep link does.
    if (!pages.some((p) => p.id === h.page)) setAsked(h.page)
    void go(h.page, { page: h.page, section: h.section, label: h.label }).then((ok) => ok && setQuery(''))
  }

  const current = pages.find((p) => p.id === page) ?? pages[0]
  // The page shown, which is the page the list marks and keeps the tab stop
  // on: a level change that hid the chosen page falls back to the first one,
  // and that one must then be the list's stop (GUI-090).
  const at = current.id
  // And the keyboard goes to that stop: in the real app (W2) focus was left
  // on the body when the chosen page's control went away, and Tab carried on
  // from where that control had been, into the page shown, never reaching
  // the list.
  const chosenShown = pages.some((p) => p.id === page)
  useEffect(() => {
    if (chosenShown) return
    const h = window.setTimeout(() => document.querySelector<HTMLElement>('.page-tab.active')?.focus(), 0)
    return () => window.clearTimeout(h)
  }, [chosenShown])
  // Groups in their order, each once, only those with a page at this level.
  const groups = pages.map((p) => p.group).filter((g, i, all) => all.indexOf(g) === i)
  const hidden = OPTIONS_PAGES.length - pages.length

  const footer = (
    <>
      <span className="muted small">{t('options.saveRule')}</span>
      <span className="spacer" />
      <button className="btn btn-primary" onClick={() => void requestClose()}>{t('common.close')}</button>
    </>
  )

  // Settings that could not be read are never shown as defaults: a Save
  // would write those over the real ones (GUI-075).
  if (!view.ready) {
    return (
      <Frame kind="options" className="options" buttons={footer}>
        <div className="options-unread" role="alert">
          <p>{t('options.unreadable')}</p>
          {view.error && <p className="small muted" dir="auto">{view.error}</p>}
          <div className="section-actions start">
            <button className="btn btn-primary" onClick={() => void store?.resync()}>{t('common.retry')}</button>
          </div>
        </div>
      </Frame>
    )
  }

  return (
    <Frame kind="options" className="options" buttons={footer}>
      <DraftContext.Provider value={registry}>
        <div className="split">
          <nav className="pages" aria-label={t('window.options')}>
            <div className="search options-search">
              <Search size={ICON.inline} aria-hidden="true" />
              <input
                type="search"
                value={query}
                placeholder={t('options.search')}
                aria-label={t('options.search')}
                aria-describedby="options-search-help"
                title={t('options.searchHelp')}
                aria-controls={query ? 'options-results' : undefined}
                onChange={(e) => setQuery(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === 'Escape' && query) {
                    // Clears the search; a second Escape closes the window.
                    e.preventDefault()
                    e.stopPropagation()
                    setQuery('')
                  } else if (e.key === 'Enter' && hits[0]) {
                    e.preventDefault()
                    e.stopPropagation()
                    open(hits[0])
                  } else if (e.key === 'ArrowDown' && hits.length) {
                    e.preventDefault()
                    document.querySelector<HTMLElement>('#options-results .search-result')?.focus()
                  }
                }}
              />
              {/* Its one line of help (GUI-087): said with the field and shown on
                  hover; the narrow page list has no room for a visible line. */}
              <span id="options-search-help" className="sr-only">
                {t('options.searchHelp')}
              </span>
            </div>
            {query.trim() ? (
              <div id="options-results" className="search-results" role="list" aria-label={t('options.searchResults')}>
                <p className="sr-only" role="status">{t('options.searchCount', { count: hits.length })}</p>
                {hits.length === 0 && <p className="muted small search-none">{t('options.searchNone')}</p>}
                {hits.map((h, i) => (
                  <div role="listitem" key={`${h.page}:${h.section}:${h.label ?? ''}`}>
                    <button
                      className="page-tab search-result"
                      onClick={() => open(h)}
                      onKeyDown={(e) => {
                        const list = Array.from(document.querySelectorAll<HTMLElement>('#options-results .search-result'))
                        if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
                          e.preventDefault()
                          const j = i + (e.key === 'ArrowDown' ? 1 : -1)
                          if (j < 0) document.querySelector<HTMLElement>('.options-search input')?.focus()
                          else list[Math.min(j, list.length - 1)]?.focus()
                        }
                      }}
                    >
                      <span>{h.label ?? h.section}</span>
                      <small className="muted">
                        {t(OPTIONS_PAGES.find((p) => p.id === h.page)?.label ?? 'options.page.general')}
                        {h.label ? ` › ${h.section}` : ''}
                      </small>
                    </button>
                  </div>
                ))}
              </div>
            ) : (
              <>
                {groups.map((g) => (
                  <div key={g} className="page-group" role="group" aria-labelledby={`og-${g}`}>
                    <div className="page-group-title" id={`og-${g}`}>{t(OPTIONS_GROUP_LABEL[g])}</div>
                    {pages
                      .filter((p) => p.group === g)
                      .map((p) => (
                        <button
                          key={p.id}
                          id={`tab-${p.id}`}
                          aria-current={p.id === at ? 'page' : undefined}
                          aria-controls="options-page"
                          tabIndex={p.id === at ? 0 : -1}
                          className={'page-tab' + (p.id === at ? ' active' : '')}
                          onClick={() => void go(p.id)}
                          onKeyDown={(e) => {
                            const i = pages.findIndex((x) => x.id === at)
                            const j = nextIndex(e.key, i, pages.length, 'vertical')
                            if (j === null) return
                            e.preventDefault()
                            void go(pages[j].id).then((ok) => ok && window.setTimeout(() => (document.querySelector('.page-tab.active') as HTMLElement | null)?.focus(), 0))
                          }}
                        >
                          {t(p.label)}
                        </button>
                      ))}
                  </div>
                ))}
                {/* Pages above the chosen level are not gone; say where they are (GUI-086). */}
                {hidden > 0 && (
                  <p className="pages-more muted small">
                    {t('options.moreAtLevel', { count: hidden })}{' '}
                    <button className="link-button small" onClick={() => void go('general', { page: 'general', section: t('options.general.detail'), label: null })}>
                      {t('options.general.detail')}
                    </button>
                  </p>
                )}
              </>
            )}
          </nav>
          <div className="page" id="options-page" role="region" aria-label={t(current.label)} key={current.id}>
            {current.render()}
          </div>
        </div>
      </DraftContext.Provider>
    </Frame>
  )
}
