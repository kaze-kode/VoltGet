# VoltGet on Linux

What the Linux packages support, how they differ from VoltGet for Windows, and where each statement was checked.
Building: `packaging/linux/BUILDING.md`. For users: `packaging/linux/README-LINUX.txt`.

## Supported systems

| | Supported | Checked |
|---|---|---|
| Processor | x86-64 | yes |
| C library | glibc 2.35 or newer (Ubuntu 22.04, Debian 12, Fedora 36 and later) | Ubuntu 22.04 only |
| `.deb` | Ubuntu 22.04 and later, Debian 12 and later (amd64) | Ubuntu 22.04: install, upgrade, remove, purge, install again |
| `.tar.gz` | any distribution with that glibc, OpenSSL 3 and fontconfig | Ubuntu 22.04, from paths with spaces, accents, Arabic letters and quotes |
| X11 | yes | Openbox on a virtual screen, in an emulated machine |
| Wayland | built in (winit), the default when the session offers it | **not checked** |
| GNOME, KDE | their services are used (below) | **not checked** on a real desktop |
| arm64, rpm, AppImage, Flatpak, Snap | **not supported**, not built | - |

Why the other formats are not made: an rpm and an AppImage would hold the same programs but need their own install,
upgrade and desktop checks on systems that were not available; a Flatpak or Snap would put VoltGet in a sandbox that
cannot start the browser's helper or write to any folder the user picks, which is a design change; arm64 needs its own
libtorrent, helper builds and an arm64 machine.

## Compared with Windows

"Same": the code is shared. "Linux": its own implementation. "None": does not exist on Linux, and VoltGet says so.

| Area | Windows | Linux |
|---|---|---|
| Downloads: segments, resume, limits, queues, scheduler, categories, rules | yes | Same |
| Data quotas | approximate | approximate, less exact: up to 24 % over and 22 % under in short paused test downloads on the emulated machine (B-25). **Not a strict limit** |
| HTTP/1.1, HTTP/2, HTTP/3, FTP, FTPS, MMS | yes | Same |
| Torrents and magnet links (libtorrent 2.1.2) | yes | Same |
| Several network adapters at once | by adapter | Linux: `SO_BINDTOIFINDEX`, else `SO_BINDTODEVICE`; refused when neither is allowed |
| Video and audio pages, joining, converting | FFmpeg, yt-dlp, QuickJS | Linux builds of the same versions, pinned by SHA-256 |
| Browser extension | Chrome, Edge, Brave, Opera, Vivaldi, Firefox | The same and Chromium. Not Snap or Flatpak browsers (their sandbox cannot start the helper; Options names them) |
| Saved logins | DPAPI, per purpose | Linux: ChaCha20-Poly1305 with a key in the desktop's keyring (Secret Service). Without a keyring nothing secret is saved |
| Certificates | the system's check, with revocation and missing intermediates | the system's trusted roots, dates, names and signatures. **No revocation check, no fetching of a missing intermediate** |
| System proxy | WinINet, PAC, automatic | environment, GNOME, KDE. An HTTP proxy is used. SOCKS5, https://, PAC and automatic settings are **refused with a message**, never passed over |
| Proxy sign-in with the Windows account | yes | None |
| Updates | signed update, started through the installer | The same signed updates. `.deb`: `apt-get`, behind the desktop's password (`pkexec`, `voltget-install-update`). `.tar.gz`: its own folder, file by file, put back if anything fails. Other copies do not update themselves. There is no package repository |
| Start at sign-in | registry | Linux: XDG autostart entry |
| Keep awake, sleep, hibernate, shut down | yes | Linux: logind; only what the system allows is offered |
| Tray icon | yes | Linux: StatusNotifierItem; without such an area the window closes and minimises normally |
| Notifications | yes | Linux: the desktop's notification service |
| Opening a finished program | SmartScreen and a question | a question before a program, script or launcher is opened |
| Virus scan | Microsoft Defender, or another scanner | None built in. ClamAV or another scanner by choice |
| Mark of the Web | `Zone.Identifier` | `user.xdg.origin.url` (the site only). Nothing warns because of it |
| Writing to a file that is downloading | shut out (sharing modes) | possible: the finished file is checked whole before it gets its name |
| Unfinished data on another disk | private folder with an ACL | private folders (0700) of the user's own, opened without following links |
| Archives | 7-Zip | 7-Zip 21.07 or later (`7zz`); p7zip 16.02 refused. RAR needs the 7-Zip RAR part, which Debian and Ubuntu package separately (`7zip-rar`, not in Ubuntu 22.04) |
| Clipboard watching | event driven, honours "do not record" marks | checked once a second; **cannot see those marks** |
| Metered networks, wake timer, colour picker, Explorer menu | yes | None, and not shown |
| Languages | 25 | the same; texts that named Windows have Linux wording in all of them (machine translated) |

## What the gaps mean for security

- **Revocation.** A certificate that was revoked but is otherwise valid is accepted, as by most Linux command-line
  programs. Pinned helpers and checksums the user enters do not depend on it.
- **No shut-out of other writers.** A program of the same user can change a file while it downloads. It could change
  any of the user's files anyway; blocks are checked again before the file is published.
- **The origin attribute does not warn.** The question before opening a program is VoltGet's own and applies only to
  opening from VoltGet. A torrent's files are never left executable.
- **No keyring, no saved secrets.** VoltGet asks again after a restart rather than writing a key in a file.
