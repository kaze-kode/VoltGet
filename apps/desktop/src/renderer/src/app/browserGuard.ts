// SPDX-License-Identifier: AGPL-3.0-only
/**
 * VoltGet is an application that happens to be drawn by a web view, and the
 * web view still answers the keys and gestures a browser tab does: F5
 * reloads the window and loses whatever was typed in it, Ctrl+P prints it,
 * Ctrl+U shows its source, F7 offers caret browsing, Ctrl+wheel zooms it,
 * Alt+Left navigates it back, and a right-click offers Back, Reload, Print
 * and Inspect. None of that belongs in a desktop application, so every
 * window swallows them here, before anything else sees them.
 *
 * Only the browser's default is prevented. The event still travels, so a key
 * VoltGet gives its own meaning to (F5 is Refresh in the main window, Ctrl+F
 * finds a download) still reaches the handler that owns it.
 *
 * A development build keeps the developer tools keys, which is what they are
 * for. A release build has no developer tools at all (the Tauri feature is
 * off), and the keys do nothing there either way.
 */

/** Whether `e` is a key a browser would act on and VoltGet must not let it. */
export function isBrowserKey(e: Pick<KeyboardEvent, 'key' | 'ctrlKey' | 'metaKey' | 'shiftKey' | 'altKey'>, dev = false): boolean {
  const key = e.key.length === 1 ? e.key.toLowerCase() : e.key
  const ctrl = e.ctrlKey || e.metaKey
  // Developer tools, kept in a development build.
  const devtools = key === 'F12' || (ctrl && e.shiftKey && (key === 'i' || key === 'j' || key === 'c'))
  if (devtools) return !dev
  // Reload, find, caret browsing, full screen, history.
  if (['F5', 'F3', 'F7', 'F11', 'BrowserBack', 'BrowserForward', 'BrowserRefresh', 'BrowserSearch'].includes(key)) return true
  if (e.altKey && !ctrl && (key === 'ArrowLeft' || key === 'ArrowRight' || key === 'Home')) return true
  if (!ctrl || e.altKey) return false
  // Reload, print, view source, save page, open file, find next, history,
  // downloads, new window or tab, and the zoom keys.
  return ['r', 'p', 'u', 's', 'o', 'g', 'h', 'j', 'n', 't', '=', '+', '-', '_', '0'].includes(key)
}

/** Whether a context menu on `target` is one the user may want: text they can edit. */
export function editable(target: EventTarget | null): boolean {
  const el = target as Element | null
  return !!el?.closest?.('input, textarea, [contenteditable="true"], [contenteditable=""]')
}

/** Install the guard on this window. Returns what removes it (tests). */
export function installBrowserGuard(win: Window = window, dev = import.meta.env.DEV): () => void {
  const onKey = (e: KeyboardEvent): void => {
    if (isBrowserKey(e, dev)) e.preventDefault()
  }
  const onWheel = (e: WheelEvent): void => {
    if (e.ctrlKey) e.preventDefault()
  }
  const onMenu = (e: MouseEvent): void => {
    // The web view's own menu (Back, Reload, Print, Inspect) never; the
    // components that offer a menu of their own have already stopped this
    // event, and a text field keeps Cut, Copy and Paste.
    if (!editable(e.target)) e.preventDefault()
  }
  // Mouse back and forward buttons navigate a web view's history.
  const onMouse = (e: MouseEvent): void => {
    if (e.button === 3 || e.button === 4) e.preventDefault()
  }
  win.addEventListener('keydown', onKey, { capture: true })
  win.addEventListener('wheel', onWheel, { capture: true, passive: false })
  win.addEventListener('contextmenu', onMenu)
  win.addEventListener('mouseup', onMouse, { capture: true })
  return () => {
    win.removeEventListener('keydown', onKey, { capture: true })
    win.removeEventListener('wheel', onWheel, { capture: true })
    win.removeEventListener('contextmenu', onMenu)
    win.removeEventListener('mouseup', onMouse, { capture: true })
  }
}

/**
 * Typing Japanese, Chinese or Korean, Enter confirms the characters being
 * composed and Escape abandons them: keys for the input method, not for
 * VoltGet. Seen in the capture phase on the window, before any handler, they
 * go no further while a composition is open (GUI-011), so no window submits
 * a form, runs a primary action or closes on them. Their default is left
 * alone: the input method still gets them.
 */
export function installImeGuard(win: Window = window): () => void {
  const onKey = (e: KeyboardEvent): void => {
    if ((e.key === 'Enter' || e.key === 'Escape') && (e.isComposing || e.keyCode === 229)) e.stopImmediatePropagation()
  }
  win.addEventListener('keydown', onKey, { capture: true })
  return () => win.removeEventListener('keydown', onKey, { capture: true })
}
