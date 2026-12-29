// SPDX-License-Identifier: AGPL-3.0-only
import { Link2, Magnet } from 'lucide-react'
import { useT } from '../i18n'

/**
 * An empty library: where things can be dropped, and the two ways to add one
 * without dragging. A sentence and two small buttons, not a landing page.
 */
export function EmptyState({ onAdd, onTorrent }: { onAdd: () => void; onTorrent: () => void }): JSX.Element {
  const t = useT()
  return (
    <div className="empty">
      <h2>{t('empty.dropTitle')}</h2>
      <p className="muted">{t('empty.dropBody')}</p>
      <div className="empty-actions">
        <button className="btn btn-sm" onClick={onAdd}>
          <Link2 size={16} aria-hidden="true" />
          {t('empty.addUrl')}
        </button>
        <button className="btn btn-sm" onClick={onTorrent}>
          <Magnet size={16} aria-hidden="true" />
          {t('empty.openTorrent')}
        </button>
      </div>
    </div>
  )
}

/**
 * Over the table while something from outside VoltGet is dragged over the
 * window; nothing at all otherwise. It never takes the pointer, so the drop
 * lands where the window's handler hears it, and it is a live region, so a
 * screen reader says what dropping will do.
 */
export function DropOverlay({ on }: { on: boolean }): JSX.Element {
  const t = useT()
  return (
    <div className={'drop-overlay' + (on ? ' on' : '')} role="status" aria-live="polite">
      {on && (
        <div className="drop-card">
          <strong>{t('drop.title')}</strong>
          <span className="muted">{t('drop.body')}</span>
        </div>
      )}
    </div>
  )
}
