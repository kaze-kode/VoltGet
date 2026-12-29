# Accessibility and the keyboard

VoltGet is a Windows program drawn by a web view, and it has to behave like a
Windows program:

* for someone who never touches the mouse;
* for a screen reader;
* under a High Contrast theme;
* in Arabic or Persian;
* at any display scale.

This is what it does, and where.

## Keyboard

| Where | Keys |
|---|---|
| **Menu bar** | Alt alone or F10 focuses it. **Alt+letter** opens a menu: its access key is underlined. Left/Right move between menus, following the reading direction. Down, Enter or Space opens one. Escape returns the keyboard to where it was before Alt. |
| **Access keys** | Each menu takes the first letter of its own name that no menu before it took, so the keys follow the language: Alt+D is *Datei* in German. A name with no Latin letter (Japanese, Arabic, Persian, Chinese, Thai, Greek, Cyrillic) takes the English letter, shown after it as Windows does: ファイル (F). A key matches by what it types or by the physical key, so Alt+F works on an Arabic keyboard too. (`ui/mnemonics.ts`) |
| **Menus** | Up/Down, Home/End. Right opens a submenu, and Left closes it (mirrored in RTL). Typing a letter moves to the next item that starts with it. Escape closes one level. Focus goes back to whatever opened the menu, such as the toolbar's Add arrow or the speed in the status bar. A row's menu goes back to the list. |
| **Toolbar** | One tab stop, at the button last used. Left/Right, Home and End move along it. A button that cannot act now is `aria-disabled`, not `disabled`, so the arrows reach it and a screen reader says it is there. (`ui/roving.ts`) |
| **Tab lists** | Properties and Options: one tab stop. The arrows, Home and End choose a tab (horizontal in Properties, following the reading direction; vertical in Options). Each tab names the panel it controls, and the panel is named by its tab. |
| **The list** | Up/Down, Home/End and PageUp/PageDown, with Shift to extend and Ctrl to move without selecting. Ctrl+A selects all, and the Menu key or Shift+F10 opens the row menu. **Left/Right move from cell to cell** in the focused row (mirrored right to left); Up/Down keep the column; Left past the first cell goes back to the whole row. The screen reader follows the cell (`aria-activedescendant` names it; cells carry `aria-colindex`). |
| **Column headers** | **One tab stop** (Tab from the list, Shift+Tab back), at the column last used. Left/Right and Home/End move between columns (mirrored right to left). Enter or Space sorts. **Ctrl+Left/Right narrows or widens** the column by 16 px, the arrow towards its grip widening it (so Ctrl+Left widens right to left). **Ctrl+Shift+Left/Right moves** the column one place (the name stays first, as it does for a drag). **Ctrl+plus** fits it to its contents. Down goes to the list. Shift+F10 or the Menu key opens the column menu. |
| **Column grips** | Each grip is a focusable **splitter** (`role="separator"` with `aria-valuenow`, `aria-valuemin`, `aria-valuemax` in pixels), reached by a screen reader or a click; not a tab stop. Left/Right resize by 4 px (16 with Ctrl), Home and End go to the narrowest and widest the column allows, Enter fits it to its contents. |
| **Dialogs** | Focus is trapped inside and starts on the choice that changes nothing, so Enter is never the destructive answer. Escape cancels. When a dialog closes, focus returns to what opened it. |

The column keys are in Keyboard Shortcuts (F1). Tests:
`test/tableKeyboard.test.tsx` (the header as one tab stop and its arrows,
mirrored right to left; header keys never moving the list; Ctrl+arrow resize
and its direction right to left; Ctrl+Shift+arrow reorder keeping focus and
the name first; Ctrl+plus, Down, Shift+F10; the grips' values and splitter
keys; cell navigation keeping the column across rows).

## Screen readers

* **Confirmations** are `alertdialog`s named by their question
  (`aria-labelledby`) and described by what it means (`aria-describedby`).
* **Progress bars** are `progressbar`s with a name ("Progress", "Preparing
  remotely", "Extracting") and a value whenever the size is known.
* **Toasts** are one polite live region; each toast is not a second one, so
  nothing is announced twice.
* **The status bar** is a named region, not a live one. Speeds changing every
  second are not worth an interruption.
* **Decorative icons and chevrons** are `aria-hidden`. Icon-only buttons have
  a label.
* **The menu bar's titles** carry their plain names (`aria-label`) and their
  access key (`aria-keyshortcuts`). The underline is for the eye.

## High Contrast

Windows' contrast themes replace colours with the user's system colours and
drop backgrounds and shadows. Several things said what they meant only
through those: progress fills, the selected row, the chosen filter, page and
tab, the focused cell, a focused column grip, and the focus ring. Under `forced-colors: active` each of them uses
`Highlight` / `HighlightText` / `CanvasText` instead, so it survives any
contrast theme (`desktop.css`, end of file).

## Right to left

`lang` and `dir` come from the language. The stylesheet uses logical
properties only. Horizontal arrow keys, submenu direction and chevrons
(`flip-rtl`) are mirrored. The toast and notice corner stays bottom-right, as
Windows' own does.

## Display scale

Window sizes are logical pixels, fitted in logical pixels, and cascaded by the
monitor's scale. The notice window's distance from the corner is logical too
(16 px at 100 %, 32 at 200 %). Icons are vector, except the tray and window
icons, which Windows scales from the ICO.

## The web view is not a browser

VoltGet's windows answer none of a browser tab's keys and gestures
(`app/browserGuard.ts`, installed in every window before it renders):

* reload (F5, Ctrl+R), print (Ctrl+P), view source (Ctrl+U), save page
  (Ctrl+S);
* find (F3, Ctrl+G), caret browsing (F7), full screen (F11);
* history (Alt+Left/Right, the mouse's back and forward buttons);
* zoom (Ctrl+plus/minus/0, Ctrl+wheel);
* new window or tab (Ctrl+N/T);
* the web view's own right-click menu, except in a text field, where Cut,
  Copy and Paste stay.

Only the browser's default is prevented. The key still reaches VoltGet's own
handlers, so F5 is still Refresh in the main window. A development build
keeps F12 and Ctrl+Shift+I, and a release build has no developer tools at all.

## Known gaps

* **A saved window size is physical pixels.** Moved to a monitor with another
  scale between runs, it opens at the old monitor's pixel size, clamped to
  the new work area.
* **The web view's accelerator keys are not turned off at the WebView2
  level** (`AreBrowserAcceleratorKeysEnabled`). The page-level guard covers
  them while a VoltGet window has focus.
