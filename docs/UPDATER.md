# Updates

VoltGet finds, downloads, verifies and installs its own new versions on Windows, Linux and Android. A package is
installed because its signature verifies against the public key built into VoltGet, never because of where it came
from. Unfinished downloads, settings, history and logins are not touched, and a failed update leaves the installed
version as it was.

**A build without a public key never looks for updates and says so.** `apps/desktop/src-tauri/updater.json` holds the
addresses and the key, the owner's since 2026-12-28 (section 3).

## 1. How it fits together

```
manifest    GitHub: releases/download/updates/<target>.json     fallback: voltget.kazekode.com/updates/stable/<target>.json
   |        signed as a whole; for one platform and architecture
package     GitHub: releases/download/<tag>/<file>              fallback: voltget.kazekode.com/downloads/<tag>/<file>
   |        size, SHA-256 and signature are in the signed manifest; the signature also names the version
staging     <app data>/state/updates     downloaded as .part (resumable), verified, renamed, verified again to install
install     Windows: VoltGet Setup   .deb: apt-get, as root   .tar.gz: its own folder   Android: the system's installer
```

| Piece | Where |
|---|---|
| Sources, manifest, signatures, staging, states, schedule, the four choices | `crates/voltget-update` |
| Network (the user's proxy, VoltGet's TLS), what is running now | `crates/voltget-app-api/src/update_job.rs` |
| Media tools (yt-dlp) | `crates/voltget-app-api/src/media_components.rs` |
| Windows and Linux: dialog, notices, when to install, restart | `apps/slint-native/src/updater.rs` |
| Linux: folder replacement; the program that installs a `.deb` as root | `crates/voltget-update/src/launch.rs`, `src/bin/voltget-install-update.rs` |
| Android | `apps/android` (`docs/ANDROID.md`) |

Targets: `windows-x86_64`, `linux-x86_64` (one manifest, both packages), `android-aarch64`, `android-x86_64`. Each
manifest is published by itself, so each platform is released when it is ready, with its own version and build.

### The fallback

The fallback is asked only when the first source is **unavailable**: no connection, a timeout, a server error, too many
requests, or nothing there. A manifest or package that is there and fails a check ends the attempt. It is never
retried from the other source.

### The user's choice

| Choice | What happens |
|---|---|
| Automatic | Downloads, then installs when nothing runs and VoltGet has not been in front for 5 minutes. Where the system asks first (`.deb`, a Windows installation for all users, Android) it behaves as the next one |
| Download | Downloads, then asks |
| Notify (default) | Says that there is a new version |
| Manual | Nothing until *Check for Updates* is pressed |

Nothing is downloaded unasked over a connection that is paid for by the byte, as the system reports it. A download the
user starts goes through.

VoltGet looks a minute after it starts and then 24 hours after the last successful look; a failed look is repeated after
six hours. *Remind Me Later* brings the notice back the next day. Nothing is installed while a download, torrent,
extraction or scan runs, unless the user presses *Install now*: then they are paused with their progress saved and carry
on afterwards. The choice is in `updater.json` in the app's data and survives updates.

### Android

VoltGet asks for the package of its own processor architecture and hands it to the system's installer, which asks the
user. The first time, Android also asks whether VoltGet may install apps. With that permission, Android 12 and later
replace VoltGet without a question, which is what the automatic choice does once VoltGet is off the screen and nothing
runs. The first look comes 15 seconds after a start. A download begins by itself on an unmetered network only. The package has to be signed with the same
app key and have a higher version code, or Android refuses it. The daily look is a job of the system: it keeps to
Doze and runs when Android allows. The bundle for an app store (`-PVOLTGET_STORE=true`) has neither the updater nor
the permission to install: the store updates it.

## 2. The manifest (schema 1)

```json
{ "payload": "<the JSON below, as text, exactly as it was signed>", "signature": "<base64 of a minisign signature>" }
```

| Field | Meaning |
|---|---|
| `schema` | 1. Anything else is refused |
| `product`, `channel`, `platform`, `arch` | `VoltGet`, `stable`, and whom it is for. Another platform's manifest is refused |
| `serial` | Unix time of signing. A manifest older than one already accepted is refused (replay) |
| `version` | `MAJOR.MINOR.PATCH`. Never lower than what is installed |
| `build`, `build_number` | The revision it was built from; on Android the version code |
| `released`, `notes` | Date and release notes, shown as plain text |
| `packages[]` | `format` (`nsis`, `deb`, `tar.gz`, `apk`), `url`, `mirror_url`, `size`, `sha256`, `signature` |

A package is **newer** when its version is higher. On Android it is newer when its version code is higher, which the
system requires. A second build of the same version is therefore never offered on Windows or Linux: users who have
1.0.0 get the next one when it is called 1.0.1.

Signatures are minisign (Ed25519), the format `tauri signer` also writes. The signed comment of a manifest names the
component and version, that of a package its version, so neither can stand in for another.

## 3. The signing key (once, by the release owner)

The private key decides what every copy of VoltGet accepts as an update. Make it on your own computer. Nobody else
needs it, and nothing here uploads it.

1. Choose a folder outside the repository, for example an encrypted drive, and run:

   ```
   cargo run --release -p voltget-update --features sign --example release_sign -- keygen --out <that folder>
   ```

   It asks for a password on the screen and writes `voltget-update.key` (private) and `voltget-update.pub` (public).
2. Copy `voltget-update.key` to a second, offline place, and keep its password in a password manager. **If the key or
   its password is lost, installed copies can never be updated automatically again.** Every user would have to download
   a new version by hand.
3. Put the text of `voltget-update.pub` into `pubkey` in `apps/desktop/src-tauri/updater.json` and commit it. It is
   public.
4. Build the packages. The key cannot be added to a package that has been built.

If the private key may have leaked: make a new one and release a version, signed with the old key, that has the new
public key in it. Whoever holds the old key can sign updates for every copy that has not taken that version.

This key is not a Windows code-signing certificate and not the Android app key:

| Key | Proves | Without it |
|---|---|---|
| Update key (this) | VoltGet's own updates and media tools | No updates |
| Authenticode certificate | The publisher, to Windows | The setup is unsigned: Windows shows "Unknown publisher", SmartScreen warns until the file is known, and some company computers refuse it. Updates still work, since they do not depend on it |
| Android app key | That an APK comes from the same maker as the installed one | Android refuses the update. It can never be changed for installed copies without losing their data |

## 4. Publishing a version

1. Set the version (`node scripts/version.js set X.Y.Z`), commit, run the checks, build each package from that commit.
2. Sign on the computer that has the key, once for each platform released:

   ```
   cargo run --release -p voltget-update --features sign --example release_sign -- app --key <voltget-update.key> \
     --target windows-x86_64 --version X.Y.Z --build <revision> --github Kaze-Kode/VoltGet \
     --site https://voltget.kazekode.com --tag vX.Y.Z --notes notes.txt \
     --package VoltGet_X.Y.Z_x64-setup.exe --out <folder>
   ```

   Linux: `--target linux-x86_64` with two `--package`, the `.deb` and the `.tar.gz`. Android: `--target
   android-aarch64` or `android-x86_64`, with `--build-number <version code>`.
   Before it writes the manifest, it reads it back as VoltGet will.
3. Check the result without the private key:
   `cargo run -p voltget-update --example verify_release -- …` (its first lines show the arguments).
4. Upload the packages first: to the GitHub release `vX.Y.Z`, and to `downloads/vX.Y.Z/` in the fallback bucket.
   Released files are never replaced; the site lets browsers keep them for a year.
5. Upload the manifest last: to the GitHub release with the fixed tag `updates` (marked *pre-release*, so it never shows
   as the latest version), and to `updates/stable/` in the bucket. This is the moment it is offered to users.

**Withdrawing a version.** Publish a newly signed manifest for the previous version. Copies that did not update stop
being offered the bad one. Copies that did are not taken back: release a higher version.

## 5. A new yt-dlp

Video sites change, and yt-dlp follows. It is updated by itself, between versions of VoltGet, from official builds only.

1. Download `yt-dlp_win.zip` (and `yt-dlp_linux.zip`), `SHA2-256SUMS` and `SHA2-256SUMS.sig` from yt-dlp's release page.
   Verify the list's signature with yt-dlp's public key: `gpg --verify SHA2-256SUMS.sig SHA2-256SUMS`.
2. `python scripts/media-tool-payload.py …` holds the zip to that list and describes every file in it.
3. `release_sign tool --key … --payload yt-dlp-windows-x86_64.payload.json --out <folder>` signs that description.
4. Upload the unchanged zip under the name the script prints, then the signed `yt-dlp-<platform>-x86_64.json`: to the
   GitHub release with the fixed tag `media-tools`, and to `media-tools/` in the bucket.

VoltGet checks the signature, the archive and each file, refuses a file that is not listed, tries the new build on a
local page, and only then uses it. The one before it stays, for *Go back to the previous version*. yt-dlp's own updater
is never run. FFmpeg and QuickJS change only with VoltGet itself.

The browser extension is updated by the browser's own store once it is published there; VoltGet never replaces it in a
browser. The copy in VoltGet's folder comes with each version.

## 6. What is checked

* The manifest: at most 64 KiB, its signature, its component, platform and channel, its serial, its fields.
* Addresses: HTTPS, the source's own host and folder, no user names, no ports, the right file ending.
* The package: its exact size, its first bytes, its SHA-256, its signature, the version the signature names. All of it
  again just before installing, through a handle that keeps the file from being changed on Windows, and in a copy that
  only root can write for a `.deb`.
* `voltget-install-update` (the `.deb`) trusts nothing it is given. It verifies the signature itself with the key it was
  built with, and accepts only the package `voltget`, for this architecture, newer than the installed one.
* The new Linux folder's program has to start before it takes the old one's place.
* No command line is built from text that came from outside, no shell is used.
* Notes are plain text; control and direction-changing characters are removed.
* A release build has no test address and no way to accept plain HTTP. The variables `VOLTGET_DEV_UPDATE_*` exist in
  debug builds only.

What is left to the operating system: another program that already runs as the same user can change files in a portable
folder, with or without an update.

## 7. When something is interrupted

| While | Next start |
|---|---|
| downloading | Carries on where it stopped, when the server still has the same file; else from the start |
| ready | Verified again, then offered again |
| Windows: the installer did not finish | The installer puts the old version back; VoltGet says so and offers the update again, never by itself |
| Linux folder: stopped halfway | Each file is exchanged in one step, the program itself last. What was left over is removed. A power cut in these few moments can leave some files of each version: unpack the download again over the folder; data is elsewhere |
| `.deb` | `apt` and `dpkg` as for any package |

## 8. Trying it

Debug builds only: `VOLTGET_DEV_UPDATE_MANIFEST` (and `_MIRROR`), `_PUBKEY`, `_VERSION` (a pretend current version),
`_FIRST_CHECK` (seconds). `cargo run -p voltget-update --features test-support --example qa_update_server` serves signed
test releases, good and bad, with a key made at its start.

For a packaged build, set `VOLTGET_UPDATER_PUBKEY`, `VOLTGET_UPDATER_GITHUB` and `VOLTGET_UPDATER_SITE` while building:
a test key and test addresses, never in a package that is published.
