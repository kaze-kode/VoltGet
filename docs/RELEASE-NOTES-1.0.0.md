# VoltGet 1.0.0 — release notes

**VoltGet V1.0.0**, for Windows, Linux and Android from one source revision. Developed by **KazeKode**.
KazeKode — Engineered to Flow.

What this first release does not have yet is under *Not yet done*. Read *Known defects* in
[V1-KNOWN-LIMITATIONS.md](V1-KNOWN-LIMITATIONS.md), and *A VPN on Linux* there before you rely on one.

These notes are the Windows ones; the Linux and Android packages carry what differs there.

Windows x64 only (the only architecture built). Tested on Windows 11; Windows 10 (with current updates) is
expected to work but has not been tested. Installer: **VoltGet Setup**.

## Changes in the optimized Windows build of V1.0.0

Updates, the first point, are on all three systems. The others are Windows work of this version; shared parts of them
are in the Linux app too, where only updating was tried again.

* **VoltGet updates itself.** It looks when it starts and once a day, and tells you; Options › Updates also lets it download
  or install by itself, or only look when you ask. A package is installed only if its signature is KazeKode's. Downloads are
  never interrupted for it.
* **Free software.** VoltGet is under AGPL-3.0-only; the source is at https://github.com/Kaze-Kode/VoltGet.
* **The video button answers at once.** Its first click opens the menu and downloads nothing. Choices appear as they are
  found, and one can be taken while the search goes on. It can be cancelled and tried again, and says why a video cannot be read.
* **One slow video no longer holds up the others**, nor downloads sent from the browser. Up to four are read at a time.
* **More players are found**: in shadow roots, in frames without an address of their own, ones added later, and streams whose
  address or type does not say what they are.
* **The file you chose or none.** If a quality is gone from the site, VoltGet stops and says so. Videos are saved as the site has
  them unless you choose MP4 or MKV, which re-encodes nothing.
* **yt-dlp starts about 0.7 s sooner**: VoltGet uses its official unpacked build, and checks every file of it.
* **A download's Progress window opens in front and stays there** until you minimise or close it, however the download was
  started. It does not take the keyboard. Of many started together, the first four get one.
* **So does the Download complete window**, at most four at a time. "Don't show this window again" in it turns it off, and
  Options > Downloads turns it on again.
* **The list has two new controls**, for row density and columns, and columns can be sized by dragging or double-clicking their edge.
* **AI agents (MCP)**: Claude Code and other apps can add and follow downloads, after you allow it in Options > MCP & CLI.
* **voltget-cli** gains `wait`, `formats`, `video`, `network` and `mcp`. **Changed:** `--delete-file` and `--delete-local` are
  refused until you allow them on that page.

## Changes in V1.0.0 Final

These are the changes since release candidate 5 (Windows), release candidate 2 (Linux) and Preview 5 (Android). Nothing was taken out.

* **"Remove and delete files" deletes only the download's own files.** VoltGet records which file it wrote and compares
  before it deletes. A file you replaced or put beside the download stays, a torrent's folder is no longer
  deleted as a whole, and links are not followed. What stays is named, with the reason. A watched address replaces or
  deletes an old version only while it is still the file the watch fetched.
* **An unfinished download touches only its own file.** Cancel, Remove, Resume, an automatic retry and the next start compare
  first. When the part file is gone and another file has the download's name, that file stays as it is.
* **On Linux, VoltGet follows a VPN that carries all traffic**, also one that leaves the main route in place (OpenVPN with
  `redirect-gateway def1`, WireGuard with `wg-quick`). Before, downloads could leave beside it with your own address.
* **Stop and Keep** ends the recording of a live stream and makes a file of what was recorded. Cancel says so when it is one.
* **Files of downloads that finished before this version stay** when you remove them with their files: nothing shows
  that they are still the same files. Delete them yourself.
* **A finished file is never shown half-copied.** When it moves to another drive it is copied under a temporary
  name and stored whole first. An interrupted copy is cleaned up or taken up again.
* **A crash right after a download finished no longer costs the download.** At the next start VoltGet recognises the
  finished file and does not download it again. Before, a stop in one short moment could make the next start empty a
  finished one-connection download and fetch it again.
* **VoltGet says when it cannot save its list of downloads**, tries again by itself, and asks before it closes with
  something unsaved.
* **A finished torrent no longer stays on Checking without end.** A disk that does not answer is asked again a limited
  number of times, then the download says what is wrong. A file you did not choose is not missed.
* **Expected SHA-256 in Add Download.** Paste the checksum the publisher gives; the finished file must match it.
* **Properties says what a file was checked against**, and by whose word: you, or the same site. A file nothing was
  compared with is called *not verified*. A malware scan is a separate line. Under Source the
  list says *Answered*, no longer "Verified": it is about the server, not about the file.
* **Limits given with a list or a pattern of links** apply to every download of it (Android sent them for single links only).
* **FTP**: a malformed answer of a server no longer stops the program or a download, every wait for the server has an end,
  and Pause takes effect while VoltGet connects.
* **Unpacking stops at its limits while it writes.** A small archive that unpacks to far more than it says no longer fills the disk.
* **VoltGet says when a torrent's progress cannot be saved**, for example because the drive is full, keeps trying, and says
  when it works again. A torrent that is only seeding is no longer called unconfirmed.
* **Files of a paused torrent that were deleted are fetched again** when it goes on. It could finish with a hole in them.
* **A torrent file you choose after VoltGet was restarted, or after its torrent was moved, is downloaded.** It could stay at
  Downloading without end.
* **Torrents no longer stand still after some starts of VoltGet on Windows.** Windows can keep blocks of network ports for
  itself, mostly where Hyper-V, WSL or Docker is installed. When VoltGet's own port fell in one, no torrent reached anyone
  until VoltGet was started again.
* **Exported diagnostics on Linux** leave your home folder's path out, and yt-dlp's proxy password is no longer visible to
  other accounts on the computer.
* **Light theme**: the green and amber texts and the progress bar are easier to tell apart from their background.
* **About** names the developer and carries a dedication, in English and Arabic.

## Changes in release candidate 5

RC5 is RC4 plus these fixes. Nothing was taken out. The windows and Setup are unchanged.

* **Damaged bytes are caught where a download was cut or resumed.** VoltGet compares the 16 KiB before each such
  place with the server's, and again before the file takes its name. Bytes that sit one place too early are fetched
  again; any other difference stops the download, and nothing is saved under its name.
* **A server that sends the wrong part of a file is caught.** Each part is asked for a little early (1 to 16 KiB) and
  compared with the end of the part before it. If they differ, the download stops and nothing is saved under its name.
  This checks where parts meet, not every byte: see the known limitations.
* **Remove and delete keeps a file you put there since.** If another file now has the finished download's name, it is
  deleted only when it has exactly the length the download finished at.
* **A finished file no longer takes a numbered name** when its own name was refused for a moment and is free again.
* **A schedule or speed-limit window saved just before it begins** starts on time; it could start up to 15 s late.
* **Data quotas**: the estimate of what was still on its way when a connection closed is closer, and a quota passed
  at once past its warning share and its limit tells you about both.
* **A failed update download** reports its failure only once everything it received is on the disk.

## Changes in release candidate 4

RC4 is RC3 plus these fixes. Nothing was taken out.

* **A server that does not answer no longer holds anything else up.** Starting a download waited for its
  server's first answer, up to 15 seconds, and so did the window that asked, a queue's next download and
  VoltGet's own start when downloads were waiting. Each download now waits for its own server only, and
  Pause, Cancel and Remove take effect at once while it does.
* **A folder on a network server that is switched off no longer freezes VoltGet.** Windows can take more than
  40 seconds to answer for such a folder; every list and button stood still meanwhile. Now only the download
  saved there waits. Opening a finished file or its folder, and the file dialogs, no longer stop the windows
  either, in Options as well.
* **Starting VoltGet twice in quick succession** (while the first copy was still starting or closing) could
  run two copies on the same list of downloads. The second now waits for the first, or hands it its link.
* **VoltGet says why it could not start**, and where its log is, instead of closing without a word.
* **The window opens where it can be reached** when the screen it was last on has been unplugged.
* **Signing out or shutting Windows down** saves running downloads as Exit does.
* **"When everything has finished"** (shut down, sleep, exit) waits for a download started during its countdown.
* **The last bytes of a download** on one network no longer wait for a connection that is not doing anything,
  and a retry waiting for its server no longer delays VoltGet's once-a-second work.
* **A full disk is refused before the download starts**, a folder that cannot be written to is no longer
  reported as a network problem, and a torrent's data can be moved to another disk and go on seeding.
* **Closing VoltGet while downloads are starting** asks their servers for nothing more.
* **Data quotas count what really came over the network.** A download paused and resumed, or still
  running as VoltGet closed, could count far too little (13 to 53 % less in our tests), and a slow server a few
  per cent too much. Streams and videos are counted the same way now. What is still on its way when a connection
  closes is estimated, upwards.
* **A speed limit set while a download starts takes hold**, also for a torrent still fetching its details, and
  for a torrent running through a debrid service.
* **A server that limits requests per second** and names a wait is no longer taken for one that limits
  connections, which made some downloads from it slower than they needed to be.
* **Downloads started together never take the same file name** when the server gives them one name. On a drive
  where VoltGet can make no staging folder, one of them could fail.
* **Resume pressed right after Pause, while the download was still starting**, could be lost: the download
  stayed paused until Resume was pressed again. It now goes on.
* **Setup recovers from an installation that was cut off** (a crash, a power failure, Setup ended in Task
  Manager). Running it again undoes the rest and installs; it used to refuse the folder for good. Setup for all
  users undoes its work by itself when its window is ended, and a second Setup never disturbs a running one.
* **A stopped update always puts the earlier version back**, also when a browser already runs the new one's
  helper, and a browser that still runs an old helper no longer makes the next update fail.
* **Nothing stays behind**: an update removes the files the new version no longer has, and uninstalling from
  another drive than the temporary folder's removes the uninstaller and the folder too.
* **Hardening.** VoltGet's programs are built with Windows' Control Flow Guard. The uninstaller carries
  VoltGet's name and version.

## Changes in release candidate 3

RC3 is RC2 plus every later fix: the security audits' runs 3 and 5, the product rounds 93–98 (browser
interception, video and audio, the Progress window, the whole-app and pop-up reviews), and these:

* **Downloads on a second drive are private to you.** The staging folder VoltGet keeps on another drive
  (`<drive>\.VoltGet`) is now yours alone, and a folder saved from an earlier run is checked again each
  time it is used. A finished file is published only if it is the very file VoltGet wrote and checked.
* **All-users installs.** Setup creates the folder already locked to administrators, refuses a folder it cannot
  list, and fails (rolling back) if anything it did not place appears inside. VoltGet and its helpers load
  Windows libraries from the system folder only.
* **Links from web pages through a proxy on this computer** are sent to the address VoltGet checked, not by
  name, so a page cannot reach this computer's own services through a local proxy.
* **Torrents whose file names libtorrent would write differently** from what VoltGet shows are refused.
* **The Progress window** closes with Escape, keeps Cancel available while a pause is under way, and long
  translated lines no longer run past its edge.
* **The end of a short download over one network no longer waits on a connection that slowed to a trickle.**
  Another connection now takes the rest over, as it already did on longer downloads.
* **Cancelling an archive extraction** is always reported as cancelled, however quickly the extraction ended.
* **Fixed releases of the libraries VoltGet is built on**: rustls, quinn, url, serde_json, zstd and the root
  certificates, where an advisory named a fixed release. A test refuses an older one.
* **Each candidate says which build it is.** About and a program's file properties (Product version) show the
  source commit: "1.0.0 (build 1a2b3c4d)".

### Behaviour changes to know about

* **A proxy running on this computer** (Clash, v2rayN, Fiddler and the like), whether entered as `127.0.0.1`,
  `localhost` or this PC's own network address or name, now receives an IP address, not a
  name, for downloads that come from a web page. Rules in the proxy that match by domain name no longer match
  those downloads, and this computer's own DNS decides where they go.
* **Some torrents are refused** that earlier versions accepted: a file name longer than 240 characters, a name
  with certain invisible or control characters, or a file whose path equals a folder's apart from letter case.
* **Two Windows users no longer share one `<drive>\.VoltGet` folder.** The second user's unfinished downloads go
  to `.VoltGet` in the download folder, or beside the file. A drive formatted to give everyone full control, a
  FAT/exFAT drive or a network share gets no staging folder: unfinished data lies beside the file.
* **A download whose saved staging folder fails the check** starts again from the beginning in a new folder.

## What VoltGet does

* **Faster single downloads.** Volt Boost opens more connections to a server that allows ranged requests, and
  backs off when the server pushes back. It is on by default and adapts by itself.
* **More than one internet connection at once (Multi-WAN).** With Ethernet and Wi-Fi (or a second line), one
  download can use both. VPN, virtual and tunnel adapters are left out by default, unless a VPN carries the system's
  default route: then only the VPN is used. A metered
  connection is used only after you allow it.
* **Torrents and magnet links**, on the libtorrent engine.
* **Pause, resume, restart.** Downloads survive closing VoltGet, a crash or a restart, and resume from the
  bytes already on disk.
* **Links that expire.** When a download link stops working, VoltGet finds the file again from the page it
  came from and checks that it is the same file before it resumes.
* **Browser integration.** An extension for Chrome, Edge, Brave and Firefox hands downloads to VoltGet.
* **Video and audio from sites VoltGet supports**, using FFmpeg and yt-dlp, which install with VoltGet.
* **Organise.** Speed limits, categories, rules, tags, search and download history. Queues and schedules have screens on
  Android only; the Windows and Linux app has no window for them in this version (A-06).
* **Command line** (`voltget-cli`) and a local programming interface for the running app (this computer
  and this Windows account only).
* **Your language.** The app in 25 languages, the installer in 17, right-to-left included. Dark and light themes.

## Installing, updating, removing

* VoltGet Setup installs for you only (no administrator prompt) or for everyone on the computer.
* **VoltGet updates itself.** It looks after its start and once a day, and tells you when there is a new version. In
  Options › Updates you choose whether it only tells you (the default), downloads, downloads and installs, or waits to
  be asked. An update is installed only if its signature is KazeKode's, never while something downloads, and your
  downloads, settings and history stay. You can also install a newer version over this one by hand.
* yt-dlp gets signed updates of its own. FFmpeg changes with VoltGet (A-07).
* Uninstalling removes VoltGet. **It never deletes the files you downloaded**, and it keeps your settings and
  history in case you install again.

## Upgrading from VoltGet 0.x

The first start of 1.0.0 updates your library and saved passwords to 1.0's format. Before it changes
anything, it keeps a copy of each file as 0.x left it, next to it, in VoltGet's data folder
(`…before-migration-….bak`). Downloads in progress keep their data and resume.
Going back to 0.x after that means putting those copies back first (see the support guide).

## Known issues

* **Adding thousands of downloads at once is slow on a very large list.** About 2.5 s per 1,000 links added to
  a list of 19,000.
* **On FAT32 and exFAT drives and network shares** a finished file is told by its length and a sample of its contents,
  because such drives give files no lasting number. The comparison is tested; a crash on such a drive was not staged.
* **HTTP/3 is off by default.** You can turn it on in Options; its real-world speed benefit is unproven.
* **A torrent uses one internet connection.** Multi-WAN is for web downloads: the torrent engine's own is off and
  has no switch in Options.
* **Cloud accounts have not been tried live.** Sending finished downloads to a cloud service or your own server
  (Options › Cloud) is tested against stand-in servers only.
* **A new install downloads ahead while Add Download is open** (Options › Connections turns it off). It uses
  bandwidth and disk space before you decide; Cancel and Download Later delete what it fetched.

## Not yet done

* **Code signing.** The installer and programs are not yet signed with an Authenticode certificate, so Windows
  SmartScreen will warn that the publisher is unknown.
* **Browser stores.** The extension is not yet published in the Chrome Web Store, Edge Add-ons or Firefox
  Add-ons.
* **Translations.** The translations of the app (24) and the installer (16) have not been reviewed by native
  speakers.
* **Other computers.** The Windows installer was tried in a separate profile on one Windows 11 computer: installing,
  upgrading and repairing. Removing was tried with small stand-in files. It has not run on a clean computer or on
  Windows 10. Linux has run in an emulated machine only, and Android on an emulator only.
