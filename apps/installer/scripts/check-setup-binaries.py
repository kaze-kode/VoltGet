# SPDX-License-Identifier: AGPL-3.0-only
"""Prove what VoltGet Setup ships carries no build-machine traces.

    python apps/installer/scripts/check-setup-binaries.py <file> [<file> ...]

The rules of scripts/check-release-binaries.py (the earlier product name,
this checkout's path, the profile path and user name in a path, cargo's and
rustup's homes; ASCII and UTF-16, long and 8.3 spellings), applied to the
files given: build-setup.mjs passes every staged file and the setup itself.
Exit 1 on any finding.
"""

import importlib.util
import os
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__)))))
spec = importlib.util.spec_from_file_location('check_release_binaries', os.path.join(ROOT, 'scripts', 'check-release-binaries.py'))
rules = importlib.util.module_from_spec(spec)
spec.loader.exec_module(rules)


# The programs that run elevated from wherever they were saved (SEC-07).
ELEVATED = ('voltget-setup', 'uninstall')
dependent_load_flags = rules.dependent_load_flags


def system32_only(name):
    """Whether `name` must load DLLs from System32 only: the elevated setup
    and uninstaller (SEC-07), and the app's three programs in the install
    folder (rules.SYSTEM32_ONLY; audit run 3, F4). Not media\\ffmpeg's
    ffmpeg.exe, whose libraries sit beside it."""
    base = os.path.basename(name).lower()
    return base.endswith('.exe') and (base.startswith(ELEVATED) or base in rules.SYSTEM32_ONLY)


def elevated_dll_search(name, data):
    """1 when a program that must load DLLs from System32 only may load one
    from its own folder."""
    if not system32_only(name):
        return 0
    return rules.system32_dll_search(os.path.basename(name), data)


def main(paths):
    if not paths:
        print(__doc__)
        return 2
    findings = 0
    print('Forbidden strings (earlier product name, build-machine paths):')
    for p in paths:
        with open(p, 'rb') as f:
            findings += rules.scan(os.path.basename(p), f.read())
    print('Setup, uninstaller (SEC-07) and VoltGet\'s programs (F4) load DLLs from System32 only:')
    for p in paths:
        with open(p, 'rb') as f:
            findings += elevated_dll_search(p, f.read())
    print('ASLR, DEP and Control Flow Guard:')
    for p in paths:
        if system32_only(p):
            with open(p, 'rb') as f:
                findings += rules.mitigations(os.path.basename(p), f.read())
    print('\n%d finding(s)' % findings)
    return 1 if findings else 0


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
