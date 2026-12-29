// SPDX-License-Identifier: AGPL-3.0-only
/**
 * The product version as people read it (Owner Override 04: "VoltGet V1.0").
 * The build's version is semantic (`1.0.0`, one source: the workspace's
 * Cargo.toml, `scripts/version.js`); a release shows it without a patch of
 * zero — 1.0.0 is "1.0", 1.2.0 is "1.2" — and with any other patch or a
 * pre-release whole (1.0.1, 1.1.0-beta.2), so two different builds never read
 * the same. Support information keeps the exact semantic version.
 */
export function productVersion(semver: string): string {
  const m = /^(\d+)\.(\d+)\.(\d+)(.*)$/.exec(semver.trim())
  if (!m) return semver.trim()
  const [, major, minor, patch, rest] = m
  return patch === '0' && rest === '' ? `${major}.${minor}` : `${major}.${minor}.${patch}${rest}`
}
