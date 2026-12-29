// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Authenticode for VoltGet's own programs and its setup (docs/INSTALLER-ENGINEERING.md, "Signing").
 *
 * Off until the owner supplies a certificate: with none of the variables below set nothing is signed, and the build
 * record says NOT SIGNED. Half a configuration refuses the build, and so does a signature Windows does not accept.
 *
 *   VOLTGET_SIGN_PUBLISHER   the certificate's subject name (CN), exactly. An owner input: compared after signing
 *   VOLTGET_SIGN_TIMESTAMP   the certificate authority's RFC 3161 time stamp address
 * and one of
 *   VOLTGET_SIGN_THUMBPRINT  the certificate in the Windows store (a hardware token's shows up there too)
 *   VOLTGET_SIGN_DLIB, VOLTGET_SIGN_METADATA   a signing service's signtool plug-in and its settings file
 * Optional: VOLTGET_SIGNTOOL (default: the newest Windows SDK's).
 *
 * There is no variable for a key file or a password: the key stays in the token, the store or the service.
 */
import { execFileSync } from 'node:child_process'
import { existsSync, readdirSync } from 'node:fs'
import { join } from 'node:path'

const NAMES = ['PUBLISHER', 'TIMESTAMP', 'THUMBPRINT', 'DLIB', 'METADATA'].map((n) => `VOLTGET_SIGN_${n}`)

/** What to sign with, or null when nothing is configured. Throws on half a configuration. */
export function signingFrom(env) {
  const [publisher, timestamp, thumbprint, dlib, metadata] = NAMES.map((n) => env[n]?.trim() || undefined)
  if (!publisher && !timestamp && !thumbprint && !dlib && !metadata) return null
  const bad = (m) => {
    throw new Error(`Authenticode: ${m}`)
  }
  if (!publisher) bad('VOLTGET_SIGN_PUBLISHER is not set')
  if (!/^https?:\/\/\S+$/.test(timestamp ?? '')) bad('VOLTGET_SIGN_TIMESTAMP is not an address: without a time stamp the signatures end with the certificate')
  if (!!thumbprint === !!(dlib || metadata)) bad('set either VOLTGET_SIGN_THUMBPRINT, or VOLTGET_SIGN_DLIB with VOLTGET_SIGN_METADATA')
  if (thumbprint && !/^[0-9a-f]{40}$/i.test(thumbprint)) bad('VOLTGET_SIGN_THUMBPRINT is not a certificate thumbprint (40 hex digits)')
  if (!thumbprint) for (const p of [dlib, metadata]) if (!p || !existsSync(p)) bad(`the signing service's file is missing: ${p ?? '(not set)'}`)
  return { publisher, timestamp, select: thumbprint ? ['/sha1', thumbprint] : ['/dlib', dlib, '/dmdf', metadata] }
}

/** signtool's arguments for these files. */
export const signArgs = (s, files) => ['sign', '/v', '/fd', 'SHA256', '/tr', s.timestamp, '/td', 'SHA256', ...s.select, '/d', 'VoltGet', ...files]

/** Whether Windows' answer about one file is a signature by this publisher, with a time stamp. Returns what is wrong, or null. */
export function wrongWith(s, a) {
  if (a.status !== 'Valid') return `Windows says ${a.status}`
  if (a.publisher !== s.publisher) return `it is signed by "${a.publisher}", not by "${s.publisher}"`
  return a.stamped ? null : 'it has no time stamp'
}

function findSigntool(env) {
  if (env.VOLTGET_SIGNTOOL) return env.VOLTGET_SIGNTOOL
  const kits = join(env['ProgramFiles(x86)'] || 'C:\\Program Files (x86)', 'Windows Kits', '10', 'bin')
  const v = (existsSync(kits) ? readdirSync(kits) : []).filter((d) => /^10\./.test(d) && existsSync(join(kits, d, 'x64', 'signtool.exe')))
  v.sort((a, b) => b.localeCompare(a, 'en', { numeric: true }))
  if (!v.length) throw new Error('Authenticode: signtool.exe not found (Windows SDK); set VOLTGET_SIGNTOOL')
  return join(kits, v[0], 'x64', 'signtool.exe')
}

/** Signs the files and asks Windows about each. Throws unless every one is valid, stamped and by the named publisher. */
export function sign(s, files, env = process.env) {
  execFileSync(findSigntool(env), signArgs(s, files), { stdio: 'inherit' })
  const ask = "$ErrorActionPreference='Stop'; $s = Get-AuthenticodeSignature -LiteralPath $env:VG_FILE; [pscustomobject]@{ status = [string]$s.Status; publisher = $(if ($s.SignerCertificate) { $s.SignerCertificate.GetNameInfo('SimpleName', $false) }); thumbprint = $s.SignerCertificate.Thumbprint; stamped = [bool]$s.TimeStamperCertificate } | ConvertTo-Json -Compress"
  return files.map((f) => {
    const a = JSON.parse(execFileSync('powershell', ['-NoProfile', '-Command', ask], { encoding: 'utf8', env: { ...env, VG_FILE: f } }))
    const why = wrongWith(s, a)
    if (why) throw new Error(`Authenticode: ${f}: ${why}`)
    return a
  })
}
