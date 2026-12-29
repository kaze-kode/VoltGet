# Building VoltGet's Linux packages

Two packages come out of one commit: `voltget_<version>_amd64.deb` and `voltget-<version>-linux-x86_64.tar.gz`.
The programs are cross-built (on Windows or Linux) with Zig as C compiler and linker, so they need no glibc newer
than 2.35. The packages are then made and checked on Linux. Nothing here downloads anything by itself, signs with a
key of its own or publishes.

## Prerequisites

| What | Version used | Where it comes from |
|---|---|---|
| Rust | 1.98.1, target `x86_64-unknown-linux-gnu` | rustup |
| Zig | 0.17.1 (`zig-x86_64-windows-0.17.1.zip` SHA-256 `b03f477a1943673e02aca0f570e8030dffd536ce1f45cbc4d3326ec31159562e`) | ziglang.org |
| cargo-zigbuild | 0.24.1 (Windows zip SHA-256 `7f660482f8dada6dfcd495bfc52a4c4f0cf6b2e01ac9740811855a1de7c4f60a`) | its GitHub releases |
| CMake, Ninja | 3.25 or later | for libtorrent only |
| Node.js | 20 or later | staging, notices |
| Python | 3.10 or later | SBOM, package build |
| libtorrent source | 2.1.2, with the patches in `native/ports/libtorrent`, `deps/try_signal` at `105cce5` | GitHub (`portfile.cmake` holds the SHA-512) |
| Boost headers | 1.92.0, header-only | `native/vcpkg.json`'s pinned tree |
| OpenSSL and fontconfig headers and stubs | Ubuntu 22.04's `libssl-dev` 3.0.2, `libfontconfig-dev` 2.13.1 | `build/make-sysroot.sh`, run on Ubuntu 22.04 |
| Media helpers | pinned in `scripts/media-bundle.linux.json` | `scripts/fetch-helpers.mjs` |
| `dpkg-deb`, `binutils`, `python3` | Ubuntu 22.04 | making and checking the packages |

## Steps

Paths below are examples; every script takes them as arguments or environment variables.

1. The sysroot, once, on Ubuntu 22.04: `packaging/linux/build/make-sysroot.sh sysroot.tar`, unpacked to `$VG_SYSROOT`.
2. libtorrent, once:

       export VG_ZIG=… VG_SYSROOT=… VG_BOOST_INCLUDE=…
       packaging/linux/build/build-libtorrent.sh <source> <work> <root>

   `<root>` is `VOLTGET_LIBTORRENT_ROOT` from here on.
3. The programs, from a clean checkout:

       export VG_ZIG=… VG_ZIGBUILD=<folder> VG_SYSROOT=… VOLTGET_LIBTORRENT_ROOT=…
       packaging/linux/build/build-release.sh <target root>

   It prints the commit, the tool versions and the three programs' SHA-256. The commit is shown in About.
4. The helpers: `node scripts/fetch-helpers.mjs --platform linux --out <cache>` (checks every pinned SHA-256;
   `--verify-only` fetches nothing).
5. Notices and SBOM, whenever a dependency changed:

       node scripts/third-party-notices.mjs --app native --target linux --check
       python scripts/make-sbom.py --platform linux --out <file> --version <version>

6. One folder with everything the packages hold:

       packaging/linux/stage.sh --gui <VoltGet> --cli <voltget-cli> --host <voltget-nm-host> --media-cache <cache> --out <stage>

7. The packages, on Linux: `VOLTGET_MAINTAINER="Name <address>" packaging/linux/build-package.sh <stage> <out> <version> <label>`.
   Without an approved maintainer, `VOLTGET_ALLOW_PLACEHOLDER_MAINTAINER=1` makes a package that says it is not final.
   An address ending in `.invalid` or the like is refused. `VOLTGET_HOMEPAGE` adds the homepage; leave it out until it works.
   `SOURCE_DATE_EPOCH` fixes the files' times: the same stage, version and label then give the same bytes. A new stage
   gives other bytes: `media/manifest.json` records when it was made.
   For step 6, `VOLTGET_SOURCE_CONTACT` names who answers the written source offer in `media/NOTICE.txt`.
8. Checks, on Linux:

       CHECK_ELF_THIRD_PARTY='/media/' packaging/linux/check-elf.sh --needed-file packaging/linux/linux-needed.txt <unpacked package>
       desktop-file-validate …/com.voltget.desktop.desktop
       appstreamcli validate …/com.voltget.desktop.metainfo.xml
       lintian <the .deb>

9. Signing, only with the publisher's own key: `packaging/linux/sign-release.sh <release folder> <key fingerprint>`. The
   folder holds the two packages and their `SHA256SUMS`, with the file names that list uses. It makes `SHA256SUMS.asc`.
   Then `sign-release.sh --verify <release folder> <public key file>`. Without a key, leave this out and say in the
   release notes that nothing is signed. The packages themselves carry no signature, and apt does not check this one.

## Versions

A candidate is `1.0.0~rcN`: dpkg sorts it after every `1.0.0~previewN` and before `1.0.0`. A version that was handed
out is never rebuilt with other content; the next candidate gets the next number.

## Tests on Linux

`packaging/linux/qa/README.md`. Cross-built tests run inside a Linux machine; building them proves nothing by itself.
