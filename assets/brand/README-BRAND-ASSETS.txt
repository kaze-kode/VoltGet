VoltGet Brand Assets — Final Production Pack

Official brand:
- Product: VoltGet
- Accent: #FFD60A
- Dark: #111214
- Primary text: #F7F8FA
- Font: Inter
- Tagline: Full speed. Zero friction.

Canonical source (approved logo, 2026-09-24):
- voltget-app-icon.svg is the master. It reproduces the approved artwork: the
  same symbol, #FFD60A on the #111214 field, spanning 95.05% of the field's
  width, 2.79% from its left and 14.16% from its top. The field's corners are
  rounded (13.8%, the most that keeps the edge no closer to the symbol than
  the approved square is) and the canvas outside it is transparent.
- Every raster is rendered from it, never resized from another raster:
    npm run icons          (from apps/desktop) render, then place
    npm run check-icons    fails if a committed export has drifted
  scripts/render-icons.js hints the symbol's horizontal edges to whole pixels
  at 48px and below, and rounds the transparent margin to whole pixels.

Usage:
- voltget-app-icon.svg: the app icon; also the About and extension-popup mark
- voltget-symbol.svg: transparent yellow symbol, only on a dark surface
- voltget-symbol-white.svg: transparent white symbol for monochrome use
- voltget-logo-horizontal.svg: horizontal lockup
- voltget.ico: Windows executable/installer icon (16, 20, 24, 32, 40, 48, 64,
  128, 256), copied to apps/desktop/src-tauri/icons/icon.ico
- icon-*.png: the same renders; 16-64 also serve the tray and title bars at
  each scaling, 16/32/48/128 the browser extension

Do not redraw, recolor, distort, or reinterpret the VoltGet symbol.
