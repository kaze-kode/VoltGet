#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""What the Android app is made of: the licence notices it shows, and its bill of materials.

    python packaging/android/notices.py [--sbom <file>]
    python packaging/android/notices.py --check

ANDROID_NDK_HOME (or --ndk) names the NDK. Writes apps/android/app/src/main/assets/notices.txt (Settings > Licences) and, with --sbom, a CycloneDX 1.6 file.
--check writes nothing and fails if the committed notices are not what the dependency graphs say now.

What ships, and only that:
  * Rust: the normal dependency graph of crates/voltget-android for both ABIs, as cargo's resolver builds it.
  * Kotlin and Java: the release build's runtime class path, as Gradle resolves it (task :app:releaseComponents).
  * Native, linked into libvoltget.so: libtorrent, OpenSSL, Boost, and the C++ and Rust run times.
  * The Inter font, IBM Plex Sans Arabic and the Lucide icon shapes (ui/Icons.kt).

Each text is the component's own licence file as published. A component published without one is listed as such: the
licence it declares, and the standard text of that licence where the notices already carry it; never a text invented
for it. The rules are those of scripts/third-party-notices.mjs, which does the same for Windows and Linux.
"""
import argparse
import hashlib
import json
import os
import pathlib
import re
import subprocess
import sys
import zipfile

REPO = pathlib.Path(__file__).resolve().parents[2]
OWN = ["VoltGet itself is free software under the GNU Affero General Public License, version 3 only (AGPL-3.0-only; the text is at the end).",
       "Source code: https://github.com/Kaze-Kode/VoltGet"]
APP = REPO / "apps/android"
OUT = APP / "app/src/main/assets/notices.txt"
TARGETS = ("aarch64-linux-android", "x86_64-linux-android")
LICENCE_FILE = re.compile(r"^(licen[cs]e|copying|notice|copyright|unlicense)([-_.].*)?$", re.I)
NOT_TEXT = re.compile(r"\.(rs|toml|json|js|ts|html|png|svg)$", re.I)


def run(*cmd, cwd=REPO, **kw):
    return subprocess.run(cmd, cwd=cwd, check=True, capture_output=True, text=True, encoding="utf-8", **kw).stdout


def clean(data):
    if isinstance(data, bytes):
        data = data.decode("utf-8", "replace")
    return data.replace("\r\n", "\n").replace("\r", "\n").lstrip("﻿").rstrip()


def texts_in(folder):
    found = []
    for p in sorted(folder.iterdir()):
        if p.is_file() and LICENCE_FILE.match(p.name) and not NOT_TEXT.search(p.name):
            found.append(clean(p.read_bytes()))
        elif p.is_dir() and re.match(r"^licen[cs]es?$", p.name, re.I):
            found += [clean(q.read_bytes()) for q in sorted(p.iterdir()) if q.is_file() and not NOT_TEXT.search(q.name)]
    return [t for t in found if t]


def rust():
    built = set()
    for target in TARGETS:
        tree = run("cargo", "tree", "--locked", "--offline", "-p", "voltget-android", "-e", "normal,no-proc-macro", "--target", target, "--prefix", "none", "--format", "{p}")
        built |= {m.groups() for m in re.finditer(r"^(\S+) v(\S+)", tree, re.M)}
    meta = json.loads(run("cargo", "metadata", "--format-version", "1", "--locked", "--offline"))
    upstream_dir = REPO / "apps/slint-native/legal/upstream"
    upstream = json.loads((upstream_dir / "upstream.json").read_text("utf-8"))
    for p in meta["packages"]:
        if p["source"] is None or (p["name"], p["version"]) not in built:
            continue
        folder = pathlib.Path(p["manifest_path"]).parent
        texts = texts_in(folder)
        if p.get("license_file") and not texts:
            texts = [clean((folder / p["license_file"]).read_bytes())]
        key = f'{p["name"]}@{p["version"]}'
        if not texts and key in upstream:
            texts = [clean((upstream_dir / f'{p["name"]}-{p["version"]}' / f).read_bytes()) for f in upstream[key]["files"]]
        yield dict(name=p["name"], version=p["version"], licence=p["license"] or "see its text", url=p["repository"] or p["homepage"] or f'https://crates.io/crates/{p["name"]}',
                   authors=p["authors"], texts=texts, purl=f'pkg:cargo/{p["name"]}@{p["version"]}')


# The licence stands in the parent POM (com.google.guava:guava-parent), which the query does not follow.
INHERITED = {"com.google.guava:listenablefuture": "The Apache License, Version 2.0"}


def java():
    gradlew = str(APP / ("gradlew.bat" if os.name == "nt" else "gradlew"))
    run(gradlew, "--no-daemon", "-q", ":app:releaseComponents", cwd=APP)
    for c in json.loads((APP / "app/build/releaseComponents.json").read_text("utf-8")):
        if c["group"] == "rustls":
            continue  # The Kotlin half of rustls-platform-verifier, listed with its Rust half.
        texts = []
        if c["file"].endswith((".jar", ".aar")):
            with zipfile.ZipFile(c["file"]) as z:
                texts = [clean(z.read(n)) for n in sorted(z.namelist()) if LICENCE_FILE.match(n.rsplit("/", 1)[-1]) and not NOT_TEXT.search(n) and not n.endswith("/")]
        yield dict(name=f'{c["group"]}:{c["name"]}', version=c["version"], licence=c["licence"] or INHERITED.get(f'{c["group"]}:{c["name"]}') or sys.exit(f'{c["group"]}:{c["name"]} states no licence'), url=c["url"] or "", authors=[], texts=[t for t in texts if t],
                   purl=f'pkg:maven/{c["group"]}/{c["name"]}@{c["version"]}', sha256=hashlib.sha256(pathlib.Path(c["file"]).read_bytes()).hexdigest())


def native():
    """The same sources as the Windows build's, whose notices carry their texts (build-openssl.sh, build-libtorrent.sh)."""
    built = {"libtorrent (Rasterbar)": ("2.1.2", "pkg:github/arvidn/libtorrent@v2.1.2"), "OpenSSL": ("3.6.5", "pkg:github/openssl/openssl@openssl-3.6.5"),
             "Boost C++ Libraries": ("1.92.0", "pkg:github/boostorg/boost@boost-1.92.0")}
    windows = json.loads((REPO / "apps/slint-native/legal/third-party-notices.json").read_text("utf-8"))
    for name, (version, purl) in built.items():
        c = next(c for c in windows["components"] if c["origin"] == "native" and c["name"] == name)
        if c["version"].split("#")[0] != version:
            sys.exit(f"{name}: Windows has {c['version']}, the Android scripts build {version}")
        yield dict(name=name, version=version, licence=c["license"], url=c["url"], authors=[], texts=[clean(windows["texts"][i]) for i in c["texts"]], purl=purl)


def runtimes(ndk):
    ndk = pathlib.Path(ndk)
    notice = clean((ndk / "toolchains/llvm/prebuilt" / next(p.name for p in (ndk / "toolchains/llvm/prebuilt").iterdir()) / "NOTICE").read_bytes())
    # The toolchain's NOTICE is for the whole toolchain. What is linked in is libc++, libc++abi and compiler-rt, which
    # are LLVM's; LLVM's text is the part that applies.
    m = re.search(r"={10,}\nThe LLVM Project is under the Apache License v2\.0 with LLVM Exceptions:.*?(?=\n={70,}\n[^\n]*\n={70,}\n(?!University)|\Z)", notice, re.S)
    if not m:
        sys.exit("the NDK's NOTICE has no LLVM licence where it was expected")
    revision = re.search(r"Pkg\.Revision\s*=\s*(\S+)", (ndk / "source.properties").read_text()).group(1)
    yield dict(name="LLVM libc++, libc++abi and compiler-rt", version=f"NDK {revision}", licence="Apache-2.0 WITH LLVM-exception", url="https://libcxx.llvm.org", authors=[], texts=[clean(m.group(0))], purl=f"pkg:generic/android-ndk@{revision}")
    sysroot = pathlib.Path(run("rustc", "--print", "sysroot").strip())
    version = run("rustc", "--version").split()[1]
    folder = next((f for f in (sysroot / "share/doc/rust", sysroot / "share/doc/rustc") if f.exists()), None)
    texts = [clean((folder / f).read_bytes()) for f in ("LICENSE-MIT", "LICENSE-APACHE") if folder and (folder / f).exists()]
    yield dict(name="The Rust standard library", version=version, licence="MIT OR Apache-2.0", url="https://github.com/rust-lang/rust", authors=[], texts=texts, purl=f"pkg:generic/rust-std@{version}")


def font():
    ofl = clean((REPO / "apps/slint-native/ui/fonts/OFL.txt").read_bytes())
    rule = "\n" + "-" * 78 + "\n"
    ours = (APP / "app/src/main/res/font/inter.ttf").read_bytes()
    if ours != (REPO / "apps/slint-native/ui/fonts/Inter-Variable-latin.ttf").read_bytes():
        sys.exit("res/font/inter.ttf is not the font the licence was recorded for")
    yield dict(name="Inter", version="4.1", licence="OFL-1.1", url="https://github.com/rsms/inter", authors=["The Inter Project Authors"], texts=[ofl.split(rule, 1)[-1]], purl="pkg:github/rsms/inter@v4.1", sha256=hashlib.sha256(ours).hexdigest())
    # IBM Plex Sans Arabic 1.1.0 (github.com/IBM/plex release @ibm/plex-sans-arabic@1.1.0): Arabic beside Inter.
    plex = [APP / f"app/src/main/res/font/plex_arabic_{w}.ttf" for w in (400, 500, 600, 700)]
    both = hashlib.sha256(b"".join(f.read_bytes() for f in plex)).hexdigest()
    yield dict(name="IBM Plex Sans Arabic", version="1.1.0", licence="OFL-1.1", url="https://github.com/IBM/plex", authors=["IBM Corp."], texts=[clean((APP / "fonts/IBMPlexSansArabic-OFL.txt").read_bytes())], purl="pkg:github/IBM/plex@%40ibm/plex-sans-arabic%401.1.0", sha256=both)



def icons():
    """The shapes in ui/Icons.kt, of the same release as the Windows app's icons, whose notices carry the text."""
    windows = json.loads((REPO / "apps/slint-native/legal/third-party-notices.json").read_text("utf-8"))
    c = next(c for c in windows["components"] if c["origin"] == "icons" and c["name"] == "Lucide icons")
    yield dict(name=c["name"], version=c["version"], licence=c["license"], url=c["url"], authors=c["authors"], texts=[clean(windows["texts"][i]) for i in c["texts"]], purl=f'pkg:npm/lucide-static@{c["version"]}')


def notices(parts):
    texts, users = [], []
    for c in parts:
        c["use"] = []
        for t in c["texts"]:
            if t not in texts:
                texts.append(t)
                users.append([])
            i = texts.index(t)
            if i not in c["use"]:
                c["use"].append(i)
                users[i].append(f'{c["name"]} {c["version"]}')
    apache = next((i for i, t in enumerate(texts) if t.startswith("Apache License") or "Apache License\n" in t[:200] and "END OF TERMS" in t), None)
    lines = ["VoltGet for Android: third-party notices", "", *OWN, "", "VoltGet includes the open-source components listed below. Each is used under its",
             "own licence, reproduced after the list as published with the component.", ""]
    for c in parts:
        note = ""
        if not c["use"]:
            note = " (published without a licence file" + (f'; authors: {", ".join(c["authors"])}' if c["authors"] else "")
            note += f"; see licence text {apache + 1})" if apache is not None and "Apache" in c["licence"] else ")"
        lines.append(f'{c["name"]} {c["version"]}: {c["licence"]}. {c["url"]}{note}')
    for i, t in enumerate(texts):
        lines += ["", "=" * 60, f"Licence text {i + 1}, as published with: " + ", ".join(users[i]), "-" * 60, t]
    lines += ["", "=" * 60, "The licence of VoltGet itself", "-" * 60, clean((REPO / "LICENSE").read_bytes()).strip("\n")]
    return "\n".join(lines) + "\n"


def sbom(parts, version):
    def part(c):
        out = {"type": "library", "name": c["name"], "version": c["version"], "purl": c["purl"], "bom-ref": c["purl"],
               "licenses": [{"license": {"name": c["licence"]}}]}
        if c.get("sha256"):
            out["hashes"] = [{"alg": "SHA-256", "content": c["sha256"]}]
        if c["url"]:
            out["externalReferences"] = [{"type": "website", "url": c["url"]}]
        return out
    return json.dumps({"bomFormat": "CycloneDX", "specVersion": "1.6", "version": 1,
                       "metadata": {"component": {"type": "application", "name": "VoltGet for Android", "version": version, "publisher": "KazeKode", "bom-ref": "voltget-android"}},
                       "components": [part(c) for c in parts]}, indent=1, ensure_ascii=False) + "\n"


def main():
    a = argparse.ArgumentParser()
    a.add_argument("--ndk", default=os.environ.get("ANDROID_NDK_HOME"))
    a.add_argument("--sbom")
    a.add_argument("--check", action="store_true")
    a = a.parse_args()
    parts = sorted([*rust(), *java(), *native(), *runtimes(a.ndk), *font(), *icons()], key=lambda c: (c["name"].lower(), c["version"]))
    text = notices(parts)
    if a.check:
        same = OUT.exists() and clean(OUT.read_bytes()) == clean(text)
        sys.exit(None if same else "the notices are out of date: run packaging/android/notices.py")
    OUT.parent.mkdir(parents=True, exist_ok=True)
    OUT.write_text(text, "utf-8", newline="\n")
    if a.sbom:
        version = re.search(r'versionName = "([^"]+)"', (APP / "app/build.gradle.kts").read_text("utf-8")).group(1)
        pathlib.Path(a.sbom).write_text(sbom(parts, version), "utf-8", newline="\n")
    bare = [f'{c["name"]} {c["version"]} ({c["licence"]})' for c in parts if not c["texts"]]
    print(f"{len(parts)} components, {len(text)} characters; without a licence file of their own: {len(bare)}")
    print("\n".join("  " + b for b in bare))


main()
