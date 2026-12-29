#!/usr/bin/env node
// SPDX-License-Identifier: AGPL-3.0-only
// MP3 encoder benchmark (owner directive 07, P4). One bounded invocation (cap 55 min).
//
//   node scripts/bench-mp3.mjs --ffmpeg <dir with ffmpeg.exe+ffprobe.exe> --scan <mp3scan.exe> --out <dir> [--long]
//
// Fixtures are synthetic and made here by the FFmpeg under test (no copyrighted audio):
// a music-like mix (harmonic tones with vibrato, pink noise, a percussive click train,
// a sweep to 20 kHz) at 44.1 and 48 kHz, stereo, 10 s and 10 min (and 3 h with --long),
// then encoded into the source codecs VoltGet meets: AAC 256k, Opus 160k, Vorbis q5,
// MP3 320k, FLAC, PCM WAV, AC-3 5.1, mono AAC.
//
// Every candidate encoder (LAME presets V0/V2/CBR 128/CBR 320 and Media Foundation
// mp3_mf CBR 128/192/320) encodes every source. Per encode: wall time, CPU time
// and peak memory (FFmpeg -benchmark), output size and mean bitrate, ffprobe codec,
// the independent frame scan (voltget-media mp3), a full -xerror decode, duration
// error, and two objective, NON-perceptual fidelity proxies against the decoded source:
// time-aligned SNR and energy retained above 16 kHz. ViSQOL/PEAQ were not available
// and are not claimed.
import { spawnSync } from 'node:child_process'
import fs from 'node:fs'
import path from 'node:path'

const args = process.argv.slice(2)
const opt = (n, d) => (args.includes(n) ? args[args.indexOf(n) + 1] : d)
const ffdir = opt('--ffmpeg')
const scan = opt('--scan')
const out = opt('--out')
if (!ffdir || !scan || !out) {
  console.error('usage: bench-mp3.mjs --ffmpeg <dir> --scan <mp3scan.exe> --out <dir> [--long]')
  process.exit(2)
}
const FF = path.join(ffdir, 'ffmpeg.exe')
const FP = path.join(ffdir, 'ffprobe.exe')
const started = Date.now()
const CAP_MS = 55 * 60_000
fs.mkdirSync(out, { recursive: true })
const src = path.join(out, 'sources')
const enc = path.join(out, 'encoded')
fs.mkdirSync(src, { recursive: true })
fs.mkdirSync(enc, { recursive: true })

function run(exe, a, timeoutMs = 20 * 60_000) {
  if (Date.now() - started > CAP_MS) throw new Error('benchmark cap of 55 minutes reached; remaining cases not run')
  const r = spawnSync(exe, a, { encoding: 'utf8', maxBuffer: 1 << 28, timeout: timeoutMs, windowsHide: true })
  return r
}
const ff = (a, t) => run(FF, ['-nostdin', '-hide_banner', '-y', ...a], t)

const version = run(FF, ['-hide_banner', '-version']).stdout.split('\n')[0].trim()
const encoders = run(FF, ['-hide_banner', '-encoders']).stdout

// ── sources ────────────────────────────────────────────────────────────────
const music = (rate, secs) =>
  `aevalsrc=exprs='0.20*sin(2*PI*(220+3*sin(2*PI*5*t))*t)+0.12*sin(2*PI*440.7*t)+0.08*sin(2*PI*1320*t)+0.05*sin(2*PI*3520*t)+0.03*sin(2*PI*(200+19800*mod(t,10)/10)*t)+0.25*(lt(mod(t,0.5),0.004))*sin(2*PI*2500*t)|0.20*sin(2*PI*(330+3*sin(2*PI*4*t))*t)+0.10*sin(2*PI*660.3*t)+0.06*sin(2*PI*1980*t)+0.04*sin(2*PI*5280*t)+0.03*sin(2*PI*(200+19800*mod(t+5,10)/10)*t)+0.25*(lt(mod(t+0.25,0.5),0.004))*sin(2*PI*3100*t)':s=${rate}:d=${secs}[m];anoisesrc=color=pink:amplitude=0.06:sample_rate=${rate}:d=${secs},aformat=channel_layouts=stereo[n];[m][n]amix=inputs=2:normalize=0`
const durations = [10, 600, ...(args.includes('--long') ? [10800] : [])]
const sources = []
for (const secs of durations) {
  for (const rate of secs === 10 ? [44100, 48000] : [48000]) {
    const wav = path.join(src, `music-${rate}-${secs}s.wav`)
    if (!fs.existsSync(wav)) {
      const r = ff(['-filter_complex', music(rate, secs), '-c:a', 'pcm_s16le', wav], 60 * 60_000)
      if (r.status !== 0) throw new Error('source generation failed: ' + r.stderr)
    }
    const variants = [
      ['pcm', 'wav', ['-c:a', 'pcm_s16le']],
      ['aac256', 'm4a', ['-c:a', 'aac', '-b:a', '256k']],
      ['opus160', 'opus', ['-c:a', 'libopus', '-b:a', '160k']],
      ['vorbis5', 'ogg', ['-c:a', 'libvorbis', '-q:a', '5']],
      ['mp3320', 'mp3', ['-c:a', 'libmp3lame', '-b:a', '320k']],
      ['flac', 'flac', ['-c:a', 'flac']],
    ]
    if (secs === 10) {
      variants.push(['ac3-51', 'ac3', ['-af', 'pan=5.1|FL=FL|FR=FR|FC=0.5*FL+0.5*FR|LFE=0.2*FL|BL=0.7*FL|BR=0.7*FR', '-c:a', 'ac3', '-b:a', '448k']])
      variants.push(['aac-mono', 'm4a', ['-ac', '1', '-c:a', 'aac', '-b:a', '128k']])
    }
    for (const [tag, ext, a] of variants) {
      const f = path.join(src, `music-${rate}-${secs}s.${tag}.${ext}`)
      if (tag !== 'pcm' && !fs.existsSync(f)) {
        const r = ff(['-i', wav, ...a, f], 60 * 60_000)
        if (r.status !== 0) {
          sources.push({ tag, secs, rate, file: f, error: r.stderr.trim().split('\n').pop() })
          continue
        }
      }
      sources.push({ tag, secs, rate, file: tag === 'pcm' ? wav : f, reference: wav })
    }
  }
}

// ── candidates ─────────────────────────────────────────────────────────────
const candidates = [
  { id: 'lame-v0', encoder: 'libmp3lame', args: ['-c:a', 'libmp3lame', '-q:a', '0'], preset: 'High' },
  { id: 'lame-v2', encoder: 'libmp3lame', args: ['-c:a', 'libmp3lame', '-q:a', '2'], preset: 'Standard' },
  { id: 'lame-cbr128', encoder: 'libmp3lame', args: ['-c:a', 'libmp3lame', '-b:a', '128k'], preset: 'Compact' },
  { id: 'lame-cbr320', encoder: 'libmp3lame', args: ['-c:a', 'libmp3lame', '-b:a', '320k'] },
  { id: 'mf-cbr128', encoder: 'mp3_mf', args: ['-c:a', 'mp3_mf', '-b:a', '128k'] },
  { id: 'mf-cbr192', encoder: 'mp3_mf', args: ['-c:a', 'mp3_mf', '-b:a', '192k'] },
  { id: 'mf-cbr320', encoder: 'mp3_mf', args: ['-c:a', 'mp3_mf', '-b:a', '320k'] },
].filter((c) => new RegExp(`^ A\\S*\\s+${c.encoder}\\s`, 'm').test(encoders))

// ── measures ───────────────────────────────────────────────────────────────
function pcmBuf(file, rate, maxSecs) {
  if (Date.now() - started > CAP_MS) throw new Error('cap')
  const r = spawnSync(FF, ['-nostdin', '-hide_banner', '-v', 'error', '-i', file, '-t', String(maxSecs), '-ac', '2', '-ar', String(rate), '-f', 'f32le', '-'], { maxBuffer: 1 << 30, windowsHide: true })
  return r.status === 0 ? new Float32Array(r.stdout.buffer, r.stdout.byteOffset, Math.floor(r.stdout.length / 4)) : null
}
/** SNR (dB) of `test` against `ref` after finding the encoder delay (0..4096 samples). */
function alignedSnr(ref, test) {
  const ch = 2
  const window = Math.min(ref.length / ch, 48000) | 0
  let best = 0
  let bestCorr = -Infinity
  for (let d = 0; d <= 4096; d += 1) {
    let c = 0
    for (let i = 0; i < window; i += 7) c += ref[i * ch] * (test[(i + d) * ch] || 0)
    if (c > bestCorr) {
      bestCorr = c
      best = d
    }
  }
  let sig = 0
  let noise = 0
  const n = Math.min(ref.length / ch, test.length / ch - best) | 0
  for (let i = 0; i < n; i++) {
    for (let k = 0; k < ch; k++) {
      const r = ref[i * ch + k]
      const e = r - test[(i + best) * ch + k]
      sig += r * r
      noise += e * e
    }
  }
  return { delay: best, snr_db: noise > 0 ? 10 * Math.log10(sig / noise) : Infinity }
}
function hfLevel(file) {
  const r = run(FF, ['-nostdin', '-hide_banner', '-i', file, '-t', '60', '-af', 'highpass=f=16000,highpass=f=16000,astats=metadata=0:measure_overall=RMS_level', '-f', 'null', '-'])
  const m = /RMS level dB:\s*(-?[\d.]+|-inf)/g
  let v
  let last = null
  while ((v = m.exec(r.stderr))) last = v[1]
  return last === null || last === '-inf' ? -200 : Number(last)
}
function probeDuration(file) {
  const r = run(FP, ['-v', 'error', '-show_entries', 'format=duration:stream=codec_name,sample_rate,channels', '-of', 'json', file])
  try {
    return JSON.parse(r.stdout)
  } catch (_) {
    return null
  }
}

const results = []
const hfCache = new Map()
for (const s of sources) {
  if (s.error) {
    results.push({ source: s.tag, secs: s.secs, rate: s.rate, status: 'SOURCE-FAILED', error: s.error })
    continue
  }
  for (const c of candidates) {
    const o = path.join(enc, `${path.basename(s.file)}.${c.id}.mp3`)
    try {
      fs.rmSync(o, { force: true })
      const t0 = process.hrtime.bigint()
      const r = ff(['-benchmark', '-i', s.file, '-vn', '-map', '0:a:0', ...(s.tag === 'ac3-51' || s.tag === 'aac-mono' ? ['-ac', '2'] : []), ...c.args, '-f', 'mp3', o], 30 * 60_000)
      const wall = Number(process.hrtime.bigint() - t0) / 1e9
      const row = { source: s.tag, secs: s.secs, rate: s.rate, candidate: c.id, encoder: c.encoder, preset: c.preset || null, wall_s: +wall.toFixed(3), x_realtime: +(s.secs / wall).toFixed(1) }
      if (r.status !== 0) {
        results.push({ ...row, status: 'ENCODE-FAILED', error: r.stderr.trim().split('\n').pop() })
        continue
      }
      const bm = /utime=([\d.]+)s stime=([\d.]+)s rtime=([\d.]+)s/.exec(r.stderr)
      const rss = /maxrss=(\d+)KiB/.exec(r.stderr)
      row.cpu_s = bm ? +(Number(bm[1]) + Number(bm[2])).toFixed(3) : null
      row.peak_mem_mib = rss ? +(Number(rss[1]) / 1024).toFixed(1) : null
      row.bytes = fs.statSync(o).size
      row.kbps = Math.round((row.bytes * 8) / s.secs / 1000)
      const p = probeDuration(o)
      row.ffprobe_codec = p?.streams?.[0]?.codec_name ?? null
      row.duration_error_s = p ? +(Number(p.format.duration) - s.secs).toFixed(3) : null
      const sc = spawnSync(scan, [o], { encoding: 'utf8', windowsHide: true })
      const line = JSON.parse(sc.stdout.trim().split('\n')[0] || '{}')
      row.frame_scan_ok = !!line.ok
      row.frame_scan = line.ok ? { frames: line.report.frames, version: line.report.version, rate: line.report.sample_rate, channels: line.report.channels, kbps_range: line.report.bitrate_range_kbps, xing: line.report.xing } : line.error
      const d = run(FF, ['-nostdin', '-hide_banner', '-v', 'error', '-xerror', '-i', o, '-f', 'null', '-'], 30 * 60_000)
      row.full_decode_ok = d.status === 0 && d.stderr.trim() === ''
      if (s.secs <= 600) {
        const secsForSnr = Math.min(s.secs, 60)
        const ref = pcmBuf(s.reference, s.rate, secsForSnr)
        const test = pcmBuf(o, s.rate, secsForSnr + 1)
        if (ref && test && s.tag !== 'ac3-51' && s.tag !== 'aac-mono') {
          const a = alignedSnr(ref, test)
          row.snr_db_vs_pcm = +a.snr_db.toFixed(2)
          row.delay_samples = a.delay
        }
        if (!hfCache.has(s.reference)) hfCache.set(s.reference, hfLevel(s.reference))
        row.hf_above16k_db = +(hfLevel(o) - hfCache.get(s.reference)).toFixed(2)
      }
      row.status = row.ffprobe_codec === 'mp3' && row.frame_scan_ok && row.full_decode_ok && Math.abs(row.duration_error_s) < 0.2 ? 'PASS' : 'FAIL'
      results.push(row)
      fs.rmSync(o, { force: true })
    } catch (e) {
      results.push({ source: s.tag, secs: s.secs, rate: s.rate, candidate: c.id, status: 'NOT-RUN', error: String(e.message) })
    }
  }
}

const report = { ffmpeg: version, ffmpeg_dir: ffdir, started: new Date(started).toISOString(), finished: new Date().toISOString(), candidates, results }
fs.writeFileSync(path.join(out, 'bench-mp3.json'), JSON.stringify(report, null, 2))
// Summary per candidate over the 10-minute sources (throughput) and 10 s sources (fidelity).
const rows = []
for (const c of candidates) {
  const mine = results.filter((r) => r.candidate === c.id)
  const pass = mine.filter((r) => r.status === 'PASS').length
  const long = mine.filter((r) => r.secs === 600 && r.status === 'PASS')
  const avg = (xs) => (xs.length ? xs.reduce((a, b) => a + b, 0) / xs.length : NaN)
  rows.push(
    `| ${c.id} | ${pass}/${mine.length} | ${avg(long.map((r) => r.x_realtime)).toFixed(0)}× | ${avg(long.map((r) => r.cpu_s)).toFixed(1)} | ${Math.max(0, ...mine.map((r) => r.peak_mem_mib || 0)).toFixed(0)} | ${avg(mine.filter((r) => r.source === 'pcm' && r.secs === 10).map((r) => r.kbps)).toFixed(0)} | ${avg(mine.filter((r) => r.source === 'pcm' && r.secs === 10).map((r) => r.snr_db_vs_pcm)).toFixed(1)} | ${avg(mine.filter((r) => r.source === 'pcm' && r.secs === 10).map((r) => r.hf_above16k_db)).toFixed(1)} |`,
  )
}
const md = [
  `# MP3 benchmark — ${version}`,
  '',
  `${report.started} → ${report.finished}. Synthetic sources (no copyrighted audio). Fidelity columns are objective proxies, not perceptual scores.`,
  '',
  '| Candidate | Valid outputs | Speed (10 min, ×realtime) | CPU s (10 min) | Peak MiB | kbit/s (PCM 10 s) | SNR dB vs PCM | >16 kHz energy vs source dB |',
  '|---|---|---|---|---|---|---|---|',
  ...rows,
  '',
  `Failures: ${results.filter((r) => r.status !== 'PASS').length}`,
  ...results.filter((r) => r.status !== 'PASS').map((r) => `- ${r.status} ${r.candidate} ← ${r.source} ${r.secs}s ${r.rate}: ${r.error || JSON.stringify(r.frame_scan)}`),
].join('\n')
fs.writeFileSync(path.join(out, 'bench-mp3.md'), md)
console.log(md)
