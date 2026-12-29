// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Tags for the selected downloads (Stage B `organize`). Every tag in use is
 * listed: ticked when every selected download has it, mixed when some do.
 * New tags are typed, several at once separated by commas. Saving sends only
 * what changed, so a mixed tag nobody touched stays as it is on each.
 */

import { useMemo, useRef, useState } from 'react'
import { useT } from '../i18n'
import { hasTag } from '../model/downloads'
import type { DownloadItem } from '../tauri/store'
import { useFocusTrap } from '../ui/focusTrap'

type Mark = 'all' | 'some' | 'none'

export function TagsDialog({ items, known, onSave, onClose }: { items: readonly DownloadItem[]; known: string[]; onSave: (add: string[], remove: string[]) => void; onClose: () => void }): JSX.Element {
  const t = useT()
  const box = useRef<HTMLDivElement>(null)
  const input = useRef<HTMLInputElement>(null)
  useFocusTrap(box, input)
  const initial = useMemo(() => {
    const m = new Map<string, Mark>()
    for (const tag of known) {
      const n = items.filter((d) => hasTag(d, tag)).length
      m.set(tag, n === 0 ? 'none' : n === items.length ? 'all' : 'some')
    }
    return m
  }, [items, known])
  const [marks, setMarks] = useState(initial)
  const [typed, setTyped] = useState('')
  const save = (): void => {
    const add = [...marks].filter(([tag, m]) => m === 'all' && initial.get(tag) !== 'all').map(([tag]) => tag)
    const remove = [...marks].filter(([tag, m]) => m === 'none' && initial.get(tag) !== 'none').map(([tag]) => tag)
    for (const t of typed.split(',').map((s) => s.trim()).filter(Boolean)) add.push(t)
    onSave(add, remove)
  }
  return (
    <div className="backdrop" onMouseDown={onClose}>
      <div
        ref={box}
        className="dialog tags-dialog"
        role="dialog"
        aria-modal="true"
        aria-labelledby="tags-title"
        onMouseDown={(e) => e.stopPropagation()}
        onKeyDown={(e) => e.key === 'Escape' && onClose()}
      >
        <h2 className="dialog-title" id="tags-title">{t('tags.title', { count: items.length })}</h2>
        {known.length > 0 ? (
          <ul className="tag-list" aria-label={t('nav.tags')}>
            {known.map((tag) => {
              const m = marks.get(tag) ?? 'none'
              return (
                <li key={tag}>
                  <label className="check">
                    <input
                      type="checkbox"
                      checked={m === 'all'}
                      ref={(el) => {
                        if (el) el.indeterminate = m === 'some'
                      }}
                      onChange={() => setMarks(new Map(marks).set(tag, m === 'all' ? 'none' : 'all'))}
                    />
                    <span>{tag}</span>
                  </label>
                </li>
              )
            })}
          </ul>
        ) : (
          <p className="muted">{t('tags.noneYet')}</p>
        )}
        <label className="field">
          <span className="field-label">{t('tags.add')}</span>
          <input
            ref={input}
            className="input"
            maxLength={400}
            placeholder={t('tags.addPlaceholder')}
            value={typed}
            onChange={(e) => setTyped(e.target.value)}
            onKeyDown={(e) => e.key === 'Enter' && save()}
          />
        </label>
        <div className="dialog-buttons">
          <button className="btn" onClick={onClose}>{t('common.cancel')}</button>
          <button className="btn btn-primary" onClick={save}>{t('common.save')}</button>
        </div>
      </div>
    </div>
  )
}
