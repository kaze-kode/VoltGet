# Media helpers

VoltGet downloads direct files, HLS and DASH with its own Rust Core. Two
optional helpers are used only where that is not enough:

* **FFmpeg** — combining separately downloaded video and audio tracks, remuxing,
  and conversion (e.g. MP3). It only ever reads finished local files.
* **yt-dlp** — extracting stream information from video-site pages. It returns
  metadata; VoltGet's Core downloads the streams it names.

## Video Intelligence V1.0: installed with VoltGet

The owner's Video Intelligence authorization (Stage B) settled the release
question that the sections further down leave open: **the helpers are
installed with VoltGet**, in `media\` beside `VoltGet.exe`, and nothing is
installed system-wide or put on `PATH`. The sections from *Licensing — open*
to *In the product (closure Phase 13)* are kept as the record of how that
decision was reached; where they say "VoltGet bundles neither helper" they
describe the product before V1.0.

| Tool | Build | Licence | Pinned files |
| --- | --- | --- | --- |
| FFmpeg + ffprobe | BtbN `n9.0.2-25-g67b60c310b-20261010`, win64 **LGPL** shared | LGPL-3.0-or-later (`--enable-version3`, no GPL or non-free parts) | `ffmpeg.exe`, `ffprobe.exe` and the 7 DLLs they load |
| yt-dlp (the *site reader*) | `2026.08.19` official `yt-dlp_win.zip` (the unpacked build) | GPL-3.0-or-later as a combined program (source: Unlicense) | `yt-dlp.exe` and the 139 files of `_internal\` |
| QuickJS-NG (yt-dlp's JavaScript runtime) | `0.17.0` | MIT | `qjs.exe` |

* **One list of what ships.** `scripts/media-bundle.json` names every file
  with its SHA-256, its source and its corresponding-source link;
  `crates/voltget-helpers/tests/bundle_manifest.rs` fails when it differs
  from `resolve::APPROVED`. `scripts/stage-media.mjs` copies the files from a
  verified cache (never from the network) into the payload, with the licence
  texts from `assets/licenses/media/`.
* **The whole bundle is pinned.** A shared FFmpeg build is the executable plus
  its DLLs, so each approved build lists its *companions*: every one is
  hashed, and every one is held open with no write or delete sharing while
  the helper runs (`process::run_binary`). A changed DLL stops the run
  exactly as a changed `ffmpeg.exe` does.
* **An unpacked build's folder holds nothing else.** The one-file `yt-dlp.exe`
  unpacks itself into a temporary folder at every start; the unpacked build
  has its files in place, so it starts faster. All of them are pinned and
  held like FFmpeg's DLLs, and since Python takes modules from that folder by
  name, a file, folder or link in it that is not on the list refuses the run
  too (`resolve::nothing_unexpected`, checked at every start). The one-file
  build of the same version stays approved, for a folder of the user's own.
* **Where VoltGet looks, in order:** the user's own folder when one is set
  (Options › Media; still approval-checked), an installed site reader update
  (below), `media\` beside `VoltGet.exe`, and, in a development build only,
  the cache named by `VOLTGET_DEV_HELPERS` (`DevCache::required()` makes a
  test fail loudly when it is missing, rather than skip).
* **Site reader updates (F17).** Video sites change weekly, so yt-dlp alone
  can be updated between VoltGet releases. An update is a manifest signed
  with **VoltGet's own update key** (minisign, the key that signs app
  updates; the signed comment names the component and version), fetched
  beside the app's update manifest over the Core's network. VoltGet stages
  the file, checks its hash, runs it once against a local test page under
  the same confinement as any helper, and only then makes it active; the
  previous build is kept, and Options › Media can go back to it or to the
  build installed with VoltGet. Approvals for installed updates are
  re-verified from their signed manifests at every start, so a file dropped
  into the components folder is never approved by being there.
  yt-dlp's own `-U` is still never run.
* **The FFmpeg build choice** (BtbN 9.0 LGPL against the gyan GPL baseline
  and BtbN 8.1 LGPL, and LAME against FFmpeg's other MP3 encoder) is
  recorded with its benchmark in the development records.

## Development cache

`%LOCALAPPDATA%\voltget-dev-helpers\` (per user, outside the repository)

```text
voltget-dev-helpers\
  yt-dlp\2026.08.19-win\yt-dlp.exe, _internal\...   (installed with VoltGet)
  yt-dlp\2026.08.19\yt-dlp.exe
  ffmpeg\9.0.1-essentials-gyan\ffmpeg.exe, ffprobe.exe, LICENSE, README.txt, *.7z.sha256
```

Tests and the development build find them through the `VOLTGET_DEV_HELPERS`
environment variable pointing at that folder. The helper code never searches
`PATH`.

`node scripts/fetch-helpers.mjs --out <folder>` builds such a cache from the
pinned sources (`scripts/media-bundle.json` and, for the development-only
Deno, `scripts/media-dev-helpers.json`), checking every file against its
SHA-256; `--verify-only` checks an existing one. CI uses it (`docs/CI.md`).

## Linux

The Linux packages install the same three helpers, built for Linux x86-64
by the same publishers, in `media/` beside the `voltget` executable
(`/usr/lib/voltget/media/` in the `.deb`, `<folder>/media/` in the portable
folder): `ffmpeg/ffmpeg`, `ffmpeg/ffprobe`, `yt-dlp/yt-dlp_linux` and
`quickjs/qjs`, each mode `0755`, with `LICENSES/`, `NOTICE.txt` and
`manifest.json` as on Windows. The trust model is the Windows one, unchanged:
a file runs only if its SHA-256 is in `resolve::LINUX_APPROVED` and it reports
the pinned version, and it is hashed again at every run. Nothing is taken from
the distribution or from `PATH`: a system `/usr/bin/ffmpeg` differs per
distribution and per update, so it could never match a pin.

| File | Version (as the program reports it) | SHA-256 | Bytes | Source |
| --- | --- | --- | --- | --- |
| `ffmpeg` | `n9.0.2-39-g7adfbe40dc-20261031` | `d372f20463a8ffb9eef1675242cdbf9aae19b647503b073fc9b5b1f42b91c94a` | 140,488,520 | BtbN `autobuild-2026-10-31-12-59/ffmpeg-n9.0.2-39-g7adfbe40dc-linux64-lgpl-9.0.tar.xz`, `bin/ffmpeg` |
| `ffprobe` | `n9.0.2-39-g7adfbe40dc-20261031` | `9a7f735d3df4f56dd8406cd7a03a227686bec55b1edc496c25bd8b1867e44498` | 140,259,080 | the same archive, `bin/ffprobe` |
| `yt-dlp_linux` | `2026.08.19` | `58162f9bfdc27458ea47bfcb311cf47028f17d8154a8bf7d689861d46399230a` | 40,446,224 | `https://github.com/yt-dlp/yt-dlp/releases/download/2026.08.19/yt-dlp_linux` |
| `qjs` | `0.17.0` | `0bfc02511a9f549c28b53880d988fc7cd5d361e90c5e8afdfcd7dc6774ceace5` | 2,562,504 | `https://github.com/quickjs-ng/quickjs/releases/download/v0.17.0/qjs-linux-x86_64` (kept as `qjs`, as `qjs.exe` on Windows) |

How each was checked (2026-12-12, on files downloaded from those addresses):

* **FFmpeg.** The archive (136,027,168 bytes, SHA-256
  `6046d6731b26f58887e953561551d254a6eec9fbca4100dfeab56e19af8328d5`) matches
  BtbN's `checksums.sha256` of that release; `scripts/media-bundle.linux.json`
  pins it as `source_sha256`, so `fetch-helpers.mjs` refuses a different
  download before unpacking it. `bin/ffmpeg` and `bin/ffprobe` are x86-64 ELF
  position-independent executables. Every FFmpeg library and dependency is
  linked in; what they still load from the system is only the C library and
  its parts (`libc.so.6`, `libm.so.6`, `libmvec.so.1`, `libdl.so.2`,
  `librt.so.1`, `libpthread.so.0`, `ld-linux-x86-64.so.2`; glibc 2.28 or
  later) and `libgcc_s.so.1`, all present on every glibc distribution. The
  version string was read from the files with `strings`, not by running them.
  Configuration: `--enable-version3`, no `--enable-gpl` or
  `--enable-nonfree`, `--disable-libx264 --disable-libx265 --disable-libxvid`
  (LGPL-3.0-or-later); `libmp3lame`, `libdav1d`, `libopus`, `libvorbis`,
  `libvpx`, `libopenh264` and the native demuxers VoltGet needs are in.
* **yt-dlp.** Matches the release's `SHA2-256SUMS`. The signature on that file
  (`SHA2-256SUMS.sig`, issuer key `AC0C BBE6 848D 6A87 3464 AF4E 57CF 6593 3B5A
  7581`, the key the Windows build was verified with) was **not verified**: no
  copy of the public key was on this machine and none was fetched. The version
  was read from the embedded `yt_dlp/version.py`
  (`__version__ = '2026.08.19'`), not by running it. The file is a PyInstaller
  bootloader (needs `libz.so.1` and glibc) with Python 3.14 appended.
* **QuickJS-NG.** A static-pie x86-64 ELF; `0.17.0` is in the file.

**Why this FFmpeg build.** BtbN publishes Linux builds of the same 9.0 branch
as the Windows pin, LGPL and without GPL parts, with every library linked in,
so one file needs no companions and no system codec libraries. The Windows
pin's release (2026-10-10) has been pruned upstream; month-end releases are
kept, so the 2026-10-31 release is the one that stays fetchable. It is 14
commits newer on the same branch (`n9.0.2-39` against `n9.0.2-25`).

**Fetch, verify and stage.**

```text
node scripts/fetch-helpers.mjs --platform linux --out <cache>            # from the publishers
node scripts/fetch-helpers.mjs --platform linux --out <cache> --from <dir>  # from files already downloaded
node scripts/fetch-helpers.mjs --platform linux --out <cache> --verify-only
node scripts/stage-media.mjs  --platform linux --cache <cache> --out <stage>
```

The cache is `<cache>/<tool>/<dev_folder>/<file>` (`ffmpeg/n9.0.2-39-lgpl-btbn-linux64/`,
`yt-dlp/2026.08.19-linux/`, `quickjs/0.17.0-linux-x86_64/`), the folders
distinct from the Windows ones so one cache can hold both; `VOLTGET_DEV_HELPERS`
names it for the tests. `stage-media.mjs --platform linux` writes `media/` with
each file mode `0755` (recorded as `"mode": "0755"` in `manifest.json`, for the
package to keep) and `NOTICE.txt` with Unix line ends. Without `--platform`
both scripts do exactly what they did for Windows.
`tests/bundle_manifest.rs` checks `media-bundle.linux.json` against
`LINUX_APPROVED` in both directions. No Deno build is approved on Linux.

**How a helper runs on Linux** (`process.rs`):

* *What was hashed is what runs.* Linux has no open that stops a file being
  changed. The helper is opened with `O_NOFOLLOW` (a link is refused), must be
  a regular file, is hashed through that descriptor, and that descriptor is
  what is started (`/proc/self/fd/N`, as `fexecve`). Without `/proc` nothing
  runs. The FFmpeg and QuickJS code that runs is therefore exactly the bytes
  hashed. `yt-dlp_linux` is a PyInstaller bootloader: it finds its own file
  through `/proc/self/exe` (the path of the file it was started from), reads
  its Python archive from there and starts its second process from that path.
  If the file was replaced after the check, that path no longer names the
  hashed file and the bootloader fails; a change written into the same file
  between the hash and the start is not caught (once running, the kernel
  refuses writes to it). In the `.deb` the folder is root's, so only root
  could do either; in a portable folder only the user who owns it.
* *Process group.* Each helper leads its own process group; cancellation,
  timeout, an output flood and dropping the run kill the whole group, which
  takes yt-dlp's second process with it. `PR_SET_PDEATHSIG` ends a helper if
  VoltGet dies without ending it (the bootloader's second process is then
  left to the bootloader).
* *Environment.* `TEMP`, `TMP`, `TMPDIR` and `HOME` are the run's private
  folder (PyInstaller unpacks Python there; nothing of the user's `~/.config`,
  `~/.cache` or `~/.netrc` is read), `LANG=C.UTF-8`, and `PATH=/nonexistent`
  for an approved helper: with no `PATH` at all, Python searches
  `/bin:/usr/bin` and yt-dlp would run a system `ffmpeg` it probes for.
  yt-dlp is never given FFmpeg (no `--ffmpeg-location`; it only extracts) and
  is given QuickJS by its full path.
* *Priority and memory.* Below-normal is `nice` 10. The 4 GiB job limit
  becomes `RLIMIT_DATA` per process (private writable memory, the nearest to
  Windows' committed memory). `RLIMIT_AS` is not used: it counts reserved
  address space (64 MiB per glibc malloc arena, 8 MiB per thread stack), which
  a many-threaded decode can exceed without using the memory.
* *Known limits.* The private folder is in the download's parts folder; if
  that is on a `noexec` mount, `yt-dlp_linux` cannot load the Python it
  unpacks. A helper started from its descriptor shows as its descriptor
  number in `top`'s command name; its command line shows the real path.

**Licence obligations (Linux).** As on Windows: FFmpeg is LGPL-3.0-or-later
(the LGPL and the GPL it builds on ship in `LICENSES/`), `yt-dlp_linux` is
GPL-3.0-or-later as a whole (Unlicense source, GPL parts bundled), QuickJS-NG
is MIT; `NOTICE.txt` names each build, where it came from and its
corresponding source, with the three-year written offer. Open, as for the
Windows bundle: the BtbN builds link in third-party libraries (OpenSSL,
dav1d, libvpx, libxml2, FreeType, HarfBuzz and others) whose BSD/MIT/Apache
notices are not reproduced in `LICENSES/`; the archive carries only FFmpeg's
own `LICENSE.txt`.

## yt-dlp

| | |
| --- | --- |
| Version | 2026.08.19 (latest non-prerelease at acquisition, 2026-09-17) |
| Artifact | `yt-dlp.exe` — official Windows x64 standalone |
| Source | https://github.com/yt-dlp/yt-dlp/releases/download/2026.08.19/yt-dlp.exe |
| Size | 17,840,399 bytes |
| SHA-256 | `66674953fe251b89f4d08c5f0e35e0728679bd67ab3d7d05c0562af101dd3e7a` |
| Checksum verification | **Match** against the release's `SHA2-256SUMS` |
| Signature verification | **Good signature** on `SHA2-256SUMS` (`SHA2-256SUMS.sig`) from "Simon Sawicki (yt-dlp signing key)", RSA-4096 key `AC0C BBE6 848D 6A87 3464 AF4E 57CF 6593 3B5A 7581`, public key taken from the official repository's `public.key`. GnuPG 2.4.9, isolated keyring in the cache folder. The key is not certified by a trust path of ours (GnuPG reports it as `[unknown]` trust); its provenance is the official repository. |
| License | yt-dlp source is Unlicense. The PyInstaller-bundled `yt-dlp.exe` contains GPLv3+ code, so **this binary as a combined work is GPLv3+** (yt-dlp README, "Licensing"; `THIRD_PARTY_LICENSES.txt`). |
| Self-update | Not used. VoltGet never runs `-U`/`--update`. |
| Unpacked build | `yt-dlp_win.zip`, 18,087,041 bytes, SHA-256 `30b4c14aafab6082becff7881e41b76df46dc43ea7633479410a91e29da492bf` (2026-12-28): **match** against the same `SHA2-256SUMS`, whose signature was verified again with the same key. 140 files, each pinned in `crates/voltget-helpers/src/ytdlp_files.rs` and `scripts/media-bundle.json`. |

## FFmpeg

| | |
| --- | --- |
| Provider | gyan.dev (linked from ffmpeg.org's Windows downloads; FFmpeg itself ships no Windows executables) |
| Version | `9.0.1-essentials_build-www.gyan.dev` (gcc 16.1.0, MSYS2) |
| Build type | "release essentials", static, the smallest gyan.dev build with `ffmpeg.exe` and `ffprobe.exe` |
| Source | https://www.gyan.dev/ffmpeg/builds/packages/ffmpeg-9.0.1-essentials_build.7z (34,372,199 bytes) |
| Archive SHA-256 | `49a73bdf0850092a252ac4641d922f3048d63ed113e196cc65ce1e4f7fb33e85` — **match** against the provider's published `.sha256` |
| `ffmpeg.exe` SHA-256 | `72a489eccd008c2ec2c0a5856c5c75bc3d8bbfa90166c4566865c246445e6aa3` |
| `ffprobe.exe` SHA-256 | `19202b23c0043f15ad1b7bce2344f406fd52bd6efd8f995ce02e7392a1cec52f` |
| License | **GPLv3** (`--enable-gpl --enable-version3`; includes libx264, libx265, libxvid and others under GPL). Provider README states "License: GPL v3". |
| Acquisition note | gyan.dev returned intermittent 503 pages during download; the first "archive" and "checksum" received were HTML error pages and were rejected by the checksum/magic-byte checks before anything ran. |

Full configuration line (from `ffmpeg -version`):

```text
--enable-gpl --enable-version3 --enable-static --disable-w32threads --disable-autodetect --enable-cairo
--enable-fontconfig --enable-iconv --enable-gnutls --enable-libxml2 --enable-gmp --enable-bzlib --enable-lzma
--enable-zlib --enable-libsrt --enable-libssh --enable-libzmq --enable-avisynth --enable-sdl2 --enable-libwebp
--enable-libx264 --enable-libx265 --enable-libxvid --enable-libaom --enable-libopenjpeg --enable-libvpx
--enable-mediafoundation --enable-libass --enable-libfreetype --enable-libfribidi --enable-libharfbuzz
--enable-libvidstab --enable-libvmaf --enable-libzimg --enable-amf --enable-cuda-llvm --enable-cuvid
--enable-dxva2 --enable-d3d11va --enable-d3d12va --enable-ffnvcodec --enable-libvpl --enable-nvdec --enable-nvenc
--enable-vaapi --enable-openal --enable-libgme --enable-libopenmpt --enable-libopencore-amrwb --enable-libmp3lame
--enable-libtheora --enable-libvo-amrwbenc --enable-libgsm --enable-libopencore-amrnb --enable-libopus
--enable-libspeex --enable-libvorbis --enable-librubberband
```

Relevant capabilities confirmed: `libmp3lame` (MP3 encode), native `aac`.

## Licensing — open, decided before release

Both binaries as selected are GPLv3 / GPLv3+. Freely downloadable is not the same
as redistributable inside VoltGet's installer. Before any bundling or first-use
download ships, the owner must decide: an LGPL-only FFmpeg build (no x264/x265) or a
separate optional download; license notices and source offers; and whether
yt-dlp is obtained as the GPLv3+ standalone executable or another form.

## Shipping decision, revisited (MP3 Phase J)

Nothing changed in what ships: **VoltGet bundles neither helper**, and no
first-use download exists. This section records the review MP3 asked for, so
the owner can decide with the facts in one place. Nothing below was
externally validated (no legal review, no installer build, no download
measured); anything marked UNPROVEN is an estimate to check.

**What VoltGet actually needs FFmpeg for** (from `voltget-helpers::ffmpeg`
and `media_job.rs`): stream-copy remux and mux (`-c copy`) between TS, MP4,
Matroska and WebM; the concat demuxer for discontinuity joins; the MMS
(`mmsh`/`mmst`) and ASF demuxers for MMS recording; MP3 encoding
(`libmp3lame`) for the MP3 quality; ffprobe plus a short decode of the
opening seconds (`-t 3 -f null`) to validate output, which needs the
decoders of every codec VoltGet passes through (H.264, HEVC, AV1, VP9, AAC,
MP3, Opus, AC-3/E-AC-3, FLAC; all native FFmpeg decoders except AV1, for
which `libdav1d` (BSD) is the usual choice). None of it needs a GPL-only component (x264, x265, xvid, vidstab,
rubberband, ...): VoltGet never encodes video.

| Option | Licence obligations for VoltGet | Integrity | Update path | Packaging |
| --- | --- | --- | --- | --- |
| **A. User installs (today)** | None: VoltGet conveys nothing. | Exact SHA-256 pins, re-hashed before every launch through a locked handle. | A new helper version needs a new pin in `voltget-helpers` and a VoltGet release. | Nothing added. **Gap:** a user's own FFmpeg is almost never the pinned gyan 9.0.1 build, so in practice only users who fetch that exact archive can use MP3, MKV/MP4 choice, separate-track DASH/HLS muxing or MMS. |
| **B. First-use download of the pinned upstream archive** | VoltGet does not redistribute, but it does choose and fetch the build: show the licence (GPLv3 for the gyan build) and where its source is before the user agrees. | The pin is checked on the downloaded archive and on each extracted file, as today. | Same as A (new pin per version). Upstream availability is a risk: gyan.dev served intermittent 503 pages during acquisition. | Nothing in the installer; a consented download of about 34 MB (archive size above). |
| **C. Bundle an LGPL FFmpeg build** | LGPL v2.1+: licence text, notice, and the exact corresponding source (or a written offer) for that build; no GPL components may be enabled. `ffmpeg.exe` stays a separate program VoltGet runs, never linked. | Pin the bundled files exactly as now; sign the installer that carries them. | A VoltGet release per FFmpeg update; security fixes in demuxers matter, because VoltGet feeds FFmpeg downloaded (untrusted) media. | Installer grows by the static `ffmpeg.exe` + `ffprobe.exe` of a minimal LGPL configuration: UNPROVEN size, to be measured on a real build. |
| **D. yt-dlp** | The standalone `yt-dlp.exe` is GPLv3+ as a combined work; bundling it conveys a GPL binary (licence plus source offer). | Pinned like FFmpeg; never self-updated (`-U` is never run). | Video sites change weekly; a pinned yt-dlp ages fast, so bundling implies frequent releases. | About 17.8 MB. |

**Recommendation (owner decision, not implemented):**

1. FFmpeg: option C with a *minimal* LGPL configuration built from source
   (`--disable-gpl --disable-nonfree`, `libmp3lame` and the native decoders
   above, the MMS/ASF/MPEG-TS/MP4/Matroska/WebM (de)muxers, `ffprobe`), its
   configure line and source archived beside the release; option B as the
   fallback if the installer size is unacceptable. Either way, keep the
   exact-hash pins and the launch-time re-check.
2. yt-dlp: stay with option A. Video-site pages are refused by the browser
   bridge whatever is installed (`voltget-browser-bridge` `service.rs`,
   `AddKind::MediaPage`), so bundling it would add a GPL binary for a path
   the product does not offer.
3. Option A's gap is real: if the owner keeps A for FFmpeg, consider letting
   the user approve a build they chose (record its hash in the settings after
   a clear prompt) instead of accepting only the one pinned build. That is a
   security-policy change for the owner, not something this lane made.

## In the product (closure Phase 13)

VoltGet still ships neither helper: redistribution is not settled (see
Licensing). What the product does instead:

* **The user's own copy.** Options › Media shows FFmpeg (with ffprobe) and
  yt-dlp — ready with their version, not set up, found but not an accepted
  build, or not checkable — lists the builds VoltGet accepts, and lets the
  user choose the folder that holds them (`ffmpeg.exe`, `ffprobe.exe`, or a
  `bin` folder inside; `yt-dlp.exe`). The folder is kept in the settings. Only
  *where to look* comes from the user: a file there runs only if it is one of
  the approved builds (the pins below), so choosing a folder cannot make an
  unapproved binary run. A development build still falls back to the cache
  above.
* **Refused when asked for, not failed later.** A request that needs a
  helper VoltGet cannot run is refused at once with the reason — MMS
  recording and MP3 need FFmpeg; a video-site page needs yt-dlp — whether it
  comes from Add, a batch or the browser. A stream that keeps video and audio
  apart still says "needs FFmpeg" before anything is fetched. The extension
  marks DASH items "Needs FFmpeg in VoltGet" when the app does not list the
  `ffmpeg` feature.
* **Checked again at every launch.** Each run opens the helper with no
  sharing for writing or deleting, hashes it again through that handle, and
  starts it only if it is still the approved build; the handle is held until
  the process ends, so the file cannot be replaced between the check and the
  run (`process::run_binary`). The start-up check (the Options page's status)
  hashes each helper once, in the background.
* **yt-dlp is shown, not offered.** Video-site pages are refused by the
  browser bridge whatever is installed; the Media page says so rather than
  implying a feature.

## Approval pins

VoltGet runs a helper only if its SHA-256 is on the approved list in code
(`voltget-helpers`), and it re-checks the version the binary reports. A binary
that is missing, replaced, corrupted or a different version is refused with a
clear "needs FFmpeg / yt-dlp" or "not an approved build" error.

## The file a stream becomes

A stream download's request carries a **file type** (`MediaContainer`),
chosen in Add Download (*File type*) and absent, meaning Automatic, from
every other source (the browser, a batch, the local API):

| Choice | One track (an HLS `.ts`, a DASH `.m4a`) | Separate video and audio | Needs FFmpeg |
| --- | --- | --- | --- |
| **Automatic** (default) | a transport stream whose codecs fit MP4 is copied into `.mp4` (`.m4a` for audio); anything else, or no FFmpeg, is kept as delivered | combined into the container their codecs fit (MP4, WebM, else MKV) | no — without it the file is kept as delivered |
| **As delivered** | published untouched | as Automatic | only to combine |
| **MP4** | copied into MP4 (M4A for audio); **refused** with the codecs named when they do not fit MP4 | copied into MP4, or refused the same way | yes — refused when asked for without it |
| **MKV** | copied into Matroska | copied into Matroska | yes |

Nothing is re-encoded by a file type: every choice is a stream copy
(`ffmpeg::remux_copy`, `ffmpeg::mux_copy`), so quality and length are those
delivered. The only encode is the **MP3** quality, which the user picks as
such. MMS recordings are ASF whatever the choice.

Every output is made in the parts folder and checked with ffprobe and a
decode (`validate_playable`) before it takes its name; a failed or refused
one leaves nothing beside the user's files. Automatic only *tries* the copy:
if FFmpeg cannot remux the stream, the delivered file, already checked, is
published instead. A chosen MP4 or MKV that fails is a failed download
(`ContainerUnfit` is shown as *Rejected*, with the reason).

MP4's codecs are H.264, HEVC, AV1 and MPEG-4 Part 2 for video; AAC, MP3,
AC-3, E-AC-3, ALAC, Opus and FLAC for audio (`Container::mp4_for`). The MP4
muxer adds AAC's ADTS-to-MP4 header filter itself, and only for AAC, so MP3
or AC-3 audio in a transport stream copies too.

**What was done is recorded** on the finished download
(`DownloadDetails::media_output`: the delivered container(s), the published
one, and `kept` / `remuxed` / `muxed` / `encoded`) and shown in Properties ›
Source as *Media file*, for example "MP4, copied from TS without
re-encoding".

**Conversion after the download** (turning a finished file into another
format) is not offered: VoltGet converts only what the user asks for when
adding (the file type, or MP3), never silently and never later.

Tests: `tests/media_pipeline.rs` with the real, approved FFmpeg —
`an_hls_transport_stream_becomes_mp4_by_stream_copy_unless_told_otherwise`
(Automatic `.ts`→`.mp4` with H.264/AAC copied, As delivered `.ts`, MKV, and
MPEG-2 video: Automatic keeps `.ts`, MP4 is refused and writes nothing),
the DASH test (MKV chosen; `mp4+m4a`→`mp4` recorded as muxed; MP3 as
encoded) and the discontinuity test (As delivered is byte-exact; Automatic
remuxes both sides into one playable MP4). Without helpers
(`tests/media.rs`): Automatic keeps `.ts` and says so; MP4 and MKV are
refused before anything is created. Renderer (`test/stream.test.tsx`): the
picker, MP4/MKV disabled with the reason when FFmpeg is not ready, and the
Properties row.

## Live streams (MP3 Phase J)

A live HLS playlist (no `EXT-X-ENDLIST`) or a dynamic MPD has no end to
download to, so it is **captured** (`media_job/live.rs`). The planners
choose the tracks as for on-demand media (quality, audio language; DRM
refused); then one tracker per track (`voltget_media::live`) follows the
manifest. An EVENT playlist starts from its beginning, a sliding window at
its live edge.

* **Progress is what was kept.** A segment counts once it is whole on disk
  and recorded; the download has no total while capturing, so no
  percentage and no time left are shown: Progress says *Live · 4 min 12 sec
  captured*, and the list says *Live*.
* **Stop and Keep** (Progress window; `stop_capture`) ends the capture and
  makes the segments already kept into the file, which is then finished as
  any stream is (joined, checked, published). Pause keeps them on disk;
  Cancel discards them. Not on the local API.
* **Started again** (after a pause, a queue stop, VoltGet closing or a
  crash), a capture continues after the last segment it kept, found by
  sequence number or media time, never by address. What the stream no
  longer offers meanwhile is recorded as missed. This is a new stretch of
  the same file, not a byte-identical resume, and the record counts it.
  If the stream ended meanwhile, what it still offers is taken and the
  capture ends: kept segments are never replanned away. If it cannot be
  read at all any more (gone, or its address expired), what was kept is
  finished into the file and the record says the stream stopped answering;
  the capture's state keeps what its tracks are, so this needs no manifest.
  A capture that ended and failed to finish is finished again the same way.
* **Failures.** A reload that fails is tried again on the tracker's
  backoff, until about a minute of failing; a segment that cannot be
  fetched is recorded as failed and the capture goes on (six in a row end
  it). DRM appearing in a later reading, or an HTTPS stream naming a plain
  HTTP segment or key, ends the capture at once; nothing protected or
  insecure is fetched, and what was kept before is still the file.
* **The record** (`DownloadSummary::capture`, persisted with the job; shown
  in Properties › Origin as *Live capture*): time kept, segments, segments
  or time missed, segments that failed, restarts of the stream, restarts of
  the capture, and why it ended (the stream ended, stopped by you, stalled,
  the 24-hour limit, the stream stopped answering). Counts and media time
  only. Nothing kept is a failure, `media_live_nothing_captured`, or the
  refusal that ended it (DRM).
* **On disk** the capture's state (`live/capture.json` in the job's parts
  folder) holds counts, sequence numbers and media times; segment
  addresses, which may be signed, stay in memory.
* **Joining.** Each stretch (a discontinuity, a gap, a new initialization
  section, a restarted capture) is its initialization section and its
  segments. A transport stream joins byte for byte; fragmented MP4 stretches
  are joined by FFmpeg so their timestamps follow on, and without FFmpeg
  byte for byte, which keeps every kept segment.

Tests: `crates/voltget-app-api/tests/live_capture.rs` (a window that
slides, skips and ends; Stop and Keep with a failing reload in the middle;
pause and continue; quit and continue; a stream that ended while paused;
DRM appearing, before and after anything was kept; an HTTPS capture with
AES-128 that meets a plain HTTP segment; live DASH with `$Number$`), the
trackers' resume tests in `crates/voltget-media/tests/live*.rs`, and
`test/liveCapture.test.tsx` for the Progress window, the list and
Properties. Real live streams: UNPROVEN (owner approval needed).

## Playlists and channels (ENG-083)

A playlist or a channel page is listed, not downloaded: the user chooses the
videos, and each chosen one becomes its own download of its own page.

* **Listing** (`VoltGetCore::list_media_playlist`, Tauri
  `list_media_playlist`): yt-dlp with the single-video arguments except
  `--yes-playlist` for `--no-playlist` and `--playlist-end N` before `--`
  (`ytdlp::playlist_arguments`), flat, so nothing about the videos is
  extracted. It runs under the same confinement as an analysis: the policy
  proxy that refuses this computer (given in the environment as `http_proxy`,
  `https_proxy` and `all_proxy`, never as an argument), the user's adapter rules, a private
  window's cookies never written, any cookie file removed at once, approved
  helper builds only. A page that is one video is refused ("this page is one
  video, not a playlist").
* **What a listing holds** (`ytdlp::parse_playlist`): at most 500 entries
  (`MAX_PLAYLIST_ENTRIES`; `truncated` says there were more); each one an
  `http(s)` page with a host and no user name or password, at most 4096
  bytes, listed once; titles without control characters, at most 200
  characters; ids printable ASCII, at most 128. An entry that is itself a
  playlist (a channel's tab) or not a web page is counted in `skipped`, not
  followed.
* **Downloading** (`VoltGetCore::create_playlist_downloads`, Tauri
  `create_playlist_downloads`): 1–500 chosen entries, one quality for all
  (best video, original audio or MP3), an optional full-path folder and
  queue, started or only added; one store write for them all. Each entry is
  checked again (a web page, listed once) and refused on its own, and each
  download is a video page like any other: when it starts it is read again
  by itself, so its formats, its sign-in and its DRM check are its own, and a
  protected video in a playlist is refused like any other.

Tests: `ytdlp` unit tests in `crates/voltget-helpers` (the arguments; a
listing with nested playlists, non-web and login addresses; caps; not a
playlist) and `crates/voltget-app-api/tests/playlist.rs`, where the Core
lists through a real process (`voltget-fake-ytdlp`, approved by its hash for
the test only): the arguments it was given, the checked listing, the cap, a
single video refused, no work folder left, and the per-entry refusals and
created page downloads. With a real yt-dlp against real playlists: UNPROVEN
(needs the helper and owner approval). The window to choose from is the Phase 4 renderer's
(`P5-UI-CONTRACT.md`).

## HTTP/2

Segments, keys and playlists are fetched by the same engine as files, which
offers HTTP/2 first over TLS. `an_hls_stream_over_http2_decrypts_and_shares_connections`
(`tests/media.rs`) serves an AES-128 HLS stream from a TLS origin that agrees
h2: every connection was HTTP/2, the twelve segments and the key shared them
(14 requests over 2 connections), the key was fetched once and every
segment decrypted in order.
