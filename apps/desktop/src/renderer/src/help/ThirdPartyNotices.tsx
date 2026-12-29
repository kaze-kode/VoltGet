// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Help › Legal › Third-party notices: every open-source component inside
 * VoltGet, its version and license, and the license text it was published
 * with. The list is generated from what ships (scripts/third-party-notices.mjs)
 * and bundled with the app as `legal/third-party-notices.json`; nothing is
 * fetched from anywhere else. A component's text is put on the page only when
 * its entry is opened, so the article stays light.
 */

import { useEffect, useState } from 'react'
import { useI18n } from '../i18n'

export interface NoticeComponent {
  name: string
  version: string
  license: string
  origin: 'rust' | 'npm' | 'native'
  url: string
  authors: string[]
  /** Indexes into `texts`. Empty: the component was published without a license file. */
  texts: number[]
}

export interface Notices {
  format: 1
  components: NoticeComponent[]
  texts: string[]
}

export const NOTICES_URL = '/legal/third-party-notices.json'

export function ThirdPartyNotices(): JSX.Element {
  const { t } = useI18n()
  const [notices, setNotices] = useState<Notices | null | 'failed'>(null)
  const [open, setOpen] = useState<ReadonlySet<number>>(new Set())
  useEffect(() => {
    let gone = false
    void fetch(NOTICES_URL)
      .then((r) => (r.ok ? (r.json() as Promise<Notices>) : Promise.reject(new Error(String(r.status)))))
      .then((n) => !gone && setNotices(n))
      .catch(() => !gone && setNotices('failed'))
    return () => {
      gone = true
    }
  }, [])

  if (notices === null) return <p className="muted">{t('help.legal.loading')}</p>
  if (notices === 'failed') return <p className="warn-text">{t('help.legal.unavailable')}</p>
  return (
    <section className="notices" aria-labelledby="notices-title">
      <h2 id="notices-title" className="section-title">{t('help.legal.components', { count: notices.components.length })}</h2>
      <ul className="notices-list">
        {notices.components.map((c, i) => (
          <li key={`${c.name}@${c.version}`}>
            <details
              onToggle={(e) => {
                const shown = (e.currentTarget as HTMLDetailsElement).open
                setOpen((s) => {
                  const next = new Set(s)
                  if (shown) next.add(i)
                  else next.delete(i)
                  return next
                })
              }}
            >
              <summary>
                <bdi dir="ltr" className="notices-name">{c.name}</bdi> <span className="num muted" dir="ltr">{c.version}</span>
                <span className="notices-license" dir="ltr">{c.license}</span>
              </summary>
              {open.has(i) && (
                <div className="notices-body">
                  <p className="small muted" dir="ltr">{c.url}</p>
                  {c.authors.length > 0 && <p className="small muted" dir="ltr">{c.authors.join(', ')}</p>}
                  {c.texts.length ? (
                    c.texts.map((k) => (
                      <pre key={k} className="notices-text" dir="ltr">
                        {notices.texts[k]}
                      </pre>
                    ))
                  ) : (
                    <p className="small">{t('help.legal.noText')}</p>
                  )}
                </div>
              )}
            </details>
          </li>
        ))}
      </ul>
    </section>
  )
}
