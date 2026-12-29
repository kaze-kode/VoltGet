// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The debrid account, as the Core exposes it.
 *
 * Connecting is the only command that carries a secret, and it carries it in
 * one direction: the token goes to the Core, which validates it with the
 * provider and seals it with the OS secret store. Nothing here can read one
 * back, because there is no command that returns one.
 */

import { invoke } from '@tauri-apps/api/core'
import type { CoreDebridAccount, DebridProviderId } from './contract'

export const debridApi = {
  /** Validate a token with the provider and keep it. Nothing is stored if it is refused. */
  connect: (provider: DebridProviderId, token: string) => invoke<CoreDebridAccount>('debrid_connect', { provider, token }),
  /** Ask the provider who the stored token belongs to. */
  verify: () => invoke<CoreDebridAccount>('debrid_verify'),
  /** Forget the account and its token. Downloads already on disk are untouched. */
  disconnect: () => invoke<void>('debrid_disconnect'),
  /** Let the account be used for downloads, or stop it being used. */
  setEnabled: (on: boolean) => invoke<void>('debrid_set_enabled', { on }),
  /** Whether the account serves this link's host. Answered from the cache; never waits on the network. */
  supports: (url: string) => invoke<boolean>('debrid_supports', { url })
}
