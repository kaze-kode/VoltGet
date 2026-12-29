#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Software Bill of Materials (CycloneDX 1.5 JSON) for what a VoltGet release ships.

    python scripts/make-sbom.py --out <file.cdx.json> [--app native|webview2] [--native <vcpkg installed dir>]
                                [--version <v>] [--platform windows|linux]

`--app native` (the default) is the release: VoltGet.exe is the native Slint app (apps/slint-native), which
has no renderer and so no npm packages. `--app webview2` describes the legacy WebView2 build
(apps/desktop/src-tauri), which is not released.

Components, each tagged with the shipped executable(s) that carry it:
* Rust crates compiled into the shipped binaries: `cargo tree -e normal,no-proc-macro` (offline, from the committed
  lockfiles) for VoltGet.exe (apps/slint-native, or apps/desktop/src-tauri for webview2), voltget-cli.exe and
  voltget-nm-host.exe (the root workspace), VoltGet-Setup.exe and uninstall.exe (apps/installer). Build-only
  and dev-only crates, and procedural macros with what only they use, are not shipped and are left out.
* npm packages bundled into the renderer (webview2 only): apps/desktop/package-lock.json entries that are
  not dev-only.
* The browser extension installed in extension\: the committed files of extensions/browser, each with its
  SHA-256 (first-party; it bundles no third-party library).
* Native C/C++ libraries linked into VoltGet.exe: the vcpkg ports of the libtorrent tree
  (VOLTGET_LIBTORRENT_ROOT or --native; its `vcpkg/status` database).
* Media helpers installed beside VoltGet.exe: scripts/media-bundle.json (pinned SHA-256 per file).

`--platform linux` describes the Linux packages (packaging/linux) instead: the same native app, voltget-cli
and voltget-nm-host for x86_64-unknown-linux-gnu, no installer, and scripts/media-bundle.linux.json. OpenSSL is
the distribution's at run time, not in the package, so it is not listed; libtorrent and Boost are the same
sources as the Windows build's and are read from the same vcpkg database.

Reads only; needs cargo on PATH. Licences are as the packages declare them, not a legal review.
"""
import argparse, json, os, re, subprocess, sys, uuid
from datetime import datetime, timezone

REPO = os.environ.get('VOLTGET_SBOM_REPO') or os.path.dirname(os.path.dirname(os.path.abspath(__file__)))

# (manifest dir, package, shipped executable)
# devDependencies the renderer imports at run time (Vite bundles them into VoltGet.exe's UI).
BUNDLED_NPM = ['react', 'react-dom', 'lucide-react', '@fontsource-variable/inter']
# vcpkg ports used only to build (never linked).
BUILD_ONLY_VCPKG = re.compile(r'^(vcpkg-.*|boost-cmake|boost-uninstall)$')

APP_ROOTS = {
    'native': ('apps/slint-native', 'voltget-slint-native', 'VoltGet.exe'),
    'webview2': ('apps/desktop/src-tauri', 'voltget-desktop', 'VoltGet.exe'),
}
RUST_ROOTS = [
    ('.', 'voltget-cli', 'voltget-cli.exe'),
    ('.', 'voltget-nm-host', 'voltget-nm-host.exe'),
    ('apps/installer', 'voltget-setup', 'VoltGet-Setup.exe'),
    ('apps/installer', 'voltget-uninstall', 'uninstall.exe'),
]
LINUX_RUST_ROOTS = [
    ('.', 'voltget-cli', 'voltget-cli'),
    ('.', 'voltget-nm-host', 'voltget-nm-host'),
    ('.', 'voltget-update', 'voltget-install-update'),
]
RUST_TARGET = {'windows': 'x86_64-pc-windows-msvc', 'linux': 'x86_64-unknown-linux-gnu'}


def cargo_tree(manifest_dir, package, target):
    cmd = ['cargo', 'tree', '--offline', '--locked', '-e', 'normal,no-proc-macro', '--target', target,
           '--prefix', 'none', '--format', '{p}\t{l}\t{r}', '-p', package]
    out = subprocess.run(cmd, cwd=os.path.join(REPO, manifest_dir), capture_output=True, text=True,
                         encoding='utf-8', errors='replace')
    if out.returncode != 0:
        sys.exit(f'make-sbom: cargo tree failed for {package}:\n{out.stderr}')
    rows = {}
    for line in out.stdout.splitlines():
        line = line.replace(' (*)', '').strip()
        if not line:
            continue
        parts = line.split('\t')
        spec = parts[0].split(' ')
        name, ver = spec[0], spec[1].lstrip('v') if len(spec) > 1 else ''
        local = len(spec) > 2 and spec[2].startswith('(') and ('\\' in spec[2] or '/' in spec[2])
        rows[(name, ver)] = {'license': parts[1] if len(parts) > 1 else '', 'repo': parts[2] if len(parts) > 2 else '',
                             'local': local}
    return rows


def purl_cargo(n, v):
    return f'pkg:cargo/{n}@{v}'


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument('--out', required=True)
    ap.add_argument('--native', default=os.environ.get('VOLTGET_LIBTORRENT_ROOT'))
    ap.add_argument('--version')
    ap.add_argument('--app', choices=sorted(APP_ROOTS), default='native')
    ap.add_argument('--platform', choices=sorted(RUST_TARGET), default='windows')
    a = ap.parse_args()
    linux = a.platform == 'linux'
    if linux and a.app != 'native':
        sys.exit('make-sbom: --platform linux describes the native app only')
    gui = 'voltget' if linux else 'VoltGet.exe'
    folder = '/' if linux else '\\'

    version = a.version
    if not version:
        m = re.search(r'\[package\][^\[]*?\nversion\s*=\s*"([^"]+)"',
                      open(os.path.join(REPO, APP_ROOTS[a.app][0], 'Cargo.toml'), encoding='utf-8').read(), re.S)
        version = m.group(1)
    commit = subprocess.run(['git', 'rev-parse', 'HEAD'], cwd=REPO, capture_output=True, text=True).stdout.strip()

    comps = {}

    def add(key, comp, carrier):
        c = comps.setdefault(key, comp)
        c.setdefault('properties', [])
        prop = {'name': 'voltget:shipped-in', 'value': carrier}
        if prop not in c['properties']:
            c['properties'].append(prop)

    app_dir, app_pkg, _ = APP_ROOTS[a.app]
    for mdir, pkg, exe in [(app_dir, app_pkg, gui)] + (LINUX_RUST_ROOTS if linux else RUST_ROOTS):
        for (n, v), info in cargo_tree(mdir, pkg, RUST_TARGET[a.platform]).items():
            comp = {'type': 'library', 'bom-ref': purl_cargo(n, v), 'name': n, 'version': v, 'purl': purl_cargo(n, v)}
            if info['local']:
                comp['type'] = 'application' if n == pkg else 'library'
                comp['supplier'] = {'name': 'KazeKode'}
                comp['properties'] = [{'name': 'voltget:first-party', 'value': 'true'}]
            if info['license']:
                comp['licenses'] = [{'expression': info['license']}]
            if info['repo']:
                comp['externalReferences'] = [{'type': 'vcs', 'url': info['repo']}]
            add(('cargo', n, v), comp, exe)

    if a.app == 'webview2':
        # npm: Vite bundles the renderer, so what ships is the transitive runtime closure of the packages the
        # renderer imports (package.json `dependencies` plus the bundled ones declared as devDependencies),
        # not the lockfile's `dev` flag.
        lock = json.load(open(os.path.join(REPO, 'apps/desktop/package-lock.json'), encoding='utf-8'))
        pkgs = lock.get('packages', {})
        pj = json.load(open(os.path.join(REPO, 'apps/desktop/package.json'), encoding='utf-8'))
        todo = list(pj.get('dependencies', {})) + [n for n in BUNDLED_NPM if n in pj.get('devDependencies', {})]
        seen = set()
        while todo:
            n = todo.pop()
            key = f'node_modules/{n}'
            if key in seen or key not in pkgs:
                continue
            seen.add(key)
            p = pkgs[key]
            todo.extend(p.get('dependencies', {}))
            todo.extend(k for k in p.get('optionalDependencies', {}))
            v = p.get('version', '')
            purl = f'pkg:npm/{n.replace("@", "%40", 1) if n.startswith("@") else n}@{v}'
            comp = {'type': 'library', 'bom-ref': purl, 'name': n, 'version': v, 'purl': purl}
            if p.get('license'):
                comp['licenses'] = [{'expression': p['license']}]
            if p.get('integrity'):
                algo, _, b64 = p['integrity'].partition('-')
                comp['hashes'] = [{'alg': {'sha512': 'SHA-512', 'sha256': 'SHA-256', 'sha1': 'SHA-1'}.get(algo, algo),
                                   'content': __import__('base64').b64decode(b64).hex()}]
            add(('npm', n, v), comp, 'VoltGet.exe (renderer bundle)')

    # The extension: installed as files, loaded by the browser. First-party, no bundled library.
    ext_root = os.path.join(REPO, 'extensions', 'browser')
    tracked = subprocess.run(['git', 'ls-files', '-z', '--', 'extensions/browser'], cwd=REPO, capture_output=True).stdout
    ext_files = sorted(f for f in tracked.decode('utf-8').split('\0') if f)
    if ext_files:
        manifest = json.load(open(os.path.join(ext_root, 'manifest.json'), encoding='utf-8'))
        ev = manifest.get('version', version)
        purl = f'pkg:generic/voltget-browser-extension@{ev}'
        import hashlib
        add(('extension', 'voltget-browser-extension', ev), {
            'type': 'application', 'bom-ref': purl, 'name': 'VoltGet browser extension', 'version': ev, 'purl': purl,
            'supplier': {'name': 'KazeKode'},
            'properties': [{'name': 'voltget:first-party', 'value': 'true'}] + [
                {'name': 'voltget:file', 'value': f"{os.path.relpath(os.path.join(REPO, f), ext_root).replace(os.sep, '/')} sha256:{hashlib.sha256(open(os.path.join(REPO, f), 'rb').read()).hexdigest()}"}
                for f in ext_files],
        }, f'extension{folder} (installed beside {gui}; its icons are placed at build time from the brand pack)')

    if a.native:
        status = os.path.join(a.native, '..', 'vcpkg', 'status')
        if not os.path.exists(status):
            status = os.path.join(os.path.dirname(a.native.rstrip('/\\')), 'vcpkg', 'status')
        if os.path.exists(status):
            block = {}
            for line in open(status, encoding='utf-8', errors='replace').read().split('\n') + ['']:
                if not line.strip():
                    if block.get('Package') and 'install ok installed' in block.get('Status', '') and not block.get('Feature') and not BUILD_ONLY_VCPKG.match(block['Package']) and not (linux and block['Package'] == 'openssl'):
                        n, v = block['Package'], block.get('Version', '')
                        if block.get('Port-Version', '0') not in ('', '0'):
                            v = f"{v}#{block['Port-Version']}"
                        purl = f'pkg:generic/vcpkg/{n}@{v}'
                        add(('vcpkg', n, v), {'type': 'library', 'bom-ref': purl, 'name': n, 'version': v, 'purl': purl,
                                              'properties': [] if linux else [{'name': 'voltget:triplet', 'value': block.get('Architecture', '')}]},
                            f'{gui} (static)')
                    block = {}
                    continue
                k, _, val = line.partition(':')
                block[k.strip()] = val.strip()
        else:
            print(f'make-sbom: no vcpkg status database near {a.native}; native libraries not listed', file=sys.stderr)

    media = json.load(open(os.path.join(REPO, 'scripts/media-bundle.linux.json' if linux else 'scripts/media-bundle.json'), encoding='utf-8'))
    for t in media['tools']:
        purl = f"pkg:generic/{t['id']}@{t['version']}"
        add(('media', t['id'], t['version']), {
            'type': 'application', 'bom-ref': purl, 'name': t['name'], 'version': t['version'], 'purl': purl,
            'licenses': [{'license': {'name': t['license']}}],
            'externalReferences': [{'type': 'distribution', 'url': t['source']}],
            'hashes': [{'alg': 'SHA-256', 'content': f['sha256']} for f in t['files']],
            'properties': [{'name': 'voltget:file', 'value': f['name']} for f in t['files']],
        }, f'media{folder} (installed beside {gui})')

    bom = {
        'bomFormat': 'CycloneDX', 'specVersion': '1.5', 'serialNumber': f'urn:uuid:{uuid.uuid4()}', 'version': 1,
        'metadata': {
            'timestamp': datetime.now(timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ'),
            'component': {'type': 'application', 'bom-ref': 'voltget', 'name': 'VoltGet', 'version': version, 'publisher': 'KazeKode',
                          'properties': [{'name': 'voltget:commit', 'value': commit}]},
            'tools': {'components': [{'type': 'application', 'name': 'scripts/make-sbom.py'}]},
        },
        'components': sorted(comps.values(), key=lambda c: (c['purl'].split(':')[1].split('/')[0], c['name'], c['version'])),
    }
    os.makedirs(os.path.dirname(os.path.abspath(a.out)), exist_ok=True)
    with open(a.out, 'w', encoding='utf-8', newline='\n') as f:
        json.dump(bom, f, indent=1)
        f.write('\n')
    kinds = {}
    for (k, _, _) in comps:
        kinds[k] = kinds.get(k, 0) + 1
    print(f'make-sbom: {len(comps)} components ({", ".join(f"{k} {n}" for k, n in sorted(kinds.items()))}) -> {a.out}')


if __name__ == '__main__':
    main()
