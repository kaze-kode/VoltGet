# Versioning

VoltGet has **one release version**, `MAJOR.MINOR.PATCH`, and every part of a
release carries it:

| Where | What reads it |
|---|---|
| `Cargo.toml` `[workspace.package] version` | **The authority.** Every crate, including the native messaging host (`voltget-nm-host`) |
| `apps/desktop/src-tauri/Cargo.toml` | The app: About, the updater's current version, the installer (Tauri takes it; `tauri.conf.json` has no version of its own) |
| `apps/desktop/package.json`, `package-lock.json` | npm metadata |
| `extensions/browser/manifest.json` | The extension shipped with the release, and its store zips |

`node scripts/version.js set X.Y.Z` writes all of them; `node scripts/version.js`
checks they agree and exits 1 if not. A shell test
(`updater.rs` `the_app_is_the_release_version_everywhere`) fails the build on
any drift, so a number edited by hand cannot ship.

## What is not a release version

* **The browser wire protocol** (`PROTOCOL_VERSION` in `voltget-browser`,
  and the `features` the host negotiates). That is compatibility: an additive
  change adds a feature, and only an incompatible one raises the number. An
  extension and an app from different releases work together whenever their
  protocol does. Nothing ever compares release numbers to decide that.
* **Data formats.** The job store, the resume manifest and the settings each
  carry their own format version, and read older ones.
* **The helpers** (FFmpeg, yt-dlp) and 7-Zip are other projects' versions,
  pinned or checked where they are used.

## When the number moves

* **PATCH:** fixes, with nothing a user or a stored file must adapt to.
* **MINOR:** new features. Additive changes to settings, stores and the wire
  protocol, read back by the previous release's formats where that is
  promised.
* **MAJOR:** a change that drops something, or a format a previous release
  cannot read.

Pre-release suffixes (`-beta.1`) are not used: browser stores accept only
dotted numbers, and the updater orders releases by `MAJOR.MINOR.PATCH`.

## The extension's number, once

Until the closure pass the extension had its own number (3.1.0) while the app
was 0.1.0. The two are now the same: the extension ships inside the app's
installer and is built from the same commit, so two unrelated numbers only
said less. It was reset to the release version before any store publication,
so no store listing ever saw the higher number. From here on the extension's
number only moves forward, with the release. A store requires that.
