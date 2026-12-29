// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Quick download is https-only, for a site by name (GUI-019): everything else
 * is asked as before.
 */
import { describe, expect, it } from 'vitest'
import { isQuickSite, quickSite } from '../model/quickDownload'

describe('the site a quick download can be for (GUI-019)', () => {
  it('is an https host by name', () => {
    expect(quickSite('https://CDN.Example.com/setup.exe')).toBe('cdn.example.com')
    expect(isQuickSite('https://cdn.example.com/a.zip', ['cdn.example.com'])).toBe(true)
  })

  for (const url of [
    'http://cdn.example.com/setup.exe',
    'https://192.168.1.10/setup.exe',
    'https://3232235786/setup.exe',
    'https://[2001:db8::1]/setup.exe',
    'https://user:pass@cdn.example.com/setup.exe',
    'https://user@cdn.example.com/setup.exe',
    'ftp://cdn.example.com/setup.exe',
    'file:///C:/setup.exe',
    'data:application/octet-stream;base64,AAAA',
    'blob:https://cdn.example.com/1234',
    'not a link'
  ]) {
    it(`is none for ${url}`, () => {
      expect(quickSite(url)).toBeNull()
      expect(isQuickSite(url, ['cdn.example.com', '192.168.1.10', '[2001:db8::1]'])).toBe(false)
    })
  }
})
