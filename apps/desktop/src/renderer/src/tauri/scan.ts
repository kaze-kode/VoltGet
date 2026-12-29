// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The malware scan's commands. What a scan found arrives with the download
 * itself (`scan` on every row); these only ask for another one, stop one,
 * change the settings, or show Windows Security.
 */

import { invoke } from '@tauri-apps/api/core'
import type { CoreScanSettings, CustomScannerConfig } from './contract'

export const scanApi = {
  rescan: (id: number): Promise<void> => invoke('rescan_download', { id }),
  cancel: (id: number): Promise<void> => invoke('cancel_scan', { id }),
  setSettings: (settings: CoreScanSettings): Promise<void> =>
    invoke('set_scan_settings', { settings: { enabled: settings.enabled, scan_extracted: settings.scan_extracted } }),
  /** Use another antivirus program's scanner, or `null` for Windows Security again (ENG-077). */
  setEngine: (custom: CustomScannerConfig | null): Promise<CoreScanSettings> => invoke<CoreScanSettings>('set_scan_engine', { custom }),
  /** Windows Security's virus and threat protection page. */
  openWindowsSecurity: (): Promise<boolean> => invoke<boolean>('open_windows_security')
}
