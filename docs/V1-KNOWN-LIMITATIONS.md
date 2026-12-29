# VoltGet v1.0.0: known limitations and policy tradeoffs

Release: VoltGet V1.0.0, by KazeKode, on Windows and Linux (Android has its own list in its package). This file states what the release does not
do, in words that can go into the release notes. It is not a list of promises for later versions: see
the development records for those.

## Known defects

The final audit of 2026-12-22 found fifteen, A-01 to A-15. A-01, A-02, A-03, A-04, A-10, A-11 and A-15 are corrected in this
version, and A-08, A-09, A-12 and A-14 in part. What is left, under the audit's numbers:

| | Where | What happens |
|---|---|---|
| A-05 | Windows, Linux | A single download cannot be selected with the keyboard. Ctrl+A, for all of them, is the only selection without a mouse. |
| A-06 | Windows, Linux | There is no window for queues, the scheduler, statistics (Insights), the network inspector, watched addresses, RSS feeds, creating a torrent or the Security Center. The built-in Help still mentions some of them. Android has queues, schedules and statistics. |
| A-07 | Windows, Linux | yt-dlp is updated by itself, from signed packages, but only once KazeKode has published one: between a change at a video site and that package, downloads from the site can fail. FFmpeg changes only with a new version of VoltGet. |
| A-08 | All | FTP is checked less than web downloads: if the server gives no file date, a resumed download trusts the size alone, so a file replaced by another of exactly the same size in between can end as a mix of both. With a very low speed limit, Pause on an FTP download over several connections can take some seconds. |
| A-09 | Android | Torrents use only a SOCKS5 proxy. With an HTTP or HTTPS proxy set they connect directly, with your own address. The proxy settings now say so. |
| A-12 | All | If a torrent's resume data cannot be saved, VoltGet says so and tries again by itself. If it closes before that succeeds, the torrent's files may be checked again at the next start; finished pieces are not lost. |
| A-13 | All | When a torrent says that a file is gone and to resume it, resuming does not check the files again: use Recheck. Padding files can appear in a torrent's list of files on Windows and Linux. |
| A-14 | Linux, Android | On a file system with neither hard links nor a rename that refuses to replace, a forced stop in the moment a file gets its final name can leave a small file of 61 bytes under that name. The next finish of the same download removes it. One left by renaming a torrent's files stays and can be deleted by hand; moving a torrent's data and renaming a file from a watched address can leave an empty one instead. |

## A VPN on Linux

VoltGet asks the system which way a connection to the internet would leave. If that is a VPN, web downloads, torrents and
`voltget-cli` use the VPN only. This covers a replaced default route, OpenVPN with `redirect-gateway def1`, and WireGuard with all
traffic (`wg-quick` too). **VoltGet is not a kill switch**: what it uses follows the system's routes. If the VPN ends, downloads go on over
your ordinary connection; use the VPN program's own kill switch if that must not happen.

- **While such a VPN is up, everything of VoltGet's goes through it**, also addresses in your own network: a NAS, a router or a proxy at
  home may not be reachable. Untick the VPN under Options › Connections for those.
- **Unticking the VPN** makes web downloads use the network card, with your own address. A torrent may then stand still.
- **A VPN that connects while downloads run.** VoltGet looks about once a second, and what can go on without loss moves into the VPN:
  downloads over several connections, torrents, streams, FTP. Until then it goes on over the network card, and these stay there to
  their end, because stopping them would lose data: live recordings and Windows Media (MMS) streams; files from servers that cannot
  resume; site videos fetched as a direct file, by yt-dlp's own downloader or from the site's DASH manifest; whole media files with
  a signed address or without a strong ETag; a file of a service's torrent that cannot be resumed. **To be certain, connect the VPN
  first**, or pause and resume. An FTP transfer or a stream from your own network also stays on its card; a download over several
  connections from there moves, and may then wait until the VPN ends.
- A download you gave certain adapters keeps them when a VPN connects.
- While the VPN carries only IPv4, torrents use no IPv6 at all, not even to a computer in your own network.
- Data quotas count per connection: through a VPN they no longer count for the card underneath, and "metered" is not known for a VPN.
- **Not covered**, so downloads leave outside the VPN: one that carries only some addresses, programs or ports; IPsec set up by policy,
  without an adapter of its own (some strongSwan and IKEv2 set-ups); a VPN for IPv6 only on a network that has IPv4 too. Use one
  that makes an adapter and carries everything: WireGuard, OpenVPN, IPsec with an adapter.

Also worth knowing:

- An `https://` download you add by hand follows a redirect to plain `http://` without asking. One from the browser does not.
- yt-dlp and FFmpeg are still started with the page's address, and a referer or a stream's login if there is one, as arguments: other
  accounts on a Linux computer can read those while they run. The proxy's password is no longer among them (A-15).
- Unpacking stops shortly after it passes a limit, not at the exact byte, and leaves 256 MiB of the disk free.
- The programming interface for this computer is on by default. It needs a token, and one token allows everything,
  removing files too.
- Torrents listen on every network adapter, with DHT and local peer discovery on. There is no switch for either.
- An `https://` server that accepts a connection and then never answers the secure handshake keeps that download waiting, without an error. Pause and Cancel work.
- A live recording that is paused has to be resumed before it can be stopped and kept. What is broadcast meanwhile is lost.

## Not verified (PENDING)

Built and covered by unit and integration tests; not checked live or on screen. None of these is a pass.

| What | Why not yet | Status |
|---|---|---|
| A real browser handing downloads to the native app (issue 02) | Checked on screen in round 93 (real Chrome, throwaway profile, private registry hive), not on an installed copy or a clean Windows | **PENDING on a clean VM** |
| A speed comparison with IDM on this candidate | Needs the owner's authorization to run a competitor live | **PENDING (owner)** |
| The RC2 windows on screen: Progress (per-network rail, torrent variant, More Details, login box, Verifying, Pausing), Properties (Connections' request table, Network), Browser Integration, Add Download's pre-download, the exit's "Saving downloads" | Needs the owner's GUI sitting; only windowless tests ran | **PENDING (owner)** |
| Multi-WAN live: two real adapters carrying one download, each with its own speed (issue 01) | Needs two connected adapters; tested with synthetic events only | **PENDING (owner)** |
| A real Nextcloud: redirect naming and the WebDAV folder found from `status.php` (issue 08) | Tested against the in-memory `FakeCloud` only | **PENDING (owner)** |
| A live torrent swarm: peers, seeds connected, upload and ratio in the torrent variant of Progress (issue 03), per-peer rates (issue 10) | Needs a real swarm | **PENDING (owner)** |
| A real site's login prompt answered from the login box (issue 07) | Tested against a local server only | **PENDING (owner)** |
| Signing out, restarting or shutting Windows down while VoltGet runs: the downloads are saved as at Exit (new in RC4) | A real sign-out would end the owner's session; the save itself is the Exit path, which is tested | **PENDING (owner or VM)** |

## Browser capture in the native app

**The native app takes downloads from the VoltGet browser extension, as the WebView2 build does** (RC2 issue 02,
owner's request of 2026-11-05). Built and unit-tested; a real Chrome with a throwaway profile handed
downloads, a video and a pairing to the release app on screen in round 93; **not yet checked from an installed copy on a
clean Windows**.

What this means for a user, once a browser's extension is connected:

| Situation | What happens |
|---|---|
| A download starts in the browser | Handed to VoltGet as the extension and Options › Browser & Clipboard allow (private windows, accepted browsers). A plain-HTTP download first asks "Connection isn't secure" in the main window (Download Anyway, with "Don't ask again for this site", or Cancel). Its Progress window (when that option is on) opens once it transfers, not while the queue holds it. |
| "Download with VoltGet" (the extension's menu, popup, floating grabber) | Add Download opens with the link and what the browser sent with it (its page, the site's cookie, its user agent); several links open Add Batch. For an https link the browser sent, Add Download offers "Always download from {site} without asking"; ticked, the site joins "Sites that download without asking" once the download is made, and a later link from it starts at once, with an Undo (https only, never a web page). Nothing else is created before the user confirms. |
| A video choice from the browser | Asked in the main window (Download Now, Download Later, Cancel); nothing exists before. |
| A browser asks to connect | Asked in the main window with the code the extension shows (Allow or Deny); unanswered, it expires and nothing is connected. |
| Refresh Download Address | "Get It from the Browser" is offered while this copy listens for browsers: the next link from the download's sites is filled in and checked (after the link being checked, if one is). A link the browser hands over for a Refresh that no longer waits for it (closed meanwhile, or using its verdict) opens Add Download instead of being lost. |

The questions (pairing, plain HTTP, video choice) wait while another dialog of the main window is open, and show one
at a time. Escape is Deny or Cancel, the keyboard starts on Deny or Cancel, and the approving button (Allow, Download
Anyway, Download Now or Later) is disabled for 0.7 s after a question appears. What a page names (a file name, a
title) is shown without the characters that reorder text.

Setting up: **Browser Integration** (the toolbar's Browser button, Tools, the status bar's browser item, Options ›
Browser & Clipboard). One row a browser on this PC: its extension, VoltGet's native host for it, its state.

- Reading the rows writes nothing: no registry key and no manifest changes when the window or the status bar reads.
  A browser an older build set up on the shared manifest reads as needing repair; its Repair moves it.
- **Connect** registers VoltGet's native host for that browser (per user, HKCU, VoltGet's own key only) and opens the
  extension folder VoltGet ships, for the browser's "Load unpacked" with the steps shown. VoltGet never installs the
  extension itself (it is not in the browser stores yet). **Remove** and **Disconnect** ask first. **Repair All**
  writes again only the browsers already set up.
- The status bar's browser item is computed from those rows and the connected browsers, not fixed.
- The browsers' pipe is served only by an installed release build, and only to `voltget-nm-host.exe` beside
  VoltGet.exe; a development build serves none (the window says so).

Different from the WebView2 build:

- VoltGet does not register its host by itself at each start (the WebView2 build's start-up provisioning and repair),
  and a status read never moves a shared manifest: registrations change only on the user's Connect, Repair or Remove.
  Setup still registers the host for the browsers it verifies at install.
- A video choice is confirmed in a question in the main window, without the WebView2 Add window's folder and name
  fields: it is saved in the default folder under the suggested name.
- When "Get It from the Browser" brings a link for a different file, there is no "Add as New Download" button.
- A video choice missed while the app was busy (the bridge's events lagged) is not asked again; it expires as unanswered.

## Learned connection ceiling after a capacity cooldown (D-K5a)

**Policy, approved by the owner on 2026-11-04 for the v1.0.0 candidate. It is a tradeoff, not a measurement of the
server.**

When the origin answers a step up in connections with `429` or `503` and `Retry-After` while it is still serving other
responses, VoltGet:

1. waits out the named time (Retry-After is always honoured),
2. goes back to the connection level the step left, and holds it there,
3. remembers that level as the most this origin was seen to take, for later downloads from it over the same kind of
   connection.

The third point is deliberately conservative, and it can be wrong. A single temporary `503 + Retry-After` that happens
to start within 8 s of a step looks the same as a real connection limit. **It does not prove that the server has a
permanent limit.** The cost when it was only temporary: the next download starts lower and climbs back slowly. The
ceiling lapses after about a week, or as soon as a download is served above it without a refusal.

Why this was chosen: the same answer was already remembered in about 80 % of such episodes before the change, depending
on which request of a burst the server happened to serve (a race). Not remembering it made every later download run
into the same lockout again. Round 84's report has the measurements:
`VoltGet-experiment-results\84-k5-door-cooldown\REPORT.md`. A window limiter whose first trip lands on a step gets the
same ceiling; request-rate limiters tripped at the opening are unaffected.

## Properties: the essential sections only

A download's **Properties** (Advanced Settings) in the native app has **General** and **Transfer** for every download,
**Connections** and **Network** for an HTTP or HTTPS download (RC2 issue 10), and **Files**, **Peers**, **Trackers** and
**Seeding** for a torrent. The WebView2 build's other sections are not in v1.0.0: **Sources & Mirrors**, **Security &
Content**, **History** and a torrent's **Health**. What the file was checked against is said in **General** (below).
Also not there: the advice banner, and the "Open Windows Security" button beside a threat (Scan Again is there). A download waiting for a login gets one in **General** and in its
Progress window (the login box, RC2 issue 07): it becomes the download's own login, or is saved for the whole site, and
the download goes again. What the missing sections showed in the WebView2 build cannot be seen in this version.

**Connections** and **Network** only show; they change nothing (the per-download Automatic / Single connection choice
and the adapter policy are not there). **Connections** shows the acceleration, Volt Boost's state, the useful and wire
speed, efficiency, redundant traffic, the requests in flight against Volt Boost's target, the byte ranges assigned, the
sockets open under them (requests and sockets are counted apart: over HTTP/2 several requests share one socket; "—"
where the engine counts no sockets) and the last level change. **Network** lists each network the download was given
with its kind, state, own speed, share, requests in flight against its target, bytes transferred, errors, and failovers
/ rejoins; while the download does not run, only what each network transferred. Under Connections' rows, a table lists
each request in flight while the download runs (segment, network, byte range, received, speed, protocol, open for,
since last data; at most 256, and a note says when more are in flight): the Core collects them only while Connections
shows, and no address, host or query is in them. A torrent's **Peers** shows each
peer's download and upload rate as the engine measures it. The Progress window's **More Details** (it expands in that
window; Advanced Settings opens Properties) shows the live overview of a running transfer.

Messages a Properties command produces (a refused priority, Move data finished, a copied magnet link) appear in the main
window, not in Properties itself.

## Slow disks: finishing, Pause and exit (RC2 issue 11)

VoltGet lets the network run ahead of the disk: it makes the part file durable every 10 s, or sooner once flushing what
is not yet on the disk would take more than about 4 s there (the flush budget; before its first measured sync, at
1 GiB). What that costs, measured on this PC's 5,400 rpm disk (WD20EZAZ) and NVMe drive, debug and product CLI builds,
loopback origin (`89-v1-rc2-fixes/issue11/STOP-LATENCY.md` Round 2, `RESULTS-AB.md`, `docs/PARTIAL-FILES.md`):

- **The final flush before a file takes its name.** A published file is on the device. On the slow disk that flush is
  the disk's own time: measured before the flush budget, a 1 GiB download moved its bytes in about 1–4 s and then
  spent about 9–12 s storing them. The app shows that time as finishing: the download is **Verifying**, with no speed, no networks and no time left, and
  **Completed in** is the transfer time, followed by "plus N finishing" when the finishing took a second or more.
- **Pause takes seconds on a slow disk.** A pause ends with a final sync of what Windows has not yet written: about
  4 s once a sync was measured, and 5.2–6.3 s for a pause before the first measurement (4 GiB, stopped 8 s in). On
  the NVMe drive a stop took 0.2–1.3 s in the earlier arms; the 4 s default's stops were not measured there. The app
  shows **Pausing** at once for that download (in the list, the Progress window and Properties), until the Core
  reports Paused: its Pause cannot be pressed again meanwhile (Pause All is for the other downloads), and Cancel still
  can.
- **Exit takes seconds too.** VoltGet's shutdown pauses every running download and waits up to 10 s for their final
  syncs (5.9–6.7 s for one download on the slow disk, 0 of 3 at the deadline); a job still running then is stopped
  and resumes from its written journal, or, if Windows restarted in between, from its last periodic checkpoint. When
  downloads are running and Exit is confirmed, the main window keeps drawing and says it is saving them
  ("Saving downloads", no button to press) until VoltGet closes, each download showing Pausing until it is Paused.
  Two downloads to one slow disk share its write speed: not measured.
- **Cancel** takes no final sync, its files are deleted next: 1.4–1.6 s on the slow disk.
- **A power loss or a crash of Windows** costs what the last finished sync did not cover: up to 10 s of transfer, on
  the slow disk about 4 s of flushing (some 800 MiB), before the first measured sync up to 1 GiB, plus what was written
  while a sync ran. Those bytes are fetched again on resume; every web download is still checked before it is published.

Not measured: a release build of the app, a real network instead of the loopback origin, the owner's own server.

## Download while Add Download is open (RC2 issue 12)

**On for a new install** (round 93; Options › Connections: "Start downloading while Add Download is open"). An
update keeps the stored setting, and a choice the user makes, off included, is never changed by a default. On, the file
downloads into staging at full speed while the user chooses where to save it, and Download Now goes on from what is
in. It uses bandwidth and disk space before the user decides; Cancel and Download Later delete it (the first Cancel
with bytes staged asks first). Torrents and media links are not pre-downloaded. Turned off, nothing is fetched before
Download Now but the probe (RC2 had fetched the first 4 MiB without asking; that prefetch now runs only with the
setting on).

Measured against a local origin only (`90-rc2-i12-predownload/bench-b2-summary.txt`, 3 runs each, every file
byte-exact): a 128 MiB file from a 32 MiB/s origin, with the dialog open 5 s, was done 5.1 s after the dialog opened
with the pre-download against 9.2–9.3 s without; with the dialog open 0.5 s there was no gain (4.7 s against
4.8 s). Not measured on a real network, and not checked on screen.

## What a data quota counts

**A data quota is approximate. Do not rely on it as a strict usage limit.** If your provider charges for data or cuts you
off, set the quota well below its limit and go by the provider's own figure.

- A quota counts what VoltGet's connections took from the network, encryption and headers included (`QUOTAS.md`). What
  was still on its way when a connection was closed cannot be measured and is estimated, upwards: 1 % under to 5 % over
  what crossed a test link, once 11.5 % over on an overloaded PC.
  These are Windows figures. On the emulated Linux test machine the count was up to 24 % over and 22 % under in short
  test downloads that were paused (2026-12-17 and 2026-12-19, B-25). Not measured on real Linux hardware.
- Not counted: the network's own packet headers (about 3 %), data the network sent twice, name lookups, what Add
  Download read for a file that was then not downloaded, and a torrent's upload and overhead (a torrent counts the
  pieces it fetched). Leave some room below a provider's cap.
- Up to a second of transfer can arrive after a quota is reached.

## Live recording and stream limits

- A live capture ends at 24 hours of **real time** as well as 24 hours of the stream's own clock (segments claiming
  `EXTINF:0` no longer stretch it). The time restarts if the capture is resumed after VoltGet restarts.
- A live capture stops with a disk-full error before the drive it writes to has less than 1 GiB free beyond the room
  needed to finish what it kept (twice its size: finishing joins the kept segments, then joins those files). It is
  checked before each playlist reload, so a capture resumed later does not fetch a segment twice. What was kept stays on disk as a
  failed capture's parts.
- An HLS playlist whose segment, key and initialization URLs together exceed 128 MiB is refused as too large (real
  playlists need a few MiB; a hostile one could otherwise hold gigabytes of URL text).

## Servers and folders that do not answer

- **A folder on a server that is switched off** still makes its own download wait for Windows' answer (about 40 s the
  first time); what else VoltGet does goes on. A saved download there is shown as it was last saved until the server
  answers.
- **A name chosen while the server does not answer** is the name asked for: whether a file of that name is already
  there is found out when the download starts, and it then takes a free name.
- **Signing out of Windows** gives VoltGet about 5 seconds. What is not saved by then (a slow disk, many downloads) is
  what the last checkpoint holds, at most the last 10 seconds or so of transfer.

## Security tradeoffs since RC3

| | Limitation |
|---|---|
| Local proxies | A page's download through a proxy on this computer is sent to the address VoltGet resolved, so a proxy's domain rules and its own DNS no longer apply to it. It is recognised by any of this computer's own addresses; one reached only through a router's port forwarding back to this PC is not. Tested with local test proxies (HTTP CONNECT, SOCKS4, SOCKS5), not with Clash, v2rayN or Fiddler themselves. A proxy on another computer still resolves names itself, so for a page's link it can reach that computer's own network. |
| Torrent names | Torrents are refused whose names libtorrent would write differently (over 240 characters, U+061C, U+2060–2064, DEL and C1 characters, a file path equal to a folder's apart from case). How many real torrents this refuses was not measured. |
| Staging on other drives | Two Windows users cannot share `<drive>\.VoltGet`; drives without per-user permissions get no staging folder. A hard link to a part file is the same file, so the publish check does not tell it apart; it gives no way to change the file while VoltGet guards it. A part file kept beside its destination is as safe as that folder: anyone who may write there could replace the finished file too. |
| Logins over plain `http://` | A login you give to an `http://` site can be read on the way, also when someone on the way removes the site's stronger sign-in (Digest) from its answer. Use `https://` addresses where a site has them. |
| Cloud upload sizes | The size of an upload part is the one the cloud service names, with no limit of VoltGet's own: a hostile service could make VoltGet use much memory. |
| Second Windows user | The protections against another account on the same PC (staging folders, all-users install folder) were tested with a stand-in account in tests, not with a real second logon. |

## Setup (the native installer)

- VoltGet Setup's window is native (Slint): it neither needs nor installs the WebView2 Runtime.
- 17 setup languages: the 16 of earlier builds and Persian. VoltGet itself has 25; a language the setup does not offer
  starts the app in the Windows display language (or English).
- Setup has no About screen. Its licence and those of its parts, Slint among them, are in `THIRD-PARTY-NOTICES.txt` in
  the installation folder.
- Browser integration: setup registers VoltGet's browser host for the user who installs; adding the extension to a
  browser is the user's step, from Browser Integration's Connect (above).

## Others

| | Limitation |
|---|---|
| Updates | VoltGet looks for its own updates and installs them after checking their signature; Options › Updates says how much it does by itself. On Windows an installation for everyone on the PC, and on Linux the .deb, need the administrator's consent each time. On Android the system asks before it installs. A copy from an app store, or one placed by hand where VoltGet may not write, is updated the way it came. FFmpeg changes only with a new VoltGet (A-07). |
| Signing | No build so far is signed for the public. Windows: without an Authenticode signature SmartScreen warns, and it can warn about a newly signed file as well. Linux: a signature covers the list of checksums, not the packages, and apt does not check it. |
| Accessibility | Screen readers have not been checked on the native app. 125–250 % display scaling is checked by tests that draw the windows off screen, not on a scaled display. |
| Command line | `voltget-cli` direct mode does not retry after a network change; the app does. |
| Remove and delete | VoltGet deletes only the files it can show are the download's own: it records each finished file's identity (the volume and file number the system gives it) and compares that before deleting. What it cannot show is its own stays, and VoltGet says which file and why: another file at its name, a file whose length changed since, a file it did not write, a link, anything else in a torrent's folder. **Downloads that finished before V1.0.0 Final have no such record: their files stay**, unless a SHA-256 was recorded and still matches; delete them yourself. Where the file system gives files no lasting number (FAT and exFAT drives, network shares) the file is told by its length and a sample of its contents (all of it up to 256 KiB, else 16 pieces of 16 KiB). An edit that keeps the length is not noticed on NTFS, nor outside the sample elsewhere: it is still the file the download made. |
| A torrent's files | Files that were in a torrent's folder before it began, or that you put there while it was stopped, stay yours. A torrent never writes into them: one that already is the torrent's file is used as it is, beside any other the torrent's own is saved as `name (1)`. *Remove and delete* keeps yours. Do not put a file in the exact place of one it is downloading while the torrent runs: VoltGet looks at what is there when the torrent starts and when more of its files are chosen, and may write into it in between. *Remove and delete* keeps yours if it replaced one the torrent had already begun; put there earlier, or on a drive whose files have no lasting number, it cannot be told from the torrent's own. Files of a torrent begun before V1.0.0 Final stay too. On FAT and exFAT drives and network shares, if VoltGet was stopped hard while the torrent ran, nothing tells the files that run wrote from files you put there since: they stay too, also after the torrent has finished, and VoltGet says so. Delete them yourself. After such a stop a file of which nothing was verified yet is downloaded again beside the old one, and there *Recheck* repairs a copy you edited in place. On any drive, a file you put there just after a hard stop, where the torrent had none written down and that shares verified parts with it, may be taken for its own and completed. An unfinished torrent that an earlier version was fetching through a debrid service fetches its files again and saves them beside the ones that are there. If VoltGet or the computer is stopped hard in the middle of a torrent's move to another drive, the files already copied are no longer known as the torrent's and stay when it is removed. |
| Archives deleted after extraction | With that option on, an archive is deleted only when it is shown to be a file VoltGet downloaded. Another archive in a torrent's folder may be extracted with the rest, and stays. |
| Watched addresses | *Replace* and *keep the last N versions* touch an old file only while it is shown to be the one the watch fetched. Otherwise both files stay. |
| Files beside a video | Subtitles saved beside a video are not deleted with it. |
| What a checksum says | A file is compared with a SHA-256 you enter in Add Download, or with a checksum the site or a Metalink file gives. One from the same site shows damage, not tampering. Without either, VoltGet checks the length and that the parts belong to one version of the file; that is not proof of the contents, and Properties says **not verified**. For FTP without a file date only the length is checked (A-08). A malware scan is something else and is shown separately. |
| Moving a finished file to another drive | The file is copied under a temporary name (`….voltget-copy`) on the other drive, stored on the disk, its length checked, and only then given its name. That needs the room for a second copy while it lasts. The copy is not read back and compared byte for byte. |
| The list of downloads cannot be saved | If its drive is full or refuses writing, VoltGet says so and tries again by itself; until it succeeds, closing VoltGet loses changes made since. A file that finished meanwhile is recognised at the next start and is not downloaded again. |
| Torrents that finish with a doubt | If the disk does not confirm that a finished torrent's files are stored, VoltGet asks again a limited number of times and then says so. Resume data that cannot be saved is said too (A-12). Earlier builds could show **Checking** without end. |
| A byte lost below the web connection | Seen only on Android's emulator, and not traced: a response lost one byte, kept its announced length and was then cut, so every later byte sat one place early. VoltGet checks the 16 KiB before every cut and every resume against the server, and again before the file takes its name. Bytes shifted by one place under the same strong ETag are fetched again; any other difference stops the download and nothing is published (B-28). Not caught: damage with no cut and no resume after it, and damage that leaves the bytes before the next such place right. Those files have the right length; only a checksum shows them. If a server refuses the small range this needs, the file is published marked "unverified". Cost: about 0.7–0.8 % more bytes on downloads that were cut or resumed. |
| Ranges from the wrong offset | A server, cache or proxy can answer a range with the right headers and the bytes of another offset. For a download held to an ETag or Last-Modified, VoltGet asks each range from 1 to 16 KiB early and compares those bytes with what the range before it wrote; a difference that is not a one-byte shift stops the download and nothing is published (B-42). This compares where ranges meet; it is not a check of every byte. Not detected: ranges that are all misplaced by the same amount (the first one too), a response that is wrong only further in, a file that came in one response, and a server that does not serve the early start. Only a checksum (SHA-256 or a server digest) covers those. Cost: 1 to 16 KiB per range (a 4096th of the file), in the same request. |
| Reproducible builds | Identical code and data, but the link timestamp and PDB GUID differ between builds. |
| Preview | A preview opens even if Windows could not mark it as from the Internet (a filesystem without alternate streams). |
| Waiting for a slow network connection | With several connections in use, a download that one of them refused waits for the others a while longer (twice the time already spent, at least a second), because another route sometimes gets the file. A server that refuses slowly can so delay its error message. This is deliberate. |
| Who gave a checksum | A SHA-256 read from a Metalink file you opened counts as given by you, and Properties says so. |
| Clean Windows | Install, upgrade, uninstall, the all-users folder owner, DLL loading, VPN routing and the GUI scan gate were not observed on a clean Windows: none was available. |
| Speed | No speed comparison with IDM was run on this candidate (it needs the owner's authorization: PENDING), and no parity or superiority claim is made. The RC2 speed figures in this file are local measurements against a loopback origin. |
