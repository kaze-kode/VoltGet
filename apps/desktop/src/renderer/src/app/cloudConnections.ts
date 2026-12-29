// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Every Cloud destination's connection status, as the Core establishes it:
 * one copy per window, read once and kept current by the Core's
 * `voltget://cloud_connection` event. The window keeps no status of its own:
 * "Connected" here is only ever the Core's word, from a check made since
 * VoltGet started (Cloud Connection Intelligence, Rule A).
 */

import { useEffect, useSyncExternalStore } from 'react'
import { listen } from '@tauri-apps/api/event'
import { cloudApi, EV_CLOUD_CONNECTION, type CloudConnection } from '../tauri/cloud'

let statuses = new Map<number, CloudConnection>()
const listeners = new Set<() => void>()
let started = false
let unlisten: (() => void) | undefined

function publish(next: Map<number, CloudConnection>): void {
  statuses = next
  for (const l of listeners) l()
}

function put(c: CloudConnection): void {
  const next = new Map(statuses)
  next.set(c.destination, c)
  publish(next)
}

function load(): void {
  void cloudApi
    .connections()
    .then((list) => publish(new Map((list ?? []).map((c) => [c.destination, c]))))
    .catch(() => undefined)
}

function start(): void {
  if (started) return
  started = true
  void listen<CloudConnection>(EV_CLOUD_CONNECTION, (e) => {
    const c = e.payload
    if (c && typeof c.destination === 'number' && typeof c.state === 'string') put(c)
  }).then((off) => {
    unlisten = off
  })
  load()
}

const subscribe = (l: () => void): (() => void) => {
  listeners.add(l)
  return () => listeners.delete(l)
}

/**
 * The statuses, by destination id. `refresh`: also ask the Core to check, in
 * the background and bounded, whatever is unverified or stale (the Cloud page
 * and the export menu opening do; nothing polls).
 */
export function useCloudConnections(refresh = false): Map<number, CloudConnection> {
  useEffect(() => {
    start()
    if (refresh) void cloudApi.refreshConnections().catch(() => undefined)
  }, [refresh])
  return useSyncExternalStore(subscribe, () => statuses)
}

/** Ask the Core to re-check what is stale; for menus that open on demand. */
export function refreshCloudConnections(): void {
  start()
  void cloudApi.refreshConnections().catch(() => undefined)
}

/** A status the window just learned from a call (a test's result). */
export function noteCloudConnection(c: CloudConnection): void {
  if (c.destination > 0) put(c)
}

/** Tests only: start from nothing. */
export function resetCloudConnections(): void {
  unlisten?.()
  unlisten = undefined
  started = false
  statuses = new Map()
  listeners.clear()
}
