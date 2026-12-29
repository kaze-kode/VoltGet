# VoltGet for Android: architecture and decisions

```
 Compose screens (ui/)  ──►  Engine (core/Engine.kt)  ──►  Native.call(method, json, id)
        ▲  StateFlow               ▲  answers, events            │  JNI: one class, five functions
        │                          └─────────────────────────────┤
 Transfers (work/)                                     crates/voltget-android  (libvoltget.so)
   Android 14+: user-initiated transfer job             │ bridge.rs: JSON ⇄ typed requests
   Android 8–13: foreground service                     ▼
 Networks, KeyVault, Storage (core/)            voltget-app-api ─► voltget-core, -torrent, -media, …
   what only Android can say                    the engine of Windows and Linux, unchanged
```

Each record: what was decided, what else was possible, what it costs. Sources are at the end.

## D1. Kotlin and Jetpack Compose for the app

Considered: Slint (the desktop's toolkit), Flutter, Tauri, React Native, Kotlin Multiplatform.

The app is a list, a sheet, a details page, a browser and Android's own services. What decides is how well it sits in
Android: TalkBack, font scaling, right-to-left, predictive back, notifications, share targets, WebView, jobs. Compose is
where Google puts those first. Slint would have shared the desktop's look, not its screens (they are windows with
tables and menus), and its Android accessibility and text input are young. Flutter, Tauri and React Native add a
second runtime and still need the same Kotlin for the services. Cost: the screens are written again.

## D2. The whole Rust engine, in the app's own process

Considered: a Kotlin engine on OkHttp; only `voltget-core`; a separate engine process.

The engine is the product: adaptive connections, steals, learned limits, resume identity, integrity, torrents, and the
fixes of five security audits with their tests. Writing it again would lose all of that. `voltget-app-api` is used
whole, so queues, retry, quotas, credentials and recovery are the same code as on the desktop. A process of its own
would cost about the same memory again and would be killed by the same rules. Cost: about 38 MB of library for each
ABI (uncompressed), and a crash in the engine ends the app; interrupted downloads go on at the next start, unless the
app died twice in five minutes.

## D3. One narrow JNI door, JSON across it

Considered: UniFFI, one JNI function for each method.

`call(method, args, id)` answers through a listener; events arrive in batches as JSON. The requests are the typed
`serde` structures the desktop already validates. UniFFI would generate thousands of lines for types that have a
tested JSON form. No panic crosses the door, and no Rust thread is left attached. Cost: method names are checked at
run time, so a device test calls the door for real.

## D4. Background work

Android 14 and later: one user-initiated data transfer job. Android 8 to 13: one `dataSync` foreground service.
WorkManager stops a worker after ten minutes; `dataSync` services are limited to six hours a day on Android 15. The
transfer job has neither limit and may start only from a person's action, which is exactly when VoltGet starts one.
One holder covers all downloads: the engine decides what runs, Android sees one piece of work and one notification.

Since 0.1.0-preview.3 a schedule can start downloads with nobody looking. The alarm's moment lets Android 14 and later
start the `dataSync` service, which is what VoltGet then uses; where even that is refused (a restart of the phone on
Android 15), an ordinary network job runs in portions of some minutes. Either gives way to the transfer job as soon as
the window is opened. Only one of them holds VoltGet at a time, all changes between them happen on the main thread, and
a job carries the terms it was made for, so that it is made again when the person changes them. Downloads that wait for
a better network (allowance used up) hold nothing: an ordinary job for an unmetered network wakes VoltGet.

A job keeps the processor awake by itself; a service does not. So the service holds a wake lock while a file is coming
in or a retry is near, and none while downloads wait for a network or for their turn. No Wi-Fi lock: it would cost
battery on every phone for a gain nobody has measured here.

## D5. Files go straight into Download/VoltGet

Considered: MediaStore output streams, the Storage Access Framework, the app's own folder.

The engine writes many ranges of one file at once, keeps a sidecar beside it and renames at the end. That needs a real
path. Android 11 and later let an app create files in `Download/` by path without a permission; Android 8 to 10 need
the storage permission, asked at the first download. `MANAGE_EXTERNAL_STORAGE` is not asked for: Google Play allows it
for file managers only. "Save a copy" puts a finished file anywhere the system picker reaches, an SD card included.

## D6. Networks from ConnectivityManager, sockets bound to them

Reading `/proc` and netlink is closed to apps, and Android chooses the default network itself. The app gives the
engine the list of networks; the engine binds each socket with `android_setsocknetwork`. That keeps VoltGet's
"both networks at once". It is off until the person turns it on, because it spends mobile data. Under a VPN the VPN is
the only adapter: nothing goes around it.

## D7. Secrets under the Android Keystore

A random 32-byte key encrypts each secret (ChaCha20-Poly1305). It is stored wrapped by an AES-GCM key that never
leaves the Keystore, in a folder Android does not back up. `EncryptedSharedPreferences` is deprecated.

## D8. Links from other apps never start by themselves

A shared link, a `magnet:` link or a torrent file opens the add sheet, filled in. The person presses Download. The
engine is told who chose the address (`clipboard`, `browser_handoff`), which turns on its checks for plain http and
for redirects into a private network. What came with an address (a cookie) is dropped as soon as the address is edited.

## D9. The in-app browser is the system WebView, with nothing of the app's

Considered: a copy of the browser extension (Chrome on Android has none; Firefox does), an accessibility service.

It exists for downloads that need a site's sign-in. No script interface, no file access, no other app opened from a
page, third-party cookies off, a certificate error ends the load. Media is found by the address of what the page asks
for; the page is not changed.

## D10. No helper programs: no FFmpeg, no yt-dlp

Google Play forbids downloading executable code, and Android 10 forbids running a file from an app's data folder.
Streams whose picture and sound arrive together are saved as they are. Those that arrive apart are joined by Android
itself (D13). A site extractor is not planned.

## D11. Versions and ABIs

Android 8 (API 26) and later, target API 36, `arm64-v8a` and `x86_64`. 32-bit ARM is left out: those phones are few
and have the least memory for a 38 MB engine. Segments are aligned for 16 KB pages, which Play requires.
A debug-only 32-bit x86 build for Android 7.1 exists for one reason: it is the only kind of emulator that runs fast on
a PC without hardware virtualization (`-PVOLTGET_QA_X86=true`). It is never given to anyone.

## D12. Distribution

Google Play as an AAB, and a signed APK from VoltGet's own site. The APK updates itself
(work/Updates.kt, docs/UPDATER.md). That needs a permission Play does not give to a download manager, so the bundle is
built with `-PVOLTGET_STORE=true`: without the permission and without the updater. A copy a store installed never looks. Since 2026-09-30 certified devices in
Brazil, Indonesia, Singapore and Thailand install only apps of a verified developer, so both channels need the
developer registration.

## D13. Picture and sound joined by Android's own muxer

Considered: FFmpeg as a library (LGPL build, about 10 MB for each ABI, its own security updates); leaving it out.

HLS and DASH streams of today mostly carry picture and sound apart, so without joining them the media button fails on
the sites that matter. `MediaExtractor` and `MediaMuxer` are on every phone and copy samples without encoding. The
engine asks for the join through a small trait (`track_tool`), so the desktop keeps FFmpeg and Android plugs in its own.
The engine offers only those qualities the phone can write: H.264, HEVC, AV1 (Android 14) and AAC into MP4, VP8, VP9,
Opus and Vorbis into WebM. Cost: no MP3, no conversions, subtitles as files beside the video. Two faults of Android's
MPEG-TS reader had to be worked around: it hands AAC out in packs of several frames, and it never hands out the last
picture of a file.

## D14. Waiting for the charger is told to the engine as "no network"

The engine knows how every kind of download waits for a network and goes on: without counting a retry, without losing
a byte. So while the person's rule says "wait", the app gives it an empty list of networks. Considered: pausing and
resuming each download, which would mix up what the person paused with what the rule did.

## D15. Private tabs only where the WebView can keep them apart

A WebView with the multi-profile feature gives private tabs a cookie jar of their own, emptied with the last of
them; the next ones get a new jar. An older one shares one jar among all pages. There the button is not shown: a private tab that is not private
would be worse than none.

## D16. The advertisement filter is a list of hosts

122 hosts that only advertise or track, checked by host and parent domain, and pop-up windows opened without a
touch. Considered: full filter lists (EasyList), which need a parser, updates and a licence notice, and can break pages;
nothing at all, which on download sites means fake download buttons. It can be turned off. No list is downloaded.

## D17. A new address needs proof

A link that expired gets a new one by typing, pasting or pressing the link again in the in-app browser. The engine
compares size and validators before anything is written. "The same" goes on; "different" is refused; "cannot tell"
may only start over, and the person has to say so.

## D18. Eighteen languages, from the desktop's glossary

The phone's own sentences were translated by machine with the desktop's translations as the glossary. A script
(`tools/check_strings.py`) fails if a language lacks a sentence, a placeholder or a plural form. The engine's messages
come straight from the desktop files. They need a native reader before 1.0.

## Sources

developer.android.com: user-initiated data transfer, data transfer options, foreground service types and timeouts,
16 KB pages, shared media storage, storage use cases, local network permission, target API requirements, developer
verification. support.google.com/googleplay: answers 11926878 (target API level) and 16559646 (device and network
abuse). Read in December 2026.
