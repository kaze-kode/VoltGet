# Linux QA harness

Scripts that run inside a Linux test machine (Ubuntu 22.04 or later). They need `dbus`, `gnome-keyring`,
`xvfb`, `openbox`, `xdotool`, `imagemagick` and `x11-utils`. Tests that need them also want `7zip` and the pinned media
helpers (`VOLTGET_DEV_HELPERS`, laid out by `scripts/fetch-helpers.mjs --platform linux`). They were moved here from the round 96 tool
folder; machine paths are parameters now.

| Script | What it does |
|---|---|
| `run-all.sh <target> <run> [crate…]` | Runs every test program of a cross-built target, one line each, inside a session bus with an unlocked keyring. |
| `rerun-failed.sh <target> <prev> <new>` | Runs again the programs a run did not pass. |
| `run-tests.py` | Runs one crate's programs. It needs `VG_BUILD_WORKTREE` (the Windows worktree path the programs were built in) and `VG_BUILD_TARGET_ROOT` (the cargo target root), so the paths compiled into cross-built tests resolve. |
| `gui-session.sh <binary> <steps>` | Starts Xvfb **with the Openbox window manager**, a session bus and the application, then plays a list of shell steps (`shot NAME` takes a screenshot). A window manager is required: without one, X11 keyboard focus never moves to a second window (round 96, 2026-12-11). |
| `native-host-check.py register\|refuse\|pair\|handoff\|unregister` | Checks the browser helper as a browser would use it: the manifest where browsers look for it, native messaging with the packaged host, pairing with the running application, and a handed-over download. It stands in for the browser; it is not an end-to-end test with one. |
| `package-check.sh <packages> <packaging/linux> [<earlier .deb>]` | Checks both packages: checksums, contents, ELF hardening, the validators, install, upgrade, removal and reinstallation with the user's data compared each time, and the portable folder from paths with spaces, other scripts and shell characters. It uses `sudo apt-get`: run it in a test machine only. |
| `vpn-route.py <programs> <result.json> [--expect-leaks]` | Which way downloads leave the computer while a VPN is up: application, torrent and command line, with a real WireGuard device and a TUN device, and the routes wg-quick and OpenVPN put in place. It needs `route_fetch` (an example of `voltget-app-api`) and `voltget-cli`, `sudo`, and two spare network cards on a cable of their own: start QEMU with `-netdev hubport,id=c1,hubid=7 -device virtio-net-pci,netdev=c1,mac=52:54:00:aa:00:01 -netdev hubport,id=c2,hubid=7 -device virtio-net-pci,netdev=c2,mac=52:54:00:aa:00:02`. |
| `summarise.py`, `triage.py` | Summarise and group failures. |
| `stop-runs.sh` | Stops running batches (call it on its own). |

## What this does not cover

Results from Xvfb and Openbox under software emulation are **emulated X11 only**. They are not evidence
for GNOME, KDE or Wayland on real hardware.
