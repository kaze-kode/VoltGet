#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
# In the VM: vmtriage2.py <logs-dir-name> <run-all.txt> — the failed tests of the programs that run did not pass,
# (newest logs only: vmtriage3) each with the first line of its panic and a rough class. Prints class totals, then "class|program|test|message".
import os, re, sys, collections
d = os.path.expanduser(f'~/out/{sys.argv[1]}')
bad = [l.split()[0] for l in open(os.path.expanduser(sys.argv[2])) if ' rc=' in l and ' rc=0 ' not in l]
RULES = [
 ('helpers', r'REQUIRED HELPER MISSING'),
 ('zone-mark', r'mark of the web|marked|the archive.s mark|marks_checked|Zone\.Identifier'),
 ('windows-only', r'Windows sign-in|guarded: false|another program opened the part|writers are shut out|netstat|certificate|handshake stalled|as windows answers'),
 ('cross-build', r'by its full path|No such file or directory|is not there'),
 ('windows-path-input', r'[A-Z]:\\|[A-Z]:/|r"C:'),
 ('kernel-buffers', r'sent \d+|bytes sent past|fetched twice|received|far more than was sent|only what was not kept|credited once|bytes in the first'),
 ('timing', r'\d+(\.\d+)? ?m?s\b|took|stall|x one|never |did not finish|after \d+ ms'),
]
rows = []
for prog in bad:
    # Only this program's newest log: older builds leave logs under other hashes.
    logs = [f for f in os.listdir(d) if re.fullmatch(re.escape(prog) + r'-[0-9a-f]{16}\.log', f)]
    newest = max((os.path.getmtime(os.path.join(d, f)) for f in logs), default=0)
    for f in sorted(logs):
        if newest - os.path.getmtime(os.path.join(d, f)) > 7200: continue
        t = open(os.path.join(d, f), errors='replace').read()
        failed = set(re.findall(r'^    ([A-Za-z0-9_:]+)$', t, re.M))
        for name in sorted(failed):
            m = re.search(r"thread '" + re.escape(name) + r"' \(\d+\) panicked at ([^\n]+)\n([^\n]*)(\n[^\n]*)?", t)
            msg = ''
            if m:
                msg = m.group(2)
                if msg.startswith('assertion') and m.group(3): msg += ' | ' + m.group(3).strip()
            cls = next((c for c, pat in RULES if re.search(pat, msg + ' ' + name, re.I)), 'unexplained')
            rows.append((cls, prog, name, msg))
c = collections.Counter(r[0] for r in rows)
print('total', len(rows), dict(c))
for r in sorted(rows): print('|'.join((r[0], r[1], r[2][-75:], r[3][:150])))
