// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Cloud Export, as the Core exposes it.
 *
 * Secrets travel one way only: a key or a bot token goes to the Core, which
 * checks it with the provider and seals it. OAuth sign-ins happen on the
 * provider's own page; the window shows the code to enter, or takes back the
 * code the page shows. No command returns a credential.
 */

import { invoke } from '@tauri-apps/api/core'

export type CloudProvider = 'google_drive' | 'one_drive' | 'dropbox' | 's3' | 'telegram' | 'nextcloud' | 'mediafire' | 'box' | 'webdav' | 'pcloud' | 'mega'

export type CloudTarget =
  | { provider: 'google_drive'; folder: string }
  | { provider: 'one_drive'; folder: string }
  | { provider: 'dropbox'; folder: string }
  | { provider: 's3'; endpoint: string; region: string; bucket: string; prefix: string; path_style: boolean }
  | { provider: 'telegram'; chat_id: string; api_base?: string | null }
  | { provider: 'nextcloud'; server: string; folder: string; private_network: boolean }
  | { provider: 'webdav'; endpoint: string; folder: string; private_network: boolean }
  | { provider: 'mediafire'; folder: string }
  | { provider: 'box'; folder: string }
  | { provider: 'pcloud'; folder: string }
  | { provider: 'mega'; folder: string }

export type CloudConflict = 'keep_both' | 'fail'
export type CloudAttention = 'sign_in_again' | 'storage_full'

export interface CloudDestination {
  id: number
  label: string
  target: CloudTarget
  conflict: CloudConflict
  account?: string | null
  attention?: CloudAttention | null
  /** When the provider last accepted the account (history, not a status). */
  verified_unix?: number | null
}

export interface CloudSettings {
  destinations?: CloudDestination[]
  max_concurrent?: number | null
  upload_limit_bps?: number | null
}

export type SignInKind = 'device' | 'paste_code' | 'keys' | 'bot_token' | 'server_login' | 'user_password' | 'email_password' | 'unavailable'

/**
 * What a provider is and what VoltGet can promise about it, as the Core
 * states it (`voltget_cloud::ProviderFacts`): no window keeps its own copy.
 */
export interface CloudProviderFacts {
  /** Storage keeps a file; a chat delivery posts it as a message (Telegram). */
  class: 'storage' | 'chat_delivery'
  resumable: boolean
  max_file_bytes?: number | null
  verification: 'content' | 'content_when_reported' | 'size_only'
  /** "Don't upload if the name is taken" can be offered. */
  conflict_fail: boolean
  /** This build can send to it; one that cannot is not shown. */
  shipped: boolean
  /** What removing a place does to the access VoltGet was given (GUI-110). */
  on_remove?: 'revoked' | 'remove_app_at_provider' | 'delete_keys_at_provider' | 'revoke_bot_token' | 'revoke_app_password' | 'change_password_to_end' | 'forgotten'
}

/** A field of a destination form the Core would refuse, and why (GUI-105). */
export interface CloudFieldIssue {
  field: string
  message: string
}

/** A rule that exports to a destination (GUI-104). */
export interface CloudRuleUse {
  rule: number
  name: string
  enabled: boolean
  destination: number
}

/** How an export came to rest (`voltget://export_ended`, GUI-099). */
export interface ExportEnded {
  id: number
  seq: number
  destination: number
  label: string
  state: 'completed' | 'failed' | 'auth_required' | 'quota_exceeded'
  remote_name?: string | null
  error?: { code: string; message: string } | null
  local_removed: boolean
}

/** An S3-compatible service the Core knows the address pattern of. */
export interface S3Preset {
  id: string
  name: string
  /** With `{region}` and/or `{account}`; empty when the user types it. */
  endpoint: string
  region: string
  path_style: boolean
  needs_account: boolean
}

export interface CloudProviderInfo {
  provider: CloudProvider
  sign_in: SignInKind
  note?: string | null
  facts?: CloudProviderFacts | null
  presets?: S3Preset[]
}

export interface CloudDestinationInput {
  label: string
  target: CloudTarget
  conflict: CloudConflict
}

/** `session_token` only for temporary (STS) keys. `tested`: the credentials a Test Connection of the same form verified. */
export type CloudSecretInput =
  | { kind: 's3_keys'; access_key_id: string; secret_access_key: string; session_token?: string }
  | { kind: 'bot_token'; token: string }
  | { kind: 'webdav_password'; username: string; password: string }
  | { kind: 'mediafire_password'; email: string; password: string }
  | { kind: 'tested'; handle: number }

export type CloudSignInStart =
  | { kind: 'device'; handle: number; user_code: string; verification_uri: string; expires_unix: number }
  | { kind: 'paste_code'; handle: number; authorize_url: string }
  | { kind: 'browser'; handle: number; login_url: string }

/** A destination's connection, as the Core last established it (`cloud_status`). Never a secret. */
export type ConnectionState = 'unverified' | 'testing' | 'connected' | 'limited' | 'auth_required' | 'offline' | 'failed' | 'disconnecting'

/** What the account may do with the place files go to, as far as a check could show without writing. */
export type CloudAccess = { kind: 'writable' } | { kind: 'exists' } | { kind: 'will_be_created' } | { kind: 'unavailable'; reason: string }

export interface CloudConnection {
  destination: number
  state: ConnectionState
  checked_unix?: number | null
  verified_unix?: number | null
  access?: CloudAccess | null
  account?: string | null
  server?: string | null
  quota?: { used?: number | null; total?: number | null } | null
  error?: { code: string; message: string } | null
  retry_unix?: number | null
}

/** A Test Connection of an unsaved form; `handle` saves it with what was verified. */
export interface CloudTestResult {
  handle?: number | null
  connection: CloudConnection
}

export const EV_CLOUD_CONNECTION = 'voltget://cloud_connection'

export type CloudSignInState = { state: 'waiting' } | { state: 'connected'; destination: number } | { state: 'denied' } | { state: 'expired' } | { state: 'failed'; message: string }

export type ExportState =
  | 'waiting'
  | 'preparing'
  | 'authenticating'
  | 'uploading'
  | 'verifying'
  | 'retrying'
  | 'completed'
  | 'failed'
  | 'auth_required'
  | 'quota_exceeded'
  | 'cancelled'

export interface CoreExportSummary {
  seq: number
  destination: number
  label: string
  provider?: CloudProvider | null
  state: ExportState
  committed: number
  total: number
  error?: { code: string; message: string } | null
  remote_name?: string | null
  checked_by?: string | null
  delete_local: boolean
  local_removed: boolean
  /** Asked to remove the local copy, and why it stayed. */
  local_kept?: 'size_only' | 'changed' | 'not_removed' | 'extracting' | null
  retry_at_unix?: number | null
}

/** An export that has not reached an end. */
export const exportActive = (e: CoreExportSummary): boolean => ['waiting', 'preparing', 'authenticating', 'uploading', 'verifying', 'retrying'].includes(e.state)

export const cloudApi = {
  providers: () => invoke<CloudProviderInfo[]>('cloud_providers'),
  /** A destination signed in with a key or a token; checked with the provider first. */
  addWithSecret: (input: CloudDestinationInput, secret: CloudSecretInput, id: number | null = null) => invoke<number>('cloud_add_destination', { input, secret, id }),
  beginSignIn: (input: CloudDestinationInput, reconnect: number | null = null) => invoke<CloudSignInStart>('cloud_begin_sign_in', { input, reconnect }),
  signInState: (handle: number) => invoke<CloudSignInState | null>('cloud_sign_in_state', { handle }),
  finishSignIn: (handle: number, code: string) => invoke<number>('cloud_finish_sign_in', { handle, code }),
  cancelSignIn: (handle: number) => invoke<void>('cloud_cancel_sign_in', { handle }),
  update: (id: number, input: CloudDestinationInput) => invoke<void>('cloud_update_destination', { id, input }),
  remove: (id: number) => invoke<void>('cloud_remove_destination', { id }),
  setSettings: (maxConcurrent: number | null, uploadLimitBps: number | null) => invoke<void>('cloud_set_settings', { maxConcurrent, uploadLimitBps }),
  /** Export a completed download. A manual export never removes the local copy. */
  exportDownload: (id: number, destination: number) => invoke<number>('export_download', { id, destination, deleteLocal: false }),
  cancelExport: (id: number, seq: number) => invoke<void>('cancel_export', { id, seq }),
  retryExport: (id: number, seq: number) => invoke<void>('retry_export', { id, seq }),
  /** What the Core would refuse in a destination form, and in which field; nothing saved, no provider asked. */
  checkDestination: (input: CloudDestinationInput) => invoke<CloudFieldIssue | null>('cloud_check_destination', { input }),
  /** The rules that export to a destination, for the Remove question. */
  destinationRules: (id: number) => invoke<CloudRuleUse[]>('cloud_destination_rules', { id }),
  /** Rules whose destination was removed. */
  rulesWithoutDestination: () => invoke<CloudRuleUse[]>('cloud_rules_without_destination'),
  /** End every sign-in under way: the page that showed it is gone. */
  cancelAllSignIns: () => invoke<number>('cloud_cancel_all_sign_ins'),
  /** Every destination's connection status. */
  connections: () => invoke<CloudConnection[]>('cloud_connections'),
  /** Test a saved destination now (shared with a test already running). Nothing is uploaded. */
  testDestination: (id: number) => invoke<CloudConnection>('cloud_test_destination', { id }),
  cancelTest: (id: number) => invoke<boolean>('cloud_cancel_test', { id }),
  /** Check, bounded and in the background, what is unverified or stale. */
  refreshConnections: () => invoke<number>('cloud_refresh_connections'),
  /** Test an unsaved form; nothing is saved. */
  testConnection: (input: CloudDestinationInput, secret: CloudSecretInput) => invoke<CloudTestResult>('cloud_test_connection', { input, secret })
}
