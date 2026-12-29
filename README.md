<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/voltget-logo-dark.svg">
    <img src=".github/assets/voltget-logo-light.svg" alt="VoltGet" width="320">
  </picture>
</h1>

<p align="center">
  <b>VoltGet V1.0.0 Final by KazeKode</b><br>
  A free, open-source download manager for files, videos and torrents.<br>
  <i>Engineered to Flow.</i>
</p>

<p align="center">
  <a href="https://github.com/Kaze-Kode/VoltGet/releases/latest"><b>Download</b></a> ·
  <a href="docs/RELEASE-NOTES-1.0.0.md">Release notes</a> ·
  <a href="BUILDING.md">Build</a> ·
  <a href="#support-voltget">Support</a>
</p>

<p align="center">
  <a href="https://ko-fi.com/kazekode"><img src=".github/assets/support-voltget.svg" alt="Support VoltGet on Ko-fi" height="44"></a>
</p>

A download manager for Windows, Linux and Android. It splits a file over several connections, can use more than one
internet line for one file, takes downloads over from your browser, and carries on where it stopped.

- **Volt Boost** finds how many connections really help, and stops adding them when they do not.
- **Multi-WAN** shares the parts of one web download between the network adapters you allow.
- **Files you can trust.** Resumed parts are compared with the server's, and a file you have a SHA-256 for is checked whole.
- **Browser and video.** An extension for Chrome, Edge, Brave and Firefox hands over downloads and offers the formats a
  page's unprotected video really has, HLS and DASH included. VoltGet does not bypass DRM or access control.
- **Torrents**, speed limits, categories, and 25 languages (18 on Android). Queues with their own hours have screens on
  Android; on Windows and Linux they are reached from the command line.
- **Command line and MCP.** Scripts, and AI agents if you allow them, use the VoltGet that is running. Off by default.
- **Signed updates** that you decide about.

Website: [voltget.kazekode.com](https://voltget.kazekode.com)

## Install

Download from [Releases](https://github.com/Kaze-Kode/VoltGet/releases). The same files are on
`voltget.kazekode.com/downloads/`.

| System | File | Needs |
| --- | --- | --- |
| Windows | `VoltGet_1.0.0_x64-setup.exe` | 64-bit Windows 11. Windows 10 is expected to work and has not been tested |
| Ubuntu, Debian | the `.deb` | Ubuntu 22.04, Debian 12 or later, x86-64 |
| Other Linux | the `.tar.gz` | glibc 2.35, OpenSSL 3, fontconfig, x86-64 |
| Android | the `.apk` for your phone, or the universal one | Android 8 or later |

**The Windows installer has no Windows certificate yet**, so SmartScreen says that the publisher is unknown. Compare the
file's SHA-256 with the one on the release page first:

```powershell
Get-FileHash .\VoltGet_1.0.0_x64-setup.exe -Algorithm SHA256
```

On Linux:

```sh
sha256sum -c SHA256SUMS --ignore-missing
sudo apt install ./voltget_*.deb
```

VoltGet looks for updates after its start and once a day, and tells you. Options › Updates has the other choices.

## Build

See [BUILDING.md](BUILDING.md). [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) explains how the parts fit together.

## Help

- A bug or an idea: [open an issue](https://github.com/Kaze-Kode/VoltGet/issues). Leave out private links and passwords.
- A security problem: **not** in an issue. See [SECURITY.md](SECURITY.md).
- A change: [CONTRIBUTING.md](CONTRIBUTING.md).

## Support VoltGet

VoltGet is free software. If it is useful to you, a voluntary contribution on [Ko-fi](https://ko-fi.com/kazekode) helps to
sustain its development and maintenance.

## Licence

Copyright © 2026 KazeKode. VoltGet is free software under the [GNU Affero General Public License](LICENSE), version 3 only
(`AGPL-3.0-only`): you may use, study, share and change it. Whoever distributes a changed version, or lets others use one over
a network, must offer its source under the same licence. There is no warranty.

The libraries VoltGet is made of keep their own licences ([THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt)). The window is
made with [Slint](https://slint.dev), used here under GPL-3.0-only, which may be
combined with the AGPL. The names VoltGet and KazeKode and their logos are not covered
by the licence: please give a changed version a name of its own.
