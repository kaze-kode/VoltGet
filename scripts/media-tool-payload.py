# SPDX-License-Identifier: AGPL-3.0-only
"""Describes an official yt-dlp build for VoltGet's signed media-tool updates.

    python scripts/media-tool-payload.py --zip yt-dlp_win.zip --sums SHA2-256SUMS --version 2026.08.19 \\
        --platform windows --min-app 1.0.0 --github Kaze-Kode/VoltGet --site https://voltget.kazekode.com --out <folder>

The zip is one that yt-dlp's own release page publishes (yt-dlp_win.zip, yt-dlp_linux.zip), unchanged. First verify
SHA2-256SUMS against its signature with yt-dlp's public key (docs/UPDATER.md, "A new yt-dlp"): this script holds the
zip to that list, not the list to its authors.

Writes <out>/yt-dlp-<platform>-x86_64.payload.json: the archive's addresses, size and SHA-256, and every file in it
with its own. `release_sign tool` signs it. Reads the zip only; runs and unpacks nothing. Needs Python 3 alone.
"""
import argparse, hashlib, json, os, re, sys, zipfile

UPSTREAM = {'windows': 'yt-dlp_win.zip', 'linux': 'yt-dlp_linux.zip'}
EXE = {'windows': 'yt-dlp.exe', 'linux': 'yt-dlp_linux'}
# What VoltGet reads (crates/voltget-app-api/src/media_components.rs).
MAX_ARCHIVE, MAX_BUILD, MAX_FILES = 200 << 20, 400 << 20, 1000


def main():
    p = argparse.ArgumentParser()
    for a in ('zip', 'sums', 'version', 'platform', 'min-app', 'github', 'site', 'out'):
        p.add_argument('--' + a, required=True)
    a = p.parse_args()
    if not re.fullmatch(r'\d{4}\.\d{2}\.\d{2}(\.\d+)?', a.version):
        sys.exit('--version is not a yt-dlp stable version')
    name = UPSTREAM[a.platform]
    data = open(a.zip, 'rb').read()
    digest = hashlib.sha256(data).hexdigest()
    listed = dict(reversed(l.split(maxsplit=1)) for l in open(a.sums, encoding='utf-8').read().splitlines() if l.strip())
    if listed.get(name) != digest:
        sys.exit(f'{a.zip} is not the {name} that {a.sums} lists')
    files = []
    with zipfile.ZipFile(a.zip) as z:
        for i in z.infolist():
            if i.is_dir():
                continue
            if i.compress_type not in (zipfile.ZIP_STORED, zipfile.ZIP_DEFLATED) or i.flag_bits & 1:
                sys.exit(f'{i.filename}: VoltGet does not read this kind of entry')
            if not all(re.fullmatch(r'[A-Za-z0-9_+-][A-Za-z0-9._+-]*', s) and not s.endswith('.') for s in i.filename.split('/')):
                sys.exit(f'{i.filename}: a name VoltGet refuses')
            body = z.read(i)
            files.append({'name': i.filename, 'size': len(body), 'sha256': hashlib.sha256(body).hexdigest()})
    if EXE[a.platform] not in [f['name'] for f in files]:
        sys.exit(f'no {EXE[a.platform]} in {a.zip}')
    if len(data) > MAX_ARCHIVE or len(files) > MAX_FILES or sum(f['size'] for f in files) > MAX_BUILD:
        sys.exit('larger than VoltGet reads')
    # The published name says its version: the old one stays downloadable while the new manifest spreads.
    asset = f'yt-dlp-{a.version}-{a.platform}-x86_64.zip'
    payload = {
        'schema': 1, 'component': 'yt-dlp', 'platform': a.platform, 'arch': 'x86_64', 'version': a.version, 'min_app': a.min_app,
        'archive': {
            'url': f'https://github.com/{a.github}/releases/download/media-tools/{asset}',
            'mirror_url': f'{a.site.rstrip("/")}/media-tools/{asset}',
            'size': len(data), 'sha256': digest,
            'upstream': f'https://github.com/yt-dlp/yt-dlp/releases/download/{a.version}/{name}',
        },
        'files': files,
    }
    out = os.path.join(a.out, f'yt-dlp-{a.platform}-x86_64.payload.json')
    with open(out, 'w', encoding='utf-8', newline='\n') as f:
        json.dump(payload, f, separators=(',', ':'))
    print(f'{out}: {len(files)} files, {len(data)} bytes, SHA-256 {digest}\nPublish the zip unchanged as {asset}')


main()
