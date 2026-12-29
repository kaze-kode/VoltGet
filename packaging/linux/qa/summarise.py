#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
# In the VM: vmsum.py <run-all.txt> — totals of a run, and its not-passing programs.
import re, sys
P = F = I = ok = bad = 0; lines = []
for l in open(sys.argv[1]):
    m = re.match(r'(\S+)\s+rc=(-?\d+)\s+(.*)', l)
    if not m: continue
    rc = int(m.group(2)); res = re.findall(r'(\d+)p/(\d+)f/(\d+)i', m.group(3))
    for p, f, i in res: P += int(p); F += int(f); I += int(i)
    if rc == 0: ok += 1
    else: bad += 1; lines.append(f'{m.group(1)} rc={rc} ' + ' '.join(f'{p}p/{f}f' for p, f, i in res) + ('' if res else ' (no result: aborted or timed out)'))
print(f'programs: {ok} passed, {bad} not; tests: {P} passed, {F} failed, {I} ignored')
if len(sys.argv) > 2: print('\n'.join(lines))
