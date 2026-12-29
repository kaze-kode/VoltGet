// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Archive handling, as the Core exposes it.
 *
 * Three commands and no state of its own. A password goes one way — into the
 * Core, for one attempt — and there is no command that reads one back, which
 * is the whole of how the renderer is kept out of that question.
 */

import { invoke } from '@tauri-apps/api/core'
import type { CoreArchiveSettings } from './contract'

export const archiveApi = {
  /** Extract what a completed download holds, or try again after a failure. */
  extract: (id: number, password?: string) => invoke<void>('extract_archive', { id, password: password ?? null }),
  /** Stop an extraction. The download and its files are untouched. */
  cancel: (id: number) => invoke<void>('cancel_extraction', { id }),
  /** Change how archives are handled. The engine's own location is ignored. */
  setSettings: (settings: CoreArchiveSettings) => invoke<void>('set_archive_settings', { settings }),
  /** Use this 7-Zip, which the Core checks first; `null` looks for one again. */
  setEnginePath: (path: string | null) => invoke<CoreArchiveSettings>('set_archive_engine_path', { path }),
  /** The system file picker, for 7z.exe. `null` if cancelled. */
  chooseEngine: (initial?: string | null) => invoke<string | null>('choose_seven_zip', { initial: initial ?? null })
}
