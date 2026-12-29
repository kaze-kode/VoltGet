// SPDX-License-Identifier: AGPL-3.0-only
/** FTP addresses are downloads like any other in the UI's own model. */
import { describe, expect, it } from 'vitest'
import { protocolFor, PROTOCOLS } from '../model/transfer'
import { previewLines } from '../windows/BatchWindow'

describe('ftp in the UI model', () => {
  it('is its own protocol, without HTTP-only capabilities', () => {
    for (const u of ['ftp://h/f.bin', 'FTPS://h/f.bin', 'ftpes://h/f.bin']) expect(protocolFor(u, null)).toBe('ftp')
    expect(protocolFor('https://h/f.bin', null)).toBe('https')
    expect(PROTOCOLS.ftp.capabilities.has('multiLink')).toBe(false)
    expect(PROTOCOLS.ftp.capabilities.has('sourceUrl')).toBe(true)
    // Windows Media addresses are media, recorded by FFmpeg.
    for (const u of ['mms://h/a.wmv', 'mmsh://h/a.asf', 'MMST://h/a']) expect(protocolFor(u, null)).toBe('media')
  })

  it('batch accepts FTP and MMS addresses and still refuses others', () => {
    const lines = previewLines('ftp://h/a.bin\nftpes://h/b.bin\nmms://h/c.wmv\ngopher://h/c\n', new Set())
    expect(lines.map((l) => l.verdict)).toEqual(['ok', 'ok', 'ok', 'invalid', 'blank'])
  })
})
