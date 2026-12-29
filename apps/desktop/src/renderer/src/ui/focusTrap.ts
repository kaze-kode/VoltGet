// SPDX-License-Identifier: AGPL-3.0-only
import { useEffect, type RefObject } from 'react'

const FOCUSABLE = 'button:not([disabled]), [href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])'

/**
 * Keep keyboard focus inside a modal while it is open, and give it back to
 * whatever had it before when the modal closes. `initial` receives focus first;
 * for a question with a risky answer that is the safe button.
 */
export function useFocusTrap(container: RefObject<HTMLElement>, initial?: RefObject<HTMLElement>): void {
  useEffect(() => {
    const previous = document.activeElement as HTMLElement | null
    const root = container.current
    ;(initial?.current ?? root?.querySelector<HTMLElement>(FOCUSABLE))?.focus()
    const onKey = (e: KeyboardEvent): void => {
      if (e.key !== 'Tab' || !root) return
      const items = [...root.querySelectorAll<HTMLElement>(FOCUSABLE)].filter((el) => el.offsetParent !== null)
      if (items.length === 0) {
        e.preventDefault()
        return
      }
      const first = items[0]
      const last = items[items.length - 1]
      const inside = root.contains(document.activeElement)
      if (e.shiftKey && (document.activeElement === first || !inside)) {
        e.preventDefault()
        last.focus()
      } else if (!e.shiftKey && (document.activeElement === last || !inside)) {
        e.preventDefault()
        first.focus()
      }
    }
    document.addEventListener('keydown', onKey, true)
    return () => {
      document.removeEventListener('keydown', onKey, true)
      if (previous && document.contains(previous)) previous.focus()
    }
    // Runs once per opened modal; the refs are stable for its lifetime.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [])
}
