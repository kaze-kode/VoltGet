// SPDX-License-Identifier: AGPL-3.0-only
import { resolve } from 'node:path'
import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'

/**
 * Vite config for the VoltGet desktop renderer.
 *
 * There is one shell (Tauri) and one entry (`src/renderer/index.html`), so the
 * config needs no mode flag and no entry renaming: what Vite emits is already
 * the `index.html` Tauri serves from `frontendDist`.
 */
export default defineConfig({
  root: resolve(__dirname, 'src/renderer'),
  plugins: [react()],
  resolve: {
    alias: {
      '@': resolve(__dirname, 'src/renderer/src'),
      // The official brand pack is used where it lives, never copied.
      '@brand': resolve(__dirname, '../../assets/brand')
    }
  },
  server: {
    port: 5174,
    // Fail instead of silently moving to another port: tauri.conf.json names
    // this port, and a silent move produces a blank window.
    strictPort: true,
    fs: { allow: [resolve(__dirname, '.'), resolve(__dirname, '../../assets/brand')] }
  },
  build: {
    outDir: resolve(__dirname, 'out/tauri'),
    emptyOutDir: true
  }
})
