# SPDX-License-Identifier: AGPL-3.0-only
"""Prove what a release build ships carries no build-machine traces.

    python scripts/check-release-binaries.py [--no-inspect]
    python scripts/check-release-binaries.py --files <exe>...

`--files`: the same string, runtime and VERSIONINFO checks on executables
built some other way (the native app's
apps/slint-native/scripts/release-build.mjs), each named as it ships; and
that VoltGet.exe, voltget-cli.exe and voltget-nm-host.exe take their static
imports from System32 only (DependentLoadFlags 0x800).

Run after `npm run tauri:build` (apps/desktop). Checks every VoltGet-owned
file the installer ships:

  VoltGet.exe, voltget-cli.exe, voltget-nm-host.exe   the staged binaries
  VoltGet_<version>_x64-setup.exe                      the setup stub, and
                                                       its LZMA payload,
                                                       decompressed here
  an uncompressed build of the same installer.nsi      so the uninstaller and
                                                       every embedded file are
                                                       read as plain bytes

for, as ASCII and as UTF-16:

  * the earlier product name, in any case;
  * this checkout's absolute path, the user's profile path and user name in a
    path, and cargo's and rustup's homes — what a build without source-path
    remapping (apps/desktop/scripts/release-flags.mjs) leaves behind, in
    their long and their 8.3 spelling.

Also checks that no executable imports a Visual C++ runtime DLL (MSVCP140,
VCRUNTIME140, ...): VoltGet links that runtime statically (.cargo/config.toml),
so a clean Windows needs no Redistributable. The Universal CRT
(api-ms-win-crt-*, ucrtbase) is part of Windows 10 and later and is allowed.

Prints each executable's Windows VERSIONINFO. Exit 1 on any finding.
Needs only Python's standard library (and PowerShell for VERSIONINFO).
Honours CARGO_TARGET_DIR, as cargo and Tauri do.
"""

import glob
import lzma
import os
import re
import subprocess
import sys
import tempfile

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
SHELL = os.path.join(ROOT, 'apps', 'desktop', 'src-tauri')
# Where cargo put the shell's build: CARGO_TARGET_DIR (relative to the shell's
# folder, as cargo reads it there) or the shell's own target folder.
TARGET = os.path.join(SHELL, os.environ.get('CARGO_TARGET_DIR') or 'target')
BS = chr(92)


def product_version():
    text = open(os.path.join(ROOT, 'Cargo.toml'), encoding='utf-8').read()
    table = text[text.index('[workspace.package]'):]
    return re.search(r'^version\s*=\s*"([^"]+)"', table, re.M).group(1)


def short_path(path):
    """The 8.3 spelling of `path` (C:\\Users\\me\\CARGO~1), or `path` itself."""
    if os.name != 'nt':
        return path
    import ctypes
    buf = ctypes.create_unicode_buffer(1024)
    n = ctypes.windll.kernel32.GetShortPathNameW(path, buf, len(buf))
    return buf.value if 0 < n < len(buf) else path


def needles():
    """(label, text) pairs; matched case-insensitively as UTF-8 and UTF-16LE."""
    home = os.path.expanduser('~')
    user = os.environ.get('USERNAME') or os.path.basename(home)
    cargo = os.environ.get('CARGO_HOME') or os.path.join(home, '.cargo')
    rustup = os.environ.get('RUSTUP_HOME') or os.path.join(home, '.rustup')
    out = [('earlier product name', 'khat' + 'fa')]
    paths = [('checkout path', ROOT), ('profile path', home), ('cargo home', cargo), ('rustup home', rustup)]
    # A target folder outside the checkout (release-build.mjs passes it) and
    # the static libtorrent tree: build-machine paths of their own.
    for label, name in (('target folder', 'VOLTGET_RELEASE_TARGET_DIR'), ('libtorrent root', 'VOLTGET_LIBTORRENT_ROOT')):
        if os.environ.get(name):
            paths.append((label, os.environ[name]))
    for label, path in paths:
        # Both spellings: a build script may compile from the 8.3 form
        # (aws-lc-sys does, to stay under MAX_PATH).
        for p in dict.fromkeys([os.path.normpath(path), short_path(os.path.normpath(path))]):
            out.append((label, p))
            out.append((label, p.replace(BS, '/')))
            out.append((label, p.replace(BS, BS + BS)))
    for form in (BS + 'Users' + BS + user + BS, '/Users/' + user + '/', BS + BS + 'Users' + BS + BS + user):
        out.append(('user name in a path', form))
    return out


NEEDLES = needles()


def scan(label, data):
    low = data.lower()
    found = []
    for what, text in NEEDLES:
        for enc in ('utf-8', 'utf-16-le'):
            n = text.lower().encode(enc)
            i = low.find(n)
            if i >= 0:
                found.append((what, low.count(n), data[max(0, i - 24): i + len(n) + 40]))
    status = 'clean' if not found else 'FOUND %d kind(s)' % len(found)
    print('  %-58s %10d bytes  %s' % (label, len(data), status))
    for what, count, sample in found:
        print('      %-22s x%-6d %r' % (what, count, sample[:110]))
    return len(found)


def nsis_payload(setup):
    """Decompress a solid-LZMA NSIS installer's data block (what Tauri builds)."""
    data = open(setup, 'rb').read()
    magic = bytes.fromhex('efbeadde') + b'NullsoftInst'
    at = data.find(magic)
    if at < 4:
        raise ValueError('no NSIS first header')
    start = at - 4 + 28
    props, dict_size = data[start], int.from_bytes(data[start + 1:start + 5], 'little')
    if props != 0x5D:
        raise ValueError('not a solid LZMA installer (props %#x)' % props)
    lc, rem = props % 9, props // 9
    lp, pb = rem % 5, rem // 5
    dec = lzma.LZMADecompressor(lzma.FORMAT_RAW, filters=[{'id': lzma.FILTER_LZMA1, 'dict_size': dict_size, 'lc': lc, 'lp': lp, 'pb': pb}])
    out = []
    chunk = data[start + 5:]
    try:
        out.append(dec.decompress(chunk))
    except lzma.LZMAError:
        pass  # trailing bytes after the stream end (e.g. a signature)
    return data[:start], b''.join(out)


def uncompressed_inspection_build():
    """Rebuild the generated installer.nsi with compression off; return its bytes."""
    nsi_dir = os.path.join(TARGET, 'release', 'nsis', 'x64')
    nsi = os.path.join(nsi_dir, 'installer.nsi')
    makensis = os.path.join(os.environ.get('LOCALAPPDATA', ''), 'tauri', 'NSIS', 'makensis.exe')
    if not (os.path.isfile(nsi) and os.path.isfile(makensis)):
        return None
    text = open(nsi, 'rb').read().decode('utf-8-sig')
    text = re.sub(r'SetCompressor /SOLID "lzma"', 'SetCompress off', text, count=1)
    fd, out = tempfile.mkstemp(suffix='.exe', prefix='voltget-inspect-')
    os.close(fd)
    text = re.sub(r'!define OUTFILE "[^"]*"', lambda m: '!define OUTFILE "%s"' % out, text, count=1)
    probe = os.path.join(nsi_dir, 'inspect-uncompressed.nsi')
    open(probe, 'wb').write(('﻿' + text).encode('utf-8'))
    try:
        r = subprocess.run([makensis, '-V1', probe], capture_output=True, text=True)
        if r.returncode != 0:
            print(r.stdout[-2000:], r.stderr[-2000:])
            raise RuntimeError('the inspection build failed')
        return open(out, 'rb').read()
    finally:
        os.remove(probe)
        if os.path.exists(out):
            os.remove(out)


# DLLs of the Visual C++ runtime that a clean Windows does not have.
VC_RUNTIME = re.compile(r'^(msvcp\d|vcruntime\d|msvcr\d|concrt\d|vcomp\d|vccorlib\d|ucrtbased)', re.I)


def pe_imports(path):
    """The DLL names a PE file imports, delay-loaded ones included."""
    data = open(path, 'rb').read()
    u16 = lambda o: int.from_bytes(data[o:o + 2], 'little')
    u32 = lambda o: int.from_bytes(data[o:o + 4], 'little')
    pe = u32(0x3C)
    if data[pe:pe + 4] != b'PE\0\0':
        raise ValueError('%s is not a PE file' % path)
    sections, opt_size = u16(pe + 6), u16(pe + 20)
    opt = pe + 24
    dirs = opt + (112 if u16(opt) == 0x20B else 96)
    table = [(u32(o + 12), max(u32(o + 8), u32(o + 16)), u32(o + 20))
             for o in (opt + opt_size + 40 * i for i in range(sections))]

    def offset(rva):
        for va, size, raw in table:
            if va <= rva < va + size:
                return rva - va + raw
        raise ValueError('RVA %#x outside every section' % rva)

    def name(rva):
        o = offset(rva)
        return data[o:data.index(b'\0', o)].decode('ascii', 'replace')

    out = []
    for entry, stride, name_at in ((1, 20, 12), (13, 32, 4)):
        rva = u32(dirs + 8 * entry)
        if not rva:
            continue
        o = offset(rva)
        while any(data[o:o + stride]):
            out.append(name(u32(o + name_at)))
            o += stride
    return out


LOAD_LIBRARY_SEARCH_SYSTEM32 = 0x800
# What ships in the install folder and loads no DLL from beside itself: its
# static imports come from System32 only (/DEPENDENTLOADFLAG:0x800 in each
# build.rs; audit run 3, F4). FFmpeg's libraries sit beside ffmpeg.exe in
# media\ffmpeg, never beside these.
SYSTEM32_ONLY = ('voltget.exe', 'voltget-cli.exe', 'voltget-nm-host.exe')


def load_configuration(data):
    """(the u16 at 0x4E, the u32 at 0x90) of a PE32+ file's load
    configuration: its DependentLoadFlags and its GuardFlags (0 when the
    structure ends before them). None when it has no load configuration."""
    u16 = lambda o: int.from_bytes(data[o:o + 2], 'little')
    u32 = lambda o: int.from_bytes(data[o:o + 4], 'little')
    pe = u32(0x3C)
    if data[pe:pe + 4] != b'PE\0\0':
        raise ValueError('not a PE file')
    sections, opt_size = u16(pe + 6), u16(pe + 20)
    opt = pe + 24
    if u16(opt) != 0x20B:
        raise ValueError('not a 64-bit PE file')
    rva, size = u32(opt + 112 + 8 * 10), u32(opt + 112 + 8 * 10 + 4)
    if not rva or size < 0x50:
        return None
    for o in (opt + opt_size + 40 * i for i in range(sections)):
        va, vsize, raw = u32(o + 12), max(u32(o + 8), u32(o + 16)), u32(o + 20)
        if va <= rva < va + vsize:
            at = rva - va + raw
            return u16(at + 0x4E), u32(at + 0x90) if size >= 0x94 else 0
    return None


def dependent_load_flags(data):
    """A PE32+ file's DependentLoadFlags, or None without a load
    configuration."""
    found = load_configuration(data)
    return None if found is None else found[0]


# DllCharacteristics: what Windows does for a program only when its header asks.
MITIGATIONS = (('64-bit ASLR', 0x20), ('ASLR', 0x40), ('DEP', 0x100), ('CFG', 0x4000))
GUARD_CF_INSTRUMENTED, GUARD_CF_FUNCTION_TABLE_PRESENT = 0x100, 0x400


def missing_mitigations(data):
    """The protections a PE32+ program does not ask Windows for. CFG counts
    only when its calls are checked and the list of functions is there."""
    opt = int.from_bytes(data[0x3C:0x40], 'little') + 24
    asks = int.from_bytes(data[opt + 70:opt + 72], 'little')
    gone = [name for name, bit in MITIGATIONS if not asks & bit]
    found = load_configuration(data)
    both = GUARD_CF_INSTRUMENTED | GUARD_CF_FUNCTION_TABLE_PRESENT
    if 'CFG' not in gone and (found is None or found[1] & both != both):
        gone.append('CFG (asked for, but its calls are not checked)')
    return gone


def mitigations(label, data):
    """1 when a program of VoltGet's own lacks one of them."""
    gone = missing_mitigations(data)
    print('  %-58s %s' % (label, 'ok' if not gone else 'MISSING ' + ', '.join(gone)))
    return 1 if gone else 0


def system32_dll_search(label, data):
    """1 when an executable that must load DLLs from System32 only may take
    one from its own folder."""
    flags = dependent_load_flags(data)
    ok = flags is not None and flags & LOAD_LIBRARY_SEARCH_SYSTEM32
    print('  %-58s DependentLoadFlags %s %s' % (label, 'none' if flags is None else '%#x' % flags, 'ok' if ok else 'MISSING System32-only'))
    return 0 if ok else 1


def app_dll_search(path, ships_as=None):
    """system32_dll_search for VoltGet.exe, voltget-cli.exe and
    voltget-nm-host.exe (by the name each ships as); 0 for anything else."""
    if (ships_as or os.path.basename(path)).lower() not in SYSTEM32_ONLY:
        return 0
    with open(path, 'rb') as f:
        return system32_dll_search(ships_as or os.path.basename(path), f.read())


def vc_runtime_imports(path):
    found = [d for d in pe_imports(path) if VC_RUNTIME.match(d)]
    print('  %-58s %s' % (os.path.basename(path), 'none' if not found else 'IMPORTS ' + ', '.join(found)))
    return len(found)


def version_info(path):
    fields = ['CompanyName', 'ProductName', 'FileDescription', 'FileVersion', 'ProductVersion', 'InternalName', 'OriginalFilename', 'LegalCopyright']
    ps = "$v=(Get-Item -LiteralPath $env:VG_FILE).VersionInfo; " + '; '.join("'%s=' + $v.%s" % (f, f) for f in fields)
    r = subprocess.run(['powershell', '-NoProfile', '-Command', ps], capture_output=True, text=True, env={**os.environ, 'VG_FILE': path})
    values = dict(line.split('=', 1) for line in r.stdout.strip().splitlines() if '=' in line)
    missing = [f for f in fields if not values.get(f)]
    print('  %s' % os.path.basename(path))
    for f in fields:
        print('      %-17s %s' % (f, values.get(f, '')))
    return missing, values.get('OriginalFilename', '')


def check_files(paths):
    missing = [p for p in paths if not os.path.isfile(p)]
    if not paths or missing:
        print('not built:', *(missing or ['(no file given)']), sep='\n  ')
        return 1
    findings = 0
    print('Forbidden strings (earlier product name, build-machine paths):')
    for p in paths:
        findings += scan(p, open(p, 'rb').read())
    print('\nVisual C++ runtime DLLs imported:')
    for p in paths:
        findings += vc_runtime_imports(p)
    print('\nStatic imports from System32 only (VoltGet.exe, voltget-cli.exe, voltget-nm-host.exe):')
    for p in paths:
        findings += app_dll_search(p)
    print('\nASLR, DEP and Control Flow Guard:')
    for p in paths:
        with open(p, 'rb') as f:
            findings += mitigations(os.path.basename(p), f.read())
    print('\nWindows VERSIONINFO:')
    blank = 0
    for p in paths:
        gaps, original = version_info(p)
        if gaps:
            print('      missing:', ', '.join(gaps))
            blank += len(gaps)
        if original.lower() != os.path.basename(p).lower():
            print('      NOT THE PROGRAM IT SHIPS AS: %s, expected %s' % (original, os.path.basename(p)))
            findings += 1
    print('\n%d finding(s), %d missing VERSIONINFO field(s)' % (findings, blank))
    return 1 if findings or blank else 0


def main():
    if '--files' in sys.argv:
        return check_files(sys.argv[sys.argv.index('--files') + 1:])
    version = product_version()
    triple = subprocess.run(['rustc', '-vV'], capture_output=True, text=True).stdout
    triple = re.search(r'^host:\s*(\S+)', triple, re.M).group(1)
    exes = [
        os.path.join(TARGET, 'release', 'VoltGet.exe'),
        os.path.join(SHELL, 'binaries', 'voltget-cli-%s.exe' % triple),
        os.path.join(SHELL, 'binaries', 'voltget-nm-host-%s.exe' % triple),
    ]
    setups = glob.glob(os.path.join(TARGET, 'release', 'bundle', 'nsis', 'VoltGet_%s_*-setup.exe' % version))
    missing = [p for p in exes if not os.path.isfile(p)] + ([] if setups else ['VoltGet_%s_*-setup.exe' % version])
    if missing:
        print('not built:', *missing, sep='\n  ')
        return 1

    findings = 0
    print('Forbidden strings (earlier product name, build-machine paths):')
    for p in exes:
        findings += scan(os.path.relpath(p, ROOT), open(p, 'rb').read())
    setup = setups[0]
    stub, payload = nsis_payload(setup)
    findings += scan(os.path.relpath(setup, ROOT) + ' (stub)', stub)
    findings += scan('  its LZMA payload, decompressed', payload)
    if '--no-inspect' not in sys.argv:
        raw = uncompressed_inspection_build()
        if raw is None:
            print('  (no generated installer.nsi or makensis: inspection build skipped)')
        else:
            findings += scan('  the same installer, built uncompressed', raw)

    print('\nVisual C++ runtime DLLs imported:')
    for p in exes:
        findings += vc_runtime_imports(p)

    print('\nWindows VERSIONINFO:')
    blank = 0
    # Each file is the program it is staged as: a sidecar that is really
    # another program (the app was once staged as the CLI) says so here.
    ships_as = ['VoltGet.exe', 'voltget-cli.exe', 'voltget-nm-host.exe', os.path.basename(setup)]
    for p, name in zip(exes + [setup], ships_as):
        gaps, original = version_info(p)
        # All eight fields on every file, the setup included.
        if gaps:
            print('      missing:', ', '.join(gaps))
            blank += len(gaps)
        if original.lower() != name.lower():
            print('      NOT THE PROGRAM IT SHIPS AS: %s, expected %s' % (original, name))
            findings += 1

    print('\n%d finding(s), %d missing VERSIONINFO field(s)' % (findings, blank))
    return 1 if findings or blank else 0


if __name__ == '__main__':
    sys.exit(main())
