// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Browser integration in the Tauri shell: pairing requests, connected
 * browsers, native-host setup, the private-window policy, and plain-HTTP
 * downloads waiting for the user.
 *
 * Every call is a Tauri command implemented in `src-tauri/src/browser.rs`,
 * which validates its input again. Decisions made here — approving a browser,
 * "Download anyway", trusting a site — can only come from this window; no
 * browser request reaches them.
 */
import { invoke } from '@tauri-apps/api/core'
import { listen, type UnlistenFn } from '@tauri-apps/api/event'

export type BrowserKind = 'chrome' | 'edge' | 'brave' | 'firefox' | 'opera' | 'vivaldi' | 'other_chromium'
export type TargetBrowser = 'chrome' | 'edge' | 'brave' | 'firefox' | 'opera' | 'vivaldi'

export interface PendingPairing {
  pairing_id: string
  /** Shown in the extension too; the user compares the two. */
  code: string
  browser: BrowserKind
  browser_version: string
  extension_id: string
  expires_in_secs: number
}

export interface ConnectedBrowser {
  install_id: string
  /** Which browser, by id: what a Browsers row matches on. */
  kind: BrowserKind
  browser: string
  browser_version: string
  extension_version: string
  extension_id: string
  paired_at_unix: number
  last_seen_unix: number
  /** What the extension last reported it may do; absent until it has (or from an older one). */
  state?: ClientState | null
}

/** `protocol::ClientState`: `null` where the extension could not tell. */
export interface ClientState {
  incognito_allowed: boolean | null
  host_access: boolean | null
  file_urls_allowed: boolean | null
}

/** `registration::RegistrationHealth`. */
export type RegistrationHealth = 'absent' | 'ready' | 'host_missing' | 'other_host' | 'allowlist_changed' | 'broken'

export const needsRepair = (h: RegistrationHealth | undefined): boolean => !!h && h !== 'absent' && h !== 'ready'

export interface IntegrationStatus {
  browser: TargetBrowser
  registered: boolean
  host_installed: boolean
  /** Whether the browser itself is on this PC. Absent from an older shell. */
  browser_installed?: boolean
  health?: RegistrationHealth
  /** Tested end to end with VoltGet (Chrome, Edge, Brave, Firefox). */
  verified?: boolean
  /** The extension's official store page, once published; absent until then. */
  store_url?: string | null
  /** The user removed it: VoltGet does not set it up again by itself. */
  removed?: boolean
}

export interface BridgePolicy {
  allow_private: boolean
  /** Browsers whose downloads VoltGet does not take. */
  refused_browsers?: BrowserKind[]
}

/** A plain-HTTP browser download waiting for "Download anyway" or "Cancel". */
export interface HeldDownload {
  download_id: number
  /** Host only — never the path or query. */
  host: string
  file_name: string
  browser: string | null
  private: boolean
}

export type InsecureDecision = { action: 'download'; trust_site: boolean } | { action: 'cancel' }

/** True when running in the Tauri shell (the only shell with these commands). */
export const isTauri = (): boolean => typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window

export const browserApi = {
  pendingPairings: () => invoke<PendingPairing[]>('browser_pending_pairings'),
  /** The main window listens: the shell hands over what the browser sent before it did (GUI-009). */
  promptsReady: () => invoke<void>('browser_prompts_ready'),
  resolvePairing: (pairingId: string, approve: boolean) => invoke<boolean>('browser_resolve_pairing', { pairingId, approve }),
  clients: () => invoke<ConnectedBrowser[]>('browser_clients'),
  revokeClient: (installId: string) => invoke<boolean>('browser_revoke_client', { installId }),
  policy: () => invoke<BridgePolicy>('browser_policy'),
  setPolicy: (policy: BridgePolicy) => invoke<void>('browser_set_policy', { policy }),
  status: () => invoke<IntegrationStatus[]>('browser_integration_status'),
  register: (browsers: TargetBrowser[]) => invoke<void>('browser_register', { browsers }),
  unregister: (browsers: TargetBrowser[]) => invoke<void>('browser_unregister', { browsers }),
  /** Set up again the browsers whose setup no longer fits this VoltGet; returns them. */
  repair: () => invoke<TargetBrowser[]>('browser_repair'),
  /** Repair Browser Integration: every verified browser on this PC written afresh. */
  repairAll: () => invoke<TargetBrowser[]>('browser_repair_all'),
  /** Connect's install step: the store page when published, else the shipped folder. */
  installExtension: (browser: TargetBrowser) => invoke<'store' | 'folder'>('browser_install_extension', { browser }),
  openExtensionFolder: () => invoke<void>('browser_open_extension_folder'),
  heldDownloads: () => invoke<HeldDownload[]>('browser_held_downloads'),
  decideInsecure: (downloadId: number, decision: InsecureDecision) => invoke<void>('browser_decide_insecure', { downloadId, decision }),
  trustedHttpSites: () => invoke<string[]>('browser_trusted_http_sites'),
  forgetHttpSite: (host: string) => invoke<boolean>('browser_forget_http_site', { host }),
  /** A video choice from the browser waiting for confirmation (Video Intelligence). */
  pendingConfirmation: (confirmId: string) => invoke<ConfirmView | null>('browser_pending_confirmation', { confirmId }),
  /** Start it: the download is created only now. */
  confirmDownload: (confirmId: string, destinationDir: string | null, fileName: string | null, start: boolean) =>
    invoke<number[]>('browser_confirm_download', { confirmId, destinationDir, fileName, start }),
  /** Closed without starting: nothing is downloaded. */
  dismissDownload: (confirmId: string) => invoke<void>('browser_dismiss_download', { confirmId })
}

/**
 * A video choice from the browser's VoltGet tab or context menu, held by the
 * bridge until the user starts it here. What to show only: the request
 * itself (addresses, cookies) never leaves the bridge.
 */
export interface ConfirmItem {
  title: string | null
  file_name: string | null
  host: string
  /** The chosen quality or output in words ("1080p · H.264 · AAC"). */
  choice: string | null
  size_bytes: number | null
  size_exact: boolean
  /** Peak disk space a media choice needs while it downloads and finishes. */
  disk_bytes: number | null
  media: boolean
}

export interface ConfirmView {
  confirm_id: string
  items: ConfirmItem[]
  browser: string | null
  private: boolean
}

type BridgeEvent<T> = { event: string; data: T }

/**
 * A link from the browser's "Download with VoltGet" (Owner Override 05),
 * checked by the bridge as any browser link is, and created by nothing yet:
 * the Add Download window opens with it for the user to confirm. `cookie` is
 * the site's for this link, as the browser would send it — never logged.
 */
export interface ReviewLink {
  url: string
  referrer: string | null
  cookie: string | null
  user_agent: string | null
  file_name: string | null
}

export const browserEvents = {
  onPairingRequested: (cb: (p: PendingPairing) => void): Promise<UnlistenFn> =>
    listen<BridgeEvent<PendingPairing>>('voltget://browser_pairing_requested', (e) => cb(e.payload.data)),
  onPairingResolved: (cb: (id: string) => void): Promise<UnlistenFn> =>
    listen<BridgeEvent<{ pairing_id: string }>>('voltget://browser_pairing_resolved', (e) => cb(e.payload.data.pairing_id)),
  onClientsChanged: (cb: () => void): Promise<UnlistenFn> => listen('voltget://browser_clients_changed', () => cb()),
  onInsecureHeld: (cb: (h: HeldDownload) => void): Promise<UnlistenFn> =>
    listen<BridgeEvent<HeldDownload>>('voltget://browser_insecure_download_held', (e) => cb(e.payload.data)),
  onInsecureResolved: (cb: (downloadId: number) => void): Promise<UnlistenFn> =>
    listen<BridgeEvent<{ download_id: number }>>('voltget://browser_insecure_download_resolved', (e) => cb(e.payload.data.download_id)),
  /** Sent to the main window only (`browser.rs`, EV_REVIEW). */
  onReview: (cb: (links: ReviewLink[]) => void): Promise<UnlistenFn> => listen<ReviewLink[]>('voltget://browser_review', (e) => cb(e.payload)),
  /** A video choice to confirm; to the main window only (`browser.rs`, EV_CONFIRM_DOWNLOAD). */
  onConfirmDownload: (cb: (view: ConfirmView) => void): Promise<UnlistenFn> => listen<ConfirmView>('voltget://browser_confirm_download', (e) => cb(e.payload)),
  onConfirmResolved: (cb: (confirmId: string) => void): Promise<UnlistenFn> =>
    listen<BridgeEvent<{ confirm_id: string }>>('voltget://browser_confirm_resolved', (e) => cb(e.payload.data.confirm_id))
}

export const browserName = (b: BrowserKind | TargetBrowser | string): string =>
  ({ chrome: 'Google Chrome', edge: 'Microsoft Edge', brave: 'Brave', firefox: 'Firefox', opera: 'Opera', vivaldi: 'Vivaldi', other_chromium: 'Chromium browser' } as Record<string, string>)[b] ?? b
