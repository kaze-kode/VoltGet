VoltGet for Linux
=================

Version 1.0.0. Developed by KazeKode - Engineered to Flow.

VoltGet is free software under the GNU Affero General Public License, version
3 only (AGPL-3.0-only), and comes without any warranty. The source is at
https://github.com/Kaze-Kode/VoltGet. The parts others made have their own
licences: see the copyright file and THIRD-PARTY-NOTICES.txt.
Contact: voltget@kazekode.com

This build was tested in an emulated machine only. Read "Known defects" and
"What was not tested" before relying on it.

What is in the package
----------------------
  /usr/bin/voltget          the application (also in the applications menu)
  /usr/bin/voltget-cli      the command line: voltget-cli --help
  /usr/lib/voltget/         the programs themselves:
      voltget-nm-host         the browser extension's helper
      media/                  FFmpeg, FFprobe, yt-dlp and QuickJS, the
                              builds VoltGet was tested with; each is checked
                              against its SHA-256 every time it is started
      extension/              the browser extension, for browsers where it is
                              loaded by hand
  /usr/share/doc/voltget/   this file, the changes, the copyright file and the
                            third-party notices

Needs: x86-64, glibc 2.35 or newer (Ubuntu 22.04, Debian 12, Fedora 36 and
later), OpenSSL 3, fontconfig, and X11 or Wayland. The .deb names its
dependencies.

Installing
----------
The .deb:
    sudo apt install ./voltget_<version>_amd64.deb
It replaces an earlier version. Your downloads, settings and saved logins are
kept, also when the package is removed ("apt purge" does not touch your home
folder either).

The .tar.gz holds the same programs for other systems. Unpack it anywhere and
run ./voltget. To add it to your applications menu and to magnet links and
.torrent files, for your user only and without administrator rights:
    ./install-user.sh
and to take that out again:
    ./uninstall-user.sh
Do not move the folder after install-user.sh without running it again.

Checking a download: SHA256SUMS lists the files' checksums:
    sha256sum -c SHA256SUMS
If SHA256SUMS.asc stands beside it, that list is signed, and the release notes
give the key's fingerprint:
    gpg --verify SHA256SUMS.asc SHA256SUMS
Without SHA256SUMS.asc nothing is signed: a matching checksum then shows only
that the file is the one listed, not who made it.

Known limits
------------
  - VoltGet follows a VPN that carries all traffic, also OpenVPN with
    "redirect-gateway def1" and WireGuard with wg-quick. It is not a kill
    switch: when the VPN ends, downloads go on over the ordinary connection.
    Connect the VPN first: running downloads move into it when that loses
    nothing, but a live recording, or a file whose server cannot resume, stays
    outside it to its end.
  - While such a VPN is up, addresses in your own network (a NAS, a proxy) may
    not be reachable. Untick the VPN under Options > Connections for those.
  - A VPN for some addresses, programs or ports only is not followed, nor is
    IPsec without an adapter of its own.
  - yt-dlp and FFmpeg change only with a new version of VoltGet.

The browser extension
---------------------
Browser on the toolbar > Connect registers VoltGet's helper with the
browsers of your user account: Chrome, Chromium, Edge, Brave, Opera, Vivaldi
and Firefox, installed from your distribution's or the maker's packages. Start
a browser once before connecting it.

A browser installed as a Snap or a Flatpak cannot start VoltGet's helper: its
sandbox does not let it. Ubuntu's own Firefox and Chromium are Snaps. VoltGet
says so there instead of registering something that cannot work.

Saved logins
------------
Saved logins (sites, proxies, cloud and debrid accounts, cookies) are sealed
with a key that the desktop's keyring keeps (the Secret Service: GNOME
Keyring, KWallet, KeePassXC). Without a keyring, or while it is locked,
VoltGet works but saves no secret: it asks again after a restart. It never
writes one unprotected.

Data quotas are approximate
---------------------------
Do not rely on a data quota as a strict limit. What was still on its way when
a connection closed, at a pause for example, cannot be measured and is
estimated. On the emulated test machine VoltGet counted up to 24 % more than
was sent, and up to 22 % less, in short test downloads that were paused. It
was not measured on a real computer with Linux. Some transfer can also arrive
after a quota is reached. If your provider charges for data or cuts you off,
set the quota well below its limit and go by the provider's own figure.

How it differs from VoltGet for Windows
---------------------------------------
  - VoltGet finds its own updates (Options > General > Updates) and checks
    VoltGet's signature on them. The .deb is installed by apt after your
    desktop has asked for an administrator's password (needs pkexec). The
    unpacked .tar.gz is replaced in its own folder, which has to be yours;
    files of your own in it stay. A copy that came another way, or lies in a
    folder you cannot write, does not update itself and offers no check.
  - Certificates are checked against the system's trusted store: chain,
    signature, dates and name, and this cannot be turned off. Whether a
    certificate has been revoked is not checked, and a server that leaves out
    part of its certificate chain is refused (Windows fetches the missing
    part).
  - The system's proxy is read from the environment (https_proxy, no_proxy),
    GNOME's settings or KDE's. An HTTP proxy is followed. A proxy script
    (PAC), an automatic proxy, SOCKS5 and https:// proxies set in the system
    are not: VoltGet says so rather than going around the proxy. SOCKS5 can
    be set in VoltGet's own options.
  - Windows sign-in for proxies and sites does not exist here.
  - There is no built-in virus scan. ClamAV, when it is installed, is set up
    with one button in Options; any other command-line scanner can be used.
  - A finished file carries where it came from in the attribute
    user.xdg.origin.url (the site only, never the full address) where the
    file system has room for it. No program here warns because of it.
  - Another program can write to a file while it downloads. The finished file
    is read and checked whole before it is given its name.
  - The tray icon needs a desktop with a status-notifier area (KDE has one,
    GNOME with the AppIndicator extension). Without one VoltGet closes and
    minimises like any other window.
  - The clipboard watcher cannot see that a password manager marked a copy
    as private. It looks for links only and keeps nothing else.
  - A folder named in a backup or an export file made by someone else is not
    taken when it is hidden (a name starting with a dot) or a system folder.
  - Archives are extracted with 7-Zip 21.07 or later (the package "7zip"; 7zz
    or 7z). The older p7zip 16.02 is refused: its handling of links in
    archives could not be checked. Without 7-Zip nothing is extracted, and
    VoltGet says so. Debian and Ubuntu leave RAR out of "7zip": RAR files
    also need "7zip-rar" (Ubuntu 22.04 does not have it; there, choose a 7zz
    from 7-zip.org in Options > Archives).

Unfinished downloads on another disk
------------------------------------
For a download folder on the same disk as your home folder, VoltGet keeps
unfinished data in its own private data folder. For a folder on another disk
(a second disk, a USB stick) it keeps it in <folder>/.VoltGet/staging/<key>/.

  - All three folders are private (0700), real folders of your own. A link,
    or a folder someone else made, is never used.
  - They are checked again each time a paused download is taken up, and
    before anything in them is removed. A folder that was replaced or opened
    to others meanwhile is not resumed from: the download starts again from
    its first byte, and nothing behind a link is touched.
  - The unfinished file is never opened through a link, and only the file
    VoltGet itself wrote is given the download's name.
  - In a folder that others can write in, no such folder is made. The
    unfinished download lies beside its file as <name>.voltget-part until it
    finishes. "Others" includes the folder's group: Ubuntu makes new folders
    writable by your own group (mode 0775). To use private folders there:
    chmod g-w <folder>

What was tested, and where
--------------------------
In Ubuntu 22.04.5 on an emulated x86-64 machine (QEMU), under X11 with the
Openbox window manager.

With this version: installing, upgrading from 1.0.0~rc2, removing and
installing again; starting; a download paused, resumed and compared with the
original; the update from inside VoltGet, for the .deb and for the unpacked
folder, with test packages; and the automated tests of what changed. The release notes beside the
packages give the results.

With the release candidates before it, and not all repeated:
  - purging, and the portable folder from paths with spaces, accents, Arabic
    letters and quotes; the checks of the desktop entry, the AppStream file and
    the programs' hardening;
  - the engine's complete automated tests: 3231 passed and 3 failed (release
    candidate 2). None of the three was shown to be a fault of the engine;
  - downloads over the internet checked against the publisher's checksums,
    paused and resumed, and resumed after the program was killed;
  - a video page and an HLS stream with the packaged FFmpeg and yt-dlp, every
    frame of the result decoded;
  - the browser's helper, driven the way a browser drives it: registering for
    seven browsers, refusing other callers, pairing with the question in
    VoltGet's window, handing over a download, unregistering;
  - the window in English and in Arabic (right to left), and the keyboard;
  - the interface's automated tests.

What was not tested
-------------------
  - a real computer with Linux, and its graphics and network drivers;
  - GNOME, KDE, Wayland, the tray icon and the notification service;
  - the browser extension inside a running browser;
  - any distribution other than Ubuntu 22.04;
  - Google Drive, OneDrive and other cloud and debrid accounts;
  - sleep, hibernation, shut-down and starting at sign-in.
