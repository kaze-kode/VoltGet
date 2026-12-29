#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Run cross-built Rust test programs inside the VM (this file runs there).

A test program built on Windows has Windows paths compiled in (CARGO_MANIFEST_DIR, CARGO_BIN_EXE_*). On Linux such a
path is a relative file name, so each crate folder gets links under exactly those names: the tests then find their
fixtures and the binaries they start. Usage:
  vmrun.py <target-name> <crate> <test-program-prefix|ALL> [timeout-seconds] [-- test args]
Prints one line per program: name, passed/failed/ignored, seconds; full output in ~/out/<target>/<program>.log.
"""
import mmap, os, re, subprocess, sys, time
home = os.path.expanduser('~'); wt = f'{home}/wt'
target, crate, which = sys.argv[1], sys.argv[2], sys.argv[3]
rest = sys.argv[4:]; extra = []
if '--' in rest: i = rest.index('--'); extra = rest[i+1:]; rest = rest[:i]
timeout = int(rest[0]) if rest else 1800
tdir = f'{home}/t/{target}'; cwd = f'{wt}/crates/{crate}' if os.path.isdir(f'{wt}/crates/{crate}') else f'{wt}/{crate}'
out = f'{home}/out/{target}'; os.makedirs(out, exist_ok=True)
BS = chr(92)
# Where the cross-build ran (the Windows paths compiled into the test programs): passed in, never assumed.
WIN_WT = os.environ['VG_BUILD_WORKTREE']        # e.g. the Windows worktree path, with backslashes
WIN_TARGET_ROOT = os.environ['VG_BUILD_TARGET_ROOT']  # e.g. the cargo target root, with forward slashes
def link(name, to):
    p = os.path.join(cwd, name)
    os.makedirs(os.path.dirname(p), exist_ok=True)
    if not os.path.islink(p): os.symlink(to, p)
link(WIN_WT, wt)
for c in os.listdir(f'{wt}/crates'): link(WIN_WT + BS + 'crates' + BS + c, f'{wt}/crates/{c}')
link(WIN_WT + BS + 'apps' + BS + 'slint-native', f'{wt}/apps/slint-native')
for b in os.listdir(tdir):
    if os.path.isfile(f'{tdir}/{b}'):
        link(WIN_TARGET_ROOT + '/' + target + BS + 'x86_64-unknown-linux-gnu' + BS + 'debug' + BS + b, f'{tdir}/{b}')
        link(WIN_TARGET_ROOT + '/' + target + BS + 'x86_64-unknown-linux-gnu' + BS + 'release' + BS + b, f'{tdir}/{b}')
progs = sorted(p for p in os.listdir(f'{tdir}/deps') if which == 'ALL' or re.fullmatch(re.escape(which) + r'-[0-9a-f]{16}', p))
# A crate's own program and its unit tests are built under one name: only the one with the test harness is run.
def is_tests(p):
    with open(f'{tdir}/deps/{p}', 'rb') as f, mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_READ) as m: return m.find(b'test result: ') >= 0
progs = [p for p in progs if is_tests(p)]
# several builds leave several programs of one name: the newest is the one to run
newest = {}
for p in progs:
    k = p[:-17]
    if k not in newest or os.path.getmtime(f'{tdir}/deps/{p}') > os.path.getmtime(f'{tdir}/deps/{newest[k]}'): newest[k] = p
progs = sorted(newest.values())
if not progs: print(f'NO PROGRAM {which} in {tdir}/deps'); sys.exit(2)
env = dict(os.environ, RUST_BACKTRACE='1', RUST_MIN_STACK='33554432', XDG_RUNTIME_DIR=os.environ.get('XDG_RUNTIME_DIR') or f'/run/user/{os.getuid()}')
bad = 0
for p in progs:
    t0 = time.time(); log = f'{out}/{p}.log'
    try:
        r = subprocess.run([f'{tdir}/deps/{p}', *extra], cwd=cwd, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=timeout)
        text, rc = r.stdout.decode('utf-8', 'replace'), r.returncode
    except subprocess.TimeoutExpired as e:
        text, rc = (e.stdout or b'').decode('utf-8', 'replace') + f'\nTIMEOUT after {timeout}s\n', 124
    open(log, 'w').write(text)
    m = re.findall(r'test result: (\w+)\. (\d+) passed; (\d+) failed; (\d+) ignored', text)
    summary = ' '.join(f'{a}:{b}p/{c}f/{d}i' for a, b, c, d in m) or 'NO RESULT'
    failed = [l.split()[1] for l in text.splitlines() if l.startswith('test ') and l.rstrip().endswith('FAILED')]
    print(f'{p[:-17]:44s} rc={rc:<3d} {summary:28s} {time.time()-t0:6.1f}s {" ".join(failed[:12])}', flush=True)
    bad += rc != 0
sys.exit(1 if bad else 0)
