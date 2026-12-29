// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Links, torrent files and magnet links dropped on the main window — or
 * pasted into its list with Ctrl+V, the keyboard's way to do the same — are
 * added through the windows that already add things (`model/drop.ts` decides
 * which). While something from outside VoltGet is dragged over the window,
 * `over` is true and the table shows its drop overlay.
 *
 * A row or a column header dragged inside the window starts its drag here,
 * which is how such a drag is told from one that came from outside: this
 * hook never shows its overlay for it and never takes its drop, so moving
 * downloads to a queue and reordering columns work as before.
 */

import { useCallback, useEffect, useRef, useState } from 'react'
import { useI18n } from '../i18n'
import { commandError } from '../app/errors'
import { useToastSpec } from '../ui/Toasts'
import { useConfirm } from '../ui/ConfirmDialog'
import { openTool } from '../app/windows'
import { torrentApi } from '../tauri/torrent'
import { isBridgeError } from '../tauri/contract'
import {
  fileKind,
  isExternalDrag,
  linkTarget,
  MAX_LIST_BYTES,
  MAX_METALINK_BYTES,
  MAX_SHORTCUT_BYTES,
  MAX_TORRENT_BYTES,
  planDrop,
  planIsEmpty,
  type DroppedFile
} from '../model/drop'

/** Whether an element takes typed text: a drop of text there is the field's. */
const editable = (el: EventTarget | null): boolean => !!(el as Element | null)?.closest?.('input, textarea, select, [contenteditable="true"], [contenteditable=""]')

/** A dropped file's contents, through FileReader (every web view has it). */
function read<T extends 'text' | 'bytes'>(f: File, as: T): Promise<T extends 'text' ? string : Uint8Array> {
  return new Promise((resolve, reject) => {
    const r = new FileReader()
    r.onload = () => resolve((as === 'text' ? r.result : new Uint8Array(r.result as ArrayBuffer)) as T extends 'text' ? string : Uint8Array)
    r.onerror = () => reject(r.error)
    if (as === 'text') r.readAsText(f)
    else r.readAsArrayBuffer(f)
  })
}

async function readText(f: File, max: number): Promise<string | undefined> {
  if (f.size > max) return undefined
  try {
    return await read(f, 'text')
  } catch {
    return undefined
  }
}

/**
 * The files a Metalink document names, as the user should see them before
 * anything starts (GUI-066). The Core reads the document again on its own
 * terms — mirrors, hashes, sizes — and decides what it adds; this is only
 * what the question lists.
 */
export function metalinkNames(text: string): string[] {
  try {
    const doc = new DOMParser().parseFromString(text, 'application/xml')
    if (doc.getElementsByTagName('parsererror').length) return []
    return Array.from(doc.getElementsByTagNameNS('*', 'file'))
      .map((f) => (f.getAttribute('name') ?? '').trim())
      .filter((n) => n.length > 0)
  } catch {
    return []
  }
}

export function useDropImport(): { over: boolean } {
  const { t } = useI18n()
  const toast = useToastSpec()
  const ask = useConfirm()
  const [over, setOver] = useState(false)
  // A drag that started in this window, and how deep the pointer is in
  // nested elements (dragenter and dragleave fire for every child).
  const internal = useRef(false)
  const depth = useRef(0)

  const take = useCallback(
    async (fileList: readonly File[], text: string): Promise<void> => {
      const files: DroppedFile[] = await Promise.all(
        fileList.map(async (f) => {
          const kind = fileKind(f.name)
          const body = kind === 'shortcut' ? await readText(f, MAX_SHORTCUT_BYTES) : kind === 'list' ? await readText(f, MAX_LIST_BYTES) : undefined
          return { name: f.name, kind, text: body }
        })
      )
      const plan = planDrop(files, text)
      if (planIsEmpty(plan)) {
        toast({ key: 'drop', text: t('drop.noLink'), kind: 'info' })
        return
      }
      const warn = (text: string, detail?: string): void => toast({ text, kind: 'warn', detail })

      for (const i of plan.torrents) {
        const f = fileList[i]
        if (f.size > MAX_TORRENT_BYTES) {
          warn(t('drop.torrentLarge', { name: f.name }))
          continue
        }
        try {
          await torrentApi.dropFile(await read(f, 'bytes'))
        } catch (e) {
          if (isBridgeError(e) && e.kind === 'invalid_request') warn(t('drop.torrentBad', { name: f.name }), e.message)
          else warn(commandError(e, t).text, commandError(e, t).detail)
        }
      }
      // A Metalink file: what it would add is shown and asked about first,
      // as a dropped list of links is reviewed in Batch (GUI-066); then the
      // Core adds its downloads, and the list shows them.
      for (const i of plan.metalinks) {
        const f = fileList[i]
        if (f.size > MAX_METALINK_BYTES) {
          warn(t('drop.unusable', { name: f.name }))
          continue
        }
        const bytes = await read(f, 'bytes')
        const names = metalinkNames(new TextDecoder().decode(bytes))
        const shown = names.slice(0, 8).join('\n') + (names.length > 8 ? `\n${t('drop.metalinkMore', { count: names.length - 8 })}` : '')
        const choice = await ask({
          title: t('drop.metalinkTitle', { name: f.name }),
          body: names.length ? t('drop.metalinkBody', { count: names.length }) : t('drop.metalinkBodyUnknown'),
          detail: shown || undefined,
          tone: 'info',
          buttons: [
            { label: t('common.cancel'), kind: 'secondary' },
            { label: t('drop.metalinkAdd'), kind: 'primary' }
          ],
          cancelIndex: 0
        })
        if (choice !== 1) continue
        await torrentApi.dropMetalink(bytes).catch((e) => warn(commandError(e, t).text, commandError(e, t).detail))
      }
      if (plan.magnets.length) await torrentApi.dropMagnets(plan.magnets).catch((e) => warn(commandError(e, t).text, commandError(e, t).detail))

      const target = linkTarget(plan)
      if (target.kind === 'add') await openTool('add', t, { args: { url: target.url } }).catch((e) => warn(commandError(e, t).text))
      else if (target.kind === 'batch') await openTool('batch', t, { args: { text: target.text } }).catch((e) => warn(commandError(e, t).text))

      for (const name of plan.unusable) warn(t('drop.unusable', { name }))
      if (plan.local.length === 1) toast({ key: 'drop-local', text: t('drop.localOne', { name: plan.local[0] }), kind: 'info', duration: 8000 })
      else if (plan.local.length > 1) toast({ key: 'drop-local', text: t('drop.localMany', { count: plan.local.length }), kind: 'info', duration: 8000 })
    },
    [t, toast, ask]
  )

  useEffect(() => {
    // A drag held over the window sends dragover continuously; one that was
    // abandoned without a dragleave (cancelled mid-flight) stops sending it.
    let idle: ReturnType<typeof setTimeout> | undefined
    const reset = (): void => {
      clearTimeout(idle)
      depth.current = 0
      setOver(false)
    }
    const onStart = (): void => {
      internal.current = true
    }
    const onEnd = (): void => {
      internal.current = false
      reset()
    }
    const external = (e: DragEvent): boolean => isExternalDrag([...(e.dataTransfer?.types ?? [])], internal.current)
    const onEnter = (e: DragEvent): void => {
      if (!external(e)) return
      depth.current++
      setOver(true)
    }
    const onOver = (e: DragEvent): void => {
      if (!external(e)) return
      clearTimeout(idle)
      idle = setTimeout(reset, 1000)
      const files = e.dataTransfer!.types.includes('Files')
      // Text over a field is the field's to take; anything else is ours, and
      // a file must never reach the web view's default (opening it).
      if (!files && editable(e.target)) return
      e.preventDefault()
      e.dataTransfer!.dropEffect = 'copy'
    }
    const onLeave = (e: DragEvent): void => {
      if (!external(e)) return
      depth.current = Math.max(0, depth.current - 1)
      // Leaving the window altogether has no element to go to.
      if (depth.current === 0 || e.relatedTarget === null) reset()
    }
    const onDrop = (e: DragEvent): void => {
      const dt = e.dataTransfer
      const wasInternal = internal.current
      internal.current = false
      reset()
      if (!dt || wasInternal) return
      const files = Array.from(dt.files ?? [])
      if (!files.length && editable(e.target)) return
      e.preventDefault()
      const text = dt.getData('text/uri-list') || dt.getData('text/plain')
      void take(files, text)
    }
    // Ctrl+V anywhere but a text field: the keyboard's drop.
    const onPaste = (e: ClipboardEvent): void => {
      if (editable(e.target) || !e.clipboardData) return
      const files = Array.from(e.clipboardData.files ?? [])
      const text = e.clipboardData.getData('text/uri-list') || e.clipboardData.getData('text/plain')
      if (!files.length && !text.trim()) return
      e.preventDefault()
      void take(files, text)
    }
    window.addEventListener('dragstart', onStart)
    window.addEventListener('dragend', onEnd)
    window.addEventListener('dragenter', onEnter)
    window.addEventListener('dragover', onOver)
    window.addEventListener('dragleave', onLeave)
    window.addEventListener('drop', onDrop)
    window.addEventListener('blur', reset)
    document.addEventListener('paste', onPaste)
    return () => {
      clearTimeout(idle)
      window.removeEventListener('dragstart', onStart)
      window.removeEventListener('dragend', onEnd)
      window.removeEventListener('dragenter', onEnter)
      window.removeEventListener('dragover', onOver)
      window.removeEventListener('dragleave', onLeave)
      window.removeEventListener('drop', onDrop)
      window.removeEventListener('blur', reset)
      document.removeEventListener('paste', onPaste)
    }
  }, [take])

  return { over }
}
