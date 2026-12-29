// SPDX-License-Identifier: AGPL-3.0-only
/**
 * How much a bar must give up to fit: 0 (nothing) up to `max`, found by
 * measuring rather than by fixed widths, so a longer language gives up more
 * at the same window size and a wide window gives up nothing. The bar reads
 * its level from `data-drop` and hides items in its own priority order.
 *
 * After each render, before paint, one more level while it overflows; a
 * wider bar starts again from 0. No flicker: every step happens in layout
 * effects, before the frame is drawn.
 *
 * It measures again when something other than a render changes the fit
 * (GUI-020, GUI-021): a narrower window, which no render follows, steps down
 * from the resize itself; and the web font arriving after the first paint
 * (text measured in the fallback font is a different width) starts again
 * from 0.
 */

import { useEffect, useLayoutEffect, useRef, useState, type RefObject } from 'react'

/** A number that changes whenever the document's web fonts finish loading. */
export function useFontsVersion(): number {
  const [v, setV] = useState(0)
  useEffect(() => {
    const fonts = typeof document !== 'undefined' ? document.fonts : undefined
    if (!fonts) return
    let live = true
    const bump = (): void => {
      if (live) setV((n) => n + 1)
    }
    // Already loaded by now (the usual case after boot): nothing to redo.
    if (fonts.status !== 'loaded') void fonts.ready.then(bump)
    fonts.addEventListener?.('loadingdone', bump)
    return () => {
      live = false
      fonts.removeEventListener?.('loadingdone', bump)
    }
  }, [])
  return v
}

export function useOverflowLevel(ref: RefObject<HTMLElement>, max: number, key: string): number {
  const fonts = useFontsVersion()
  // The level belongs to what it was measured for: new content (the key) or
  // the web font arriving starts again from 0 — decided while rendering, so
  // the first step down is never undone by a reset in the same commit. (A
  // reset effect after the step one set the level back to 0 on mount, and
  // the bar overflowed until a resize measured it again.)
  const stamp = `${key}|${fonts}`
  const [state, setState] = useState({ stamp, level: 0 })
  let level = state.level
  if (state.stamp !== stamp) {
    level = 0
    setState({ stamp, level: 0 })
  }
  const width = useRef(0)
  useLayoutEffect(() => {
    const el = ref.current
    if (!el || el.clientWidth === 0) return
    if (el.scrollWidth > el.clientWidth + 1 && level < max) setState((s) => ({ stamp: s.stamp, level: Math.min(max, s.level + 1) }))
  })
  useLayoutEffect(() => {
    const el = ref.current
    if (!el || typeof ResizeObserver === 'undefined') return
    const ro = new ResizeObserver(() => {
      if (el.clientWidth > width.current + 1) setState((s) => ({ stamp: s.stamp, level: 0 }))
      // Narrower and now overflowing: step down here, since no render follows
      // a resize; the layout effect above carries on from the next render.
      else if (el.scrollWidth > el.clientWidth + 1) setState((s) => ({ stamp: s.stamp, level: Math.min(max, s.level + 1) }))
      width.current = el.clientWidth
    })
    ro.observe(el)
    return () => ro.disconnect()
  }, [ref, max])
  return level
}
