#!/usr/bin/env node
// SPDX-License-Identifier: AGPL-3.0-only
// After `cargo test`, check from its log that the tests proving real FFmpeg /
// yt-dlp behaviour ran with the helpers and passed: each mandatory binary
// started, reported a result, ran at least its known number of tests, failed
// none; and no line anywhere says a helper was missing or a test skipped.
// A binary that is absent, silent, short or skipping fails the check, so the
// gate cannot pass with the real-helper tests quietly not run (TEST-H1).
//
//   node scripts/check-helper-tests.mjs <cargo test log>
import fs from 'node:fs'

// Test binary -> the tests it holds (what a full run reports passed).
const MANDATORY = { real_helpers: 4, media_pipeline: 11, mms: 6 }

const log = process.argv[2]
if (!log) {
  console.error('usage: check-helper-tests.mjs <cargo test log>')
  process.exit(2)
}
const lines = fs.readFileSync(log, 'utf8').split(/\r?\n/)
const seen = {}
let current = null
const problems = []
for (const line of lines) {
  const run = line.match(/^\s+Running\s+tests[\\/](\w+)\.rs\b/)
  if (run) {
    current = run[1]
    if (current in MANDATORY) seen[current] = null
    continue
  }
  if (/^\s+(Running|Doc-tests)\s/.test(line)) {
    current = null
    continue
  }
  const res = line.match(/^test result: \w+\. (\d+) passed; (\d+) failed; (\d+) ignored/)
  if (res && current in MANDATORY) seen[current] = { passed: +res[1], failed: +res[2], ignored: +res[3] }
  if (/REQUIRED HELPER MISSING|\bskipping\b/i.test(line) && !/^test \S+ \.\.\. /.test(line)) problems.push(`says: ${line.trim()}`)
}
for (const [bin, want] of Object.entries(MANDATORY)) {
  if (!(bin in seen)) problems.push(`${bin}: never ran`)
  else if (!seen[bin]) problems.push(`${bin}: started and never reported a result`)
  else {
    const r = seen[bin]
    if (r.failed) problems.push(`${bin}: ${r.failed} failed`)
    if (r.ignored) problems.push(`${bin}: ${r.ignored} ignored`)
    if (r.passed < want) problems.push(`${bin}: ${r.passed} passed, ${want} expected`)
  }
}
for (const [bin, r] of Object.entries(seen)) if (r) console.log(`${bin}: ${r.passed} passed, ${r.failed} failed, ${r.ignored} ignored`)
if (problems.length) {
  console.error('check-helper-tests: the real-helper tests did not all run and pass\n  ' + problems.join('\n  '))
  process.exit(1)
}
console.log('check-helper-tests: every real-helper test ran with the helpers and passed')
