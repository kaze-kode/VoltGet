// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The Progress window's own title bar: one header instead of a system
 * caption with a second header under it.
 *
 *   [V]  file name                                       —   □   ×
 *        ☁ source                                      ● Downloading
 *
 * It is a real title bar, not a picture of one: the whole header drags the
 * window (Tauri's `data-tauri-drag-region="deep"`: anything in it that is
 * not a control), double-clicking it maximizes or restores, and the three
 * buttons minimize, maximize / restore and close, each a focusable button
 * with its name. The shell gives the window its shadow, resize borders and
 * rounded corners (`windows.rs::own_frame`); the window's title stays set
 * for the taskbar and Alt+Tab (`Frame`).
 */

import { useEffect, useRef, useState, type ReactNode, type Ref, type RefObject } from 'react'
import { useI18n } from '../i18n'
import { requestClose } from '../ui/closeGuard'
import { isThisWindowMaximized, minimizeThisWindow, onCaptionMax, onThisWindowFocus, onThisWindowResized, placeCaptionMax, toggleMaximizeThisWindow, type CaptionState } from '../tauri/native'

/** Whether this window is maximized now, following it as it changes. */
export function useMaximized(): boolean {
  const [max, setMax] = useState(false)
  useEffect(() => {
    let live = true
    let off: (() => void) | undefined
    const check = (): void =>
      void isThisWindowMaximized()
        .then((m) => live && setMax(m))
        .catch(() => undefined)
    check()
    void onThisWindowResized(check)
      .then((u) => (live ? (off = u) : u()))
      .catch(() => undefined)
    return () => {
      live = false
      off?.()
    }
  }, [])
  return max
}

/** Whether this window is the active one, as a native title bar shows it. */
export function useWindowActive(): boolean {
  const [active, setActive] = useState(true)
  useEffect(() => {
    let live = true
    let off: (() => void) | undefined
    void onThisWindowFocus((on) => live && setActive(on))
      .then((u) => (live ? (off = u) : u()))
      .catch(() => undefined)
    return () => {
      live = false
      off?.()
    }
  }, [])
  return active
}

/**
 * Windows 11's caption glyphs, drawn at their size (10 px in a 46 × 32
 * button) rather than borrowed from the icon set: these are the system's
 * controls, and look like them.
 */
const GLYPH = {
  minimize: <path d="M0.5 5.5h10" />,
  maximize: <rect x="0.5" y="0.5" width="10" height="10" rx="1.5" />,
  restore: (
    <>
      <rect x="0.5" y="2.5" width="8" height="8" rx="1.5" />
      <path d="M2.5 2.5V2a1.5 1.5 0 0 1 1.5-1.5h5A1.5 1.5 0 0 1 10.5 2v5A1.5 1.5 0 0 1 9 8.5h-.5" />
    </>
  ),
  close: <path d="M0.5 0.5l10 10M10.5 0.5l-10 10" />
}

function Caption({ kind, label, onClick, buttonRef, state }: { kind: keyof typeof GLYPH; label: string; onClick: () => void; buttonRef?: Ref<HTMLButtonElement>; state?: CaptionState }): JSX.Element {
  const cls = `pw-caption is-${kind}` + (state?.hover ? ' is-hot' : '') + (state?.pressed ? ' is-down' : '')
  return (
    <button ref={buttonRef} type="button" className={cls} aria-label={label} title={label} onClick={onClick}>
      <svg width="11" height="11" viewBox="0 0 11 11" aria-hidden="true">
        {GLYPH[kind]}
      </svg>
    </button>
  )
}

/**
 * Where the maximize button is, for the shell's Snap Layouts hit window
 * (`caption.rs`): told again whenever it moves or the window changes size or
 * scale, and taken away when the button goes. Over that button the pointer is
 * the shell's (Windows shows Snap Layouts there), so the button shows the
 * hover and pressed states the shell reports.
 */
function useSnapLayouts(on: boolean): { ref: RefObject<HTMLButtonElement>; state: CaptionState } {
  const ref = useRef<HTMLButtonElement>(null)
  const [state, setState] = useState<CaptionState>({ hover: false, pressed: false })
  useEffect(() => {
    const el = ref.current
    if (!on || !el) return
    let live = true
    const offs: (() => void)[] = []
    let frame = 0
    const report = (): void => {
      cancelAnimationFrame(frame)
      frame = requestAnimationFrame(() => {
        const r = el.getBoundingClientRect()
        void placeCaptionMax(r.width > 0 && r.height > 0 ? { x: r.left, y: r.top, width: r.width, height: r.height } : null).catch(() => undefined)
      })
    }
    report()
    // Every WebView2 has it; a test document may not.
    const ro = typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(report)
    ro?.observe(el)
    ro?.observe(document.documentElement)
    // A move without a resize: right to left (Arabic, Persian) puts the button
    // at the other end; a language or theme can change the bar's layout.
    const mo = typeof MutationObserver === 'undefined' ? null : new MutationObserver(report)
    mo?.observe(document.documentElement, { attributes: true, attributeFilter: ['dir', 'lang', 'data-theme', 'data-density'] })
    window.addEventListener('resize', report)
    const keep = (u: () => void): void => void (live ? offs.push(u) : u())
    void onThisWindowResized(report).then(keep).catch(() => undefined)
    void onCaptionMax((s) => live && setState(s)).then(keep).catch(() => undefined)
    return () => {
      live = false
      cancelAnimationFrame(frame)
      ro?.disconnect()
      mo?.disconnect()
      window.removeEventListener('resize', report)
      offs.forEach((u) => u())
      void placeCaptionMax(null).catch(() => undefined)
    }
  }, [on])
  return { ref, state }
}

/**
 * Minimize, maximize or restore, and close: the window's, working. `snap`:
 * the maximize button offers Windows 11's Snap Layouts (the main window).
 */
export function WindowControls({ maximizable = true, snap = false }: { maximizable?: boolean; snap?: boolean }): JSX.Element {
  const { t } = useI18n()
  const max = useMaximized()
  const layouts = useSnapLayouts(snap && maximizable)
  return (
    <div className="pw-captions" role="group">
      <Caption kind="minimize" label={t('chrome.minimize')} onClick={() => void minimizeThisWindow().catch(() => undefined)} />
      {maximizable && <Caption kind={max ? 'restore' : 'maximize'} label={t(max ? 'chrome.restore' : 'chrome.maximize')} buttonRef={layouts.ref} state={snap ? layouts.state : undefined} onClick={() => void toggleMaximizeThisWindow().catch(() => undefined)} />}
      <Caption kind="close" label={t('common.close')} onClick={() => void requestClose().catch(() => undefined)} />
    </div>
  )
}

/**
 * The Volt V, drawn here rather than as an image so it can carry the
 * design's light: a brighter upper edge falling to deeper yellow, and a
 * soft glow behind it only when asked (the hero's, while bytes arrive).
 * The shape is the brand symbol's (`assets/brand/voltget-symbol.svg`).
 *
 * With `fill` (the hero's), the V is the download's progress: the whole
 * silhouette always drawn, and Volt yellow rising from its foot until the
 * lit part is `fill` of the V's *area* — the Core's committed fraction
 * (`model/progress.ts`), the same number as the percentage beside it. The V
 * is narrow at its foot, so a level at 42 % of its height would light only a
 * quarter of it; the level is the height whose lit area is the fraction
 * (`vLevel`). Whole, it is the mark as it always was. Without `fill` (the
 * title bars), always whole.
 */
const V_PATH = 'M0 0L268 445L227 445L349 574L469 445L438 445L637 176L545 176L697 0L508 0L375 267L461 267L342 445L339 320L187 0Z'
export const V_HEIGHT = 574

/** The brand symbol's outline, the points of `V_PATH`. */
const V_POINTS: readonly [number, number][] = [[0, 0], [268, 445], [227, 445], [349, 574], [469, 445], [438, 445], [637, 176], [545, 176], [697, 0], [508, 0], [375, 267], [461, 267], [342, 445], [339, 320], [187, 0]]

const polygonArea = (p: readonly [number, number][]): number => {
  let a = 0
  for (let i = 0; i < p.length; i++) {
    const [x1, y1] = p[i]
    const [x2, y2] = p[(i + 1) % p.length]
    a += x1 * y2 - x2 * y1
  }
  return Math.abs(a) / 2
}

/** The part of the V at or below `level` (SVG y grows downwards): an exact clip of the outline. */
function below(level: number): [number, number][] {
  const out: [number, number][] = []
  for (let i = 0; i < V_POINTS.length; i++) {
    const a = V_POINTS[i]
    const b = V_POINTS[(i + 1) % V_POINTS.length]
    const ain = a[1] >= level
    const bin = b[1] >= level
    if (ain) out.push([a[0], a[1]])
    if (ain !== bin) {
      const t = (level - a[1]) / (b[1] - a[1])
      out.push([a[0] + t * (b[0] - a[0]), level])
    }
  }
  return out
}

const V_AREA = polygonArea(V_POINTS)

/** The share of the V's area lit when the yellow reaches `level`. */
export const vLitArea = (level: number): number => polygonArea(below(level)) / V_AREA

/**
 * The level (y in the V's own units, 0 at its top) at which the lit part is
 * `fraction` of the V's area. Lit area only grows as the level rises, so a
 * bisection finds it; 40 halvings put it well under a hundredth of a unit.
 */
export function vLevel(fraction: number): number {
  if (fraction <= 0) return V_HEIGHT
  if (fraction >= 1) return 0
  let lo = 0
  let hi = V_HEIGHT
  for (let i = 0; i < 40; i++) {
    const mid = (lo + hi) / 2
    if (vLitArea(mid) > fraction) lo = mid
    else hi = mid
  }
  return (lo + hi) / 2
}

export function VoltMark({ className, id, fill }: { className?: string; id: string; fill?: number | null }): JSX.Element {
  const gradient = (
    <linearGradient id={`${id}-fill`} x1="0" y1="0" x2="0.35" y2="1">
      <stop offset="0" stopColor="var(--pw-mark-hi)" />
      <stop offset="0.55" stopColor="var(--pw-mark)" />
      <stop offset="1" stopColor="var(--pw-mark-lo)" />
    </linearGradient>
  )
  if (fill === undefined) {
    return (
      <svg className={className} viewBox="0 0 697 574" aria-hidden="true">
        <defs>{gradient}</defs>
        <path d={V_PATH} fill={`url(#${id}-fill)`} stroke="var(--pw-mark-edge)" strokeWidth="6" strokeLinejoin="round" />
      </svg>
    )
  }
  const f = fill === null || !Number.isFinite(fill) ? 0 : Math.max(0, Math.min(1, fill))
  const level = vLevel(f)
  return (
    <svg className={className} viewBox="0 0 697 574" aria-hidden="true" data-fill={f}>
      <defs>
        {gradient}
        {/* From the foot up: the stroke's half-width past each edge is included. */}
        <clipPath id={`${id}-level`}>
          <rect className="v-level" x="-8" y={level} width="713" height={V_HEIGHT - level + 8} />
        </clipPath>
      </defs>
      <path className="v-silhouette" d={V_PATH} fill="var(--pw-mark-empty)" />
      {f > 0 && <path className="v-progress" d={V_PATH} fill={`url(#${id}-fill)`} clipPath={`url(#${id}-level)`} />}
      <path d={V_PATH} fill="none" stroke="var(--pw-mark-edge)" strokeWidth="6" strokeLinejoin="round" />
    </svg>
  )
}

/**
 * The header: the mark, the file and its source on the start side; the
 * window's controls and the download's state on the end side.
 */
export function ProgressHeader({ name, origin, status }: { name: string; origin: ReactNode; status: ReactNode }): JSX.Element {
  return (
    <header className="pw-chrome" data-tauri-drag-region="deep">
      <VoltMark className="pw-logo" id="pw-logo" />
      <div className="pw-titles">
        <bdi className="pw-name" title={name}>
          {name}
        </bdi>
        <span className="pw-origin">{origin}</span>
      </div>
      <div className="pw-chrome-end">
        <WindowControls />
        {status}
      </div>
    </header>
  )
}

/** The completion view's slimmer bar: the mark, what happened, minimize and close. */
export function CompactHeader({ children }: { children: ReactNode }): JSX.Element {
  return (
    <header className="pw-chrome is-compact" data-tauri-drag-region="deep">
      <VoltMark className="pw-logo" id="pw-logo-c" />
      <div className="pw-titles">{children}</div>
      <div className="pw-chrome-end">
        <WindowControls maximizable={false} />
      </div>
    </header>
  )
}
