# Building VoltGet

The engine is a Rust workspace; the window of Windows and Linux is a Rust project of its own (`apps/slint-native`), so are
the installer (`apps/installer`) and the Android app (`apps/android`, Kotlin). `apps/desktop` holds the shared texts and
icons, and an older window that is not shipped.

## What you need

- Rust 1.98 or later. On Windows also the Visual Studio C++ build tools and CMake.
- libtorrent 2.1.2 as `native/ports` patches it, built once with vcpkg: `native/build-native.ps1`. Point
  `VOLTGET_LIBTORRENT_ROOT` at the result.
- Node.js 22 or later and Python 3.10 or later for the packaging scripts.

## Windows

```powershell
cargo build --release -p voltget-cli -p voltget-nm-host
cd apps/slint-native; cargo build --release
```

`node apps/installer/scripts/build-setup.mjs --final` makes the installer from a clean checkout. It needs the media
helpers, which `node scripts/fetch-helpers.mjs` downloads and checks against the pinned SHA-256
([docs/INSTALLER-ENGINEERING.md](docs/INSTALLER-ENGINEERING.md)).

## Linux and Android

[packaging/linux/BUILDING.md](packaging/linux/BUILDING.md) and [docs/android/BUILD.md](docs/android/BUILD.md).

## Tests

```sh
cargo test --workspace
cd apps/slint-native && cargo test
```

Some engine tests need features that open test-only doors, and never belong in a release:
`voltget-core/test-trust-roots,voltget-core/test-dns-faults,voltget-core/test-session-hooks,voltget-app-api/torrent-multiwan`.

## Updates in your own build

A build has KazeKode's public key and addresses from `apps/desktop/src-tauri/updater.json`. If you distribute a changed
version, put your own there, or empty the key: then your build never looks for updates. [docs/UPDATER.md](docs/UPDATER.md).
