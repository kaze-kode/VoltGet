# VoltGet for Android 1.0.0: known limitations

## Known defects

Found by the final audit of 2026-12-22; the number is the audit's. The others it found on Android are corrected in this version.

- With an FTP server that gives no file date, a resumed download trusts the size alone (A-08).
- **Torrents use only a SOCKS5 proxy** (A-09). With an HTTP or HTTPS proxy set they connect directly, with your own address. The
  proxy settings say so.
- If a torrent's progress cannot be saved, the app says so above the list and tries again by itself. If it is closed before
  that succeeds, the torrent's files may be checked again at the next start (A-12). The notice speaks for all torrents
  together, and there is no notification.
- Why a finished torrent could not be confirmed on the disk is shown for torrents that finish in this version, in English.
- A paused live recording has to be resumed before it can be stopped and kept. "Stop and keep" appears once the first part
  of the stream is stored.
- On storage that has neither hard links nor a rename that refuses to replace, a forced stop in the moment a file gets its
  final name can leave a small file of 61 bytes there. The next finish of the same download removes it (A-14).

## Android's rules, for every downloader

- **Force stop ends downloads** until VoltGet is opened again. So do some makers' battery savers (Xiaomi, Huawei and
  others), which go beyond Android.
- Android may end the app's process for memory. It then starts VoltGet's background work again by itself and the
  downloads go on from where they were (tested on Android 7.1 and 14); if it does not, they go on when VoltGet is opened.
- On Android 15 the older `dataSync` service may run six hours a day. VoltGet uses the transfer job there instead, which
  Android allows only from a person's action. Downloads a schedule starts with nobody looking use the service and have
  those six hours; then they go on when VoltGet is opened.
- A schedule starts at its minute only with the permission "Alarms and reminders" (off by default from Android 14).
  Without it Android wakes VoltGet some minutes late, and while the phone is in deep sleep (Doze) Android does not let
  it begin downloading at that moment: the download waits for Android's next maintenance window, which can be much
  later than some minutes (B-38). VoltGet says beside the schedule that it may be late.
- Installing an update ends the app. From preview.3 on, a running download goes on by itself right after it. The step
  from preview.2 to preview.3 is the last one that waits until VoltGet is opened; then it goes on from where it was.
- After a restart of the phone, downloads that ran go on by themselves. On Android 15 and later Android gives them only
  some minutes at a time until VoltGet is opened. There is no clipboard watching.
- **Android 8 to 10: a phone restarted in the first ten seconds of a download** may not start VoltGet again. Android
  writes VoltGet's wish to be started after a restart down some seconds later, and only from Android 11 can an app ask
  for it to be written at once (preview.4 does). Opening VoltGet goes on with the download from where it was.
- "Remove and delete" knows a finished file by the identity the storage gives it, and by its length. What it cannot show is
  the download's own stays, and VoltGet says so. Files that finished before 1.0.0 have no such record: they stay unless
  their SHA-256 was recorded and still matches; delete them in the file manager. An edit that keeps a file's exact
  length is not noticed: it is still the file the download made.
- Files that were in a torrent's folder before it began always stay when it is removed, even if it completed them. So do
  the files of a torrent begun before 1.0.0. If Android closed VoltGet while the torrent ran, nothing tells the files that
  run wrote from files you put there since: they stay as well, also after the torrent has finished, and VoltGet says so.
- A SHA-256 read from a Metalink file counts as given by you, and Properties calls it yours.
- A downloaded app package (`.apk`) cannot be opened from VoltGet: that needs the permission to install packages, which
  a downloader should not hold without a decision. The file manager opens it.
- An app cannot write by path outside `Download/` and `Documents/`. An SD card is reached with "Save a copy".
- A certificate the person installed is not trusted: an office's own certificate authority does not work yet. Android
  leaves this to each app, and trusting them is a setting that needs a decision (ROADMAP).

## Not proven yet

- **No real phone has run this build** (what to try first: the development records). It was tested on an Android 14 emulator (64-bit) and, as a special 32-bit test
  build, on Android 7.1. Battery, heat, real radios (two networks were tested on the emulator only), the makers' own Androids, Android 8 to 13 and 15 to 17 are open.
- **The engine file for phones (arm64)** has run on no device. The emulator ran the x86-64 one, built from the same sources.
- **Updating from an earlier preview** was checked on the emulator only: from preview.5 to this version, and before that from
  preview.3 to preview.5. Not checked: an unfinished torrent, a queue, a schedule, settings and sign-ins
  made in an earlier preview, the step from preview.1, preview.2 or preview.4, and any update on a phone.
- **The in-app browser with a current WebView.** Its tests pass on Android 14 with WebView 113 of 2023, in which one
  check was cut out that the emulator's calculated processor gets wrong (TEST-RESULTS). Phones have newer ones.
- **Private tabs.** They need a WebView newer than any here, so no test has opened one. The button is missing on the
  older ones, as it should be.
- **The new design and Share to VoltGet on a real phone.** Both ran on an Android 14 emulator only. Sharing was tested
  with a test's own shares, not from real apps, whose shares differ from one another.
- **Saving a file that a page makes itself** (`blob:`) failed now and then in earlier test runs, as the first use of the
  browser. It worked in the last 15 starts of 15, three of them right after a restart of the device. The cause was not
  found, so it may still happen.
- **The wording in Arabic** was not read by a native speaker. The lines to check are in the development records.
- TalkBack was not tried by ear; only the names and roles it reads were checked.

- **Why a byte goes missing under the emulator is not known** (B-28). On the Android 14 emulator a response sometimes
  lost one byte, kept its announced length and was then cut: every byte after the loss was written one place early, up
  to the cut (stretches of 56 to 115 KB). This was seen after abrupt restarts over the emulator's forwarded connection
  (adb reverse) and once over its own network with no restart. It was never seen on Windows or Linux, nor in the host
  tests. Whether it comes from the emulator's network or the guest system was not traced: it was not seen often enough
  to capture. VoltGet now checks against the server the 16 KiB before every place a response was cut and every place a
  download resumed from (the seam witness), and again before the file takes its name. A difference that is the
  server's bytes shifted by one place, under the same strong ETag, is fetched again: everything the cut response
  wrote, not only those 16 KiB. Any other difference stops the download as two versions of the file, and nothing is
  published. Where the ranges of one download meet, up to 16 KiB are compared in the same way (B-42), for a download
  held to an ETag or Last-Modified. Not caught: damage in a file that came in one response with no cut, and damage that
  leaves the bytes before the next seam or range as they should be (a byte lost and another repeated before it, or a
  byte changed in place). These end with the right length, and only a checksum the server or the person gives would
  show them. A seam the server will not serve that small range for is published marked as unverified, not as checked.
- **The mobile data allowance on a real phone** (B-31). On the emulator VoltGet counts 4 to 21 % less than the test
  server sent, with this engine and with the one before its change (B-04). On Windows the same tests pass. On the
  Linux test machine they fail in about half of the runs, with this engine and the older one, and there VoltGet counted
  up to 24 % more than was sent (B-25). A later comparison of one allowance test says nothing about the old engine: its
  test program did not compile, and only this engine's side ran (4 of 4). Whether a phone counts right was not measured.
  **The allowance is approximate: do not rely on it as a strict usage limit.** Set it well below your plan's limit.

## Not built yet

- No MP3 and no conversion: Android has no encoder for it. A stream in a format Android cannot write into a file (AC-3
  sound, for example) is not offered.
- No site extractor, so no downloads from YouTube and the like. This one is a decision, not a gap.
- A file a site sends in answer to a form (POST) cannot be taken. What a page makes itself (`blob:`) can, up to 100 MB.
- Private tabs need a recent WebView; on others the button is missing.
- When the allowance for mobile data starts anew (a new day or month) and VoltGet is closed, downloads go on at the next
  Wi-Fi or when VoltGet is opened, not at that minute.
- The advertisement filter knows hosts only. An advertisement from the page's own host stays.
- Seven of the desktop's languages are missing: Czech, Dutch, Greek, Romanian, Thai, Traditional Chinese, Egyptian
  Arabic. The new translations were made by machine and not yet read by native speakers. The engine's refusals of a
  request ("not a supported address") are in English.
- No list of single torrent peers, no widget.
- Archives are not opened and files are not scanned.

## Shared with the desktop release

The open issues of the engine: `docs/V1-KNOWN-LIMITATIONS.md`. The speed limit window saved
less than 15 s before its start, which could start up to 15 s late, is fixed in preview.4.

## Requirements of publishing, not of the code

- A release signing key, kept by the owner. Every build so far is signed with a development key under the
  name `com.voltget.android.preview`, and an app signed with another key cannot update it. The bundle for a store
  (`.aab`, `com.voltget.android`) is unsigned. Updating itself was tried on the emulator only, with test packages and a
  test key.
- **The public app is another app to Android than a preview.** It installs beside it and starts empty: the list,
  unfinished downloads, queues, schedules, settings, saved sign-ins, bookmarks and history do not come along. Before
  changing over: finish or cancel what is unfinished in the preview, use *Export links* there and *Import links* in the
  new app, enter sign-ins again, then remove the preview. The exported file holds addresses only, as they were given,
  with any login or token in them. Finished files stay in Download/VoltGet, but the new app does not list them.
- A Google Play developer account, the data safety form, a privacy policy page and a video showing the transfer job.
- Developer verification, also for an APK from a web site (enforced in four countries since 2026-09-30).
- A test on real phones of several makers.
