# SPDX-License-Identifier: AGPL-3.0-only
"""Round 93: the compatibility matrix as a Markdown table.

    python -I table.py <cases.detect.json> <matrix.jsonl> [idm.json] > MATRIX.md

`cases.detect.json` is capture.mjs's report (what the extension detected in
real Chrome, and how fast); `matrix.jsonl` is media_matrix.rs's (what the
Core made of it, and the download). `idm.json`, when given, is the owner's
IDM run: {"<case name>": {"detects": true, "downloads": true, "detect_ms": .., "first_byte_ms": .., "quality": "..", "mbps": ..}}.
Without it the IDM columns say "not run" (live IDM runs need the owner's
"PC ready"). Nothing is guessed.
"""
import json
import sys


def load_jsonl(p):
    rows = {}
    for line in open(p, encoding='utf-8'):
        line = line.strip()
        if not line:
            continue
        r = json.loads(line)
        if 'name' in r:
            rows[r['name']] = r
    return rows


def yn(v):
    return 'YES' if v is True else 'NO' if v is False else '—'


def ms(v):
    return f'{v / 1000:.2f} s' if isinstance(v, (int, float)) else '—'


def main():
    sys.stdout.reconfigure(encoding='utf-8')
    detect = {r['name']: r for r in json.load(open(sys.argv[1], encoding='utf-8'))}
    core = load_jsonl(sys.argv[2])
    idm = json.load(open(sys.argv[3], encoding='utf-8')) if len(sys.argv) > 3 else {}
    print('| Case | IDM detects | VoltGet detects | IDM downloads | VoltGet downloads | Detect (browser) | Analysis | First byte | Quality (best / offered) | Throughput | Engine | Root cause / note |')
    print('|---|---|---|---|---|---|---|---|---|---|---|---|')
    for name, d in detect.items():
        c = core.get(name, {})
        dl = c.get('download') or {}
        i = idm.get(name)
        detected = bool(d.get('detected')) or c.get('state') in ('ready', 'live', 'protected')
        state = c.get('state')
        ok = dl.get('state') == 'completed'
        heights = [h for h in (c.get('heights') or []) if h]
        quality = f"{c.get('recommended') or '—'} / {len(c.get('heights') or [])}" if state in ('ready', 'live') else (state or '—')
        running = dl and not ok and not dl.get('error')
        mbps = f"{dl['throughput_mbps']:.1f} Mbit/s" if isinstance(dl.get('throughput_mbps'), (int, float)) and (ok or running) and (dl.get('useful_bytes') or 0) > 1_000_000 else '—'
        note = c.get('reason') or dl.get('error') or d.get('error') or ''
        if isinstance(note, dict):
            note = note.get('message') or json.dumps(note)
        print('| ' + ' | '.join([
            name,
            yn(i.get('detects')) if i else 'not run',
            yn(detected),
            yn(i.get('downloads')) if i else 'not run',
            (yn(ok) if ok or dl.get('error') else f"running at cap ({dl.get('state')})") if dl else ('not tried' if state else '—'),
            ms(d.get('detect_ms')),
            ms(c.get('analyze_ms')),
            ms(dl.get('first_byte_ms')),
            quality + (f" (max {max(heights)}p)" if heights else ''),
            mbps,
            c.get('engine') or '—',
            str(note).replace('|', '/')[:160],
        ]) + ' |')


if __name__ == '__main__':
    main()
