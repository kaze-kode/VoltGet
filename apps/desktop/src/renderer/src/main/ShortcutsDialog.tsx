// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Keyboard Shortcuts (Ctrl+/; F1 is Help): every command in the registry that has a
 * shortcut, under its own label, plus the keys that move around the window
 * rather than run a command. A new shortcut appears here by being declared
 * in `model/commands.ts`.
 */

import { useRef } from 'react'
import { useT, type MessageKey } from '../i18n'
import { ALL_COMMANDS, shortcutText } from '../model/commands'
import { useFocusTrap } from '../ui/focusTrap'

/** Navigation, not commands. */
const NAVIGATION: [string, MessageKey][] = [
  ['Enter', 'shortcuts.primary'],
  ['Shift+F10', 'shortcuts.contextMenu'],
  ['F10 / Alt', 'shortcuts.menu'],
  ['\u2190 / \u2192', 'shortcuts.cells'],
  ['Ctrl+\u2190 / \u2192', 'shortcuts.resizeColumn'],
  ['Ctrl+Shift+\u2190 / \u2192', 'shortcuts.moveColumn'],
  ['Ctrl++', 'shortcuts.autoSizeColumn'],
  ['Ctrl+Click', 'shortcuts.ctrlClick'],
  ['Shift+Click', 'shortcuts.shiftClick'],
  ['Ctrl+Space', 'shortcuts.toggleSelect'],
  ['Ctrl+V', 'shortcuts.pasteLinks']
]

export const shortcutRows = (t: (k: MessageKey) => string): [string, MessageKey][] => [
  ...ALL_COMMANDS.filter((c) => c.shortcut).map((c): [string, MessageKey] => [shortcutText(c.shortcut!, t), c.label]),
  ...NAVIGATION.map(([k, label]): [string, MessageKey] => [
    k === 'Enter' ? t('key.enter') : k.replace('Shift', t('key.shift')).replace('Ctrl', t('key.ctrl')),
    label
  ])
]

export function ShortcutsDialog({ onClose }: { onClose: () => void }): JSX.Element {
  const t = useT()
  const box = useRef<HTMLDivElement>(null)
  const ok = useRef<HTMLButtonElement>(null)
  useFocusTrap(box, ok)
  return (
    <div className="backdrop" onMouseDown={onClose}>
      <div ref={box} className="dialog" role="dialog" aria-modal="true" aria-labelledby="sc-title" onMouseDown={(e) => e.stopPropagation()} onKeyDown={(e) => (e.key === 'Escape' || e.key === 'Enter') && onClose()}>
        <h2 className="dialog-title" id="sc-title">{t('shortcuts.title')}</h2>
        <table className="kv-table">
          <tbody>
            {shortcutRows(t).map(([k, label]) => (
              <tr key={k}>
                <th scope="row"><kbd dir="ltr">{k}</kbd></th>
                <td>{t(label)}</td>
              </tr>
            ))}
          </tbody>
        </table>
        <div className="dialog-buttons">
          <button ref={ok} className="btn btn-primary" onClick={onClose}>{t('common.close')}</button>
        </div>
      </div>
    </div>
  )
}
