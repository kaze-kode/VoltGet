// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The updater's status, live, in any window. One status for the whole app:
 * the Core's, delivered with every change.
 */

import { useEffect, useState } from 'react'
import { onUpdate, updateApi, type UpdateStatus } from '../tauri/update'

export function useUpdateStatus(): UpdateStatus | null {
  const [status, setStatus] = useState<UpdateStatus | null>(null)
  useEffect(() => {
    let off: (() => void) | undefined
    let gone = false
    // Events first, then the current status: a change in between is not lost,
    // and the newer of the two wins.
    void onUpdate((s) => setStatus((old) => (old && old.seq > s.seq ? old : s)))
      .then((u) => (gone ? u() : (off = u)))
      .catch(() => undefined)
    void updateApi
      .status()
      .then((s) => s && !gone && setStatus((old) => (old && old.seq >= s.seq ? old : s)))
      .catch(() => undefined)
    return () => {
      gone = true
      off?.()
    }
  }, [])
  return status
}
