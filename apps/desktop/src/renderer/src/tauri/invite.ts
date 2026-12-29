// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Tell a Friend (About): the shell opens a new message in the user's own
 * mail app — the invitation written, no recipient — through the `mailto:`
 * handler Windows has (`src-tauri/src/invite.rs`). VoltGet never sends it,
 * and reads no contacts. The words are the shell's, so the window cannot put
 * anything else in a message.
 */

import { invoke } from '@tauri-apps/api/core'
import { isBridgeError } from './contract'

/** `opened`: the user's mail app has the message; `no_mail_app`: Windows has none for email. */
export type InviteOutcome = 'opened' | 'no_mail_app' | 'failed'

export async function composeInvitation(): Promise<InviteOutcome> {
  try {
    await invoke<void>('invite_compose')
    return 'opened'
  } catch (e) {
    return isBridgeError(e) && e.kind === 'no_mail_app' ? 'no_mail_app' : 'failed'
  }
}

/** The invitation as text (subject, then body), to copy when there is no mail app. */
export const invitationText = (): Promise<string> => invoke<string>('invite_text')
