# VoltGet for Android 1.0.0

Android 8 or later, 64-bit phones (arm64) and x86-64 devices. The same version and the same engine source as VoltGet
1.0.0 for Windows and Linux. Developed by KazeKode - Engineered to Flow.

The builds made so far are signed with this project's development key: they install over the previews and keep their
downloads. **The public app has another name and another key: it installs beside a preview and starts empty.** How to take
your links along is in LIMITATIONS.md, *Requirements of publishing*.
**No real phone has run it** (LIMITATIONS.md).

## New in 1.0.0, since preview.5

**Updates and licence**
- VoltGet updates itself: it looks when it starts and once a day, and tells you. Settings › Updates lets it download too,
  download and install, or look only when you ask. Android asks before it installs, unless you gave VoltGet that
  permission, the phone has Android 12 or later and you chose the automatic way. Only a package with KazeKode's
  signature is accepted. A download by itself waits for a network that is not metered. The bundle for a store has no
  updater: the store does it.
- VoltGet is free software under AGPL-3.0-only. The source is at https://github.com/Kaze-Kode/VoltGet.

**Your files**
- "Remove and delete" deletes only files VoltGet can show are the download's own. A file that was replaced since, or that
  cannot be told for certain, stays, and VoltGet says how many stayed and why. Files finished before 1.0.0 have no such
  record: they stay unless their SHA-256 was recorded and still matches.
- Cancel, Remove, Resume and the next start touch an unfinished download's file only when it is that download's own. Another
  file that has its name since stays as it is.
- When the app or the phone stops just after a file got its name, the finished file is found again at the next start
  instead of being downloaded a second time.
- When the list of downloads cannot be written (a full storage), the list says so for as long as it lasts.

**What was checked, and what was not**
- Properties says who gave a checksum: you, or the site. It no longer calls a site's own checksum yours.
- A file nothing was compared with is said to be just that: only its size and one continuous response were checked.

**Adding downloads**
- A series from one line, such as `photo[01-20].jpg`, takes the networks, the speed limit and the other choices you make
  for it; before, only the folder and the queue were taken.
- Of several links, those that fail stay in the field with the reason; the others are added, and pressing Add again does
  not add them twice.
- A wrong checksum typed for one link no longer stands in the way of adding several.

**Live streams, FTP and proxies**
- "Stop and keep" ends the recording of a live stream and makes a file of what was recorded: in the download's actions, on its
  details page and in the notification.
- A malformed answer of an FTP server can no longer close the app, and no wait for one is without an end.
- The proxy settings say what torrents do with the proxy: only a SOCKS5 proxy carries them.

**Reliability**
- If a torrent's progress cannot be saved, for example because the storage is full, VoltGet says so and keeps trying.
- A download's details say when a finished torrent could not be fully confirmed on the disk, and why.
- Files of a paused torrent that were deleted are fetched again when it goes on, and a torrent file you choose after
  VoltGet was restarted is downloaded.
- A late answer of the engine can no longer bring a removed download back into the list, or take a new one out of it.
- A question the engine does not answer ends with a message instead of waiting for ever. A change is never sent twice.
- A torrent whose last writes cannot be confirmed no longer stays at "Checking" without end.

**About VoltGet** names KazeKode, who develop VoltGet, and carries the dedication, in English and Arabic.

The allowance says that VoltGet counts by itself and your operator may count differently. No new permission.

## New in preview.5, since preview.4

**A new look**
- Every screen is redesigned: a rail with All, Active, Waiting, Paused, Completed and Failed and how many are in each;
  a live overview; blocks that show which parts of a file have arrived.
- Press a download to see its speed, time left, connections and networks under the list, or beside it on a wide screen.
- New places: Library for finished files, "When and how" for networks, allowance, queues and battery, and network
  insights with statistics.
- Adding a download has a page of its own, with the server's answer, the folder, the queue, the networks and the
  checksum in view.
- The browser lists a page's videos and sound by quality under the page, with one button to download the chosen one.
- A failed download says why it stopped, what is kept, and offers a new address, the browser, or another try.
- Hold a download to choose it and open its menu; copies of several finished files are saved in one go.
- Light and dark, phones upright and on their side, foldables and tablets; Arabic and Persian from right to left, in
  letters made for them.

**Share to VoltGet**
- Share a link, several links, a magnet link or a torrent file from another app. VoltGet asks, adds it to the queue or
  starts it at once, as you choose in Settings. Links you already have are left out and counted.
- A shared web page is never downloaded silently: VoltGet asks, and can open it in its browser.

**Please note**
- The allowance is approximate: do not rely on it as a strict usage limit. Set it well below your plan's limit.
- It installs over preview.3 and keeps its downloads: checked on an emulator with a finished, a running and a paused one.

No new permission.

## New in preview.4, since preview.3

**Restarts and updates**
- A phone restarted in the first seconds of a download now starts VoltGet again, and the download goes on by itself
  (Android 11 and later). Before, Android had not yet written down VoltGet's wish to be started; that now happens before
  the download begins. Android 8 to 10 have no way to ask for this, see LIMITATIONS.md.

**Finished files**
- A download whose name is already taken keeps the other file, takes another name, and is listed and opened under the
  name it really has.
- "Remove and delete" leaves a file alone that was put at the download's name since, unless it has exactly the same
  size (LIMITATIONS.md).

**Engine, shared with Windows and Linux**
- VoltGet compares a small part of the file with the server where a response was cut, where a download went on and where
  two ranges meet. A byte lost on the way is fetched again; a range from the wrong place stops the download instead of
  being saved. This is not a check of every byte: LIMITATIONS.md says what it cannot see.
- A schedule saved just before its window starts is applied on time; it could be up to 15 s late.
- The mobile data allowance: bytes that had arrived but were not yet read are no longer counted twice, and what came
  between two reads far apart is spread over that time. An allowance passed at once past its warning share and its
  limit says both.
- A single file fetch that fails has written what it received before it reports the failure.
- "Resume" pressed right after "Pause" while a download was starting is no longer lost, in a second moment found since.
- On Android and Linux, what the allowance counts as still on its way when a download is closed is now bounded by the
  system's receive buffer, as on Windows; it had no bound.

It installs over preview.1 to preview.3 and keeps their downloads. No new permission.

## New in preview.3, since preview.2

**Video and sound**
- Streams whose picture and sound come apart are saved as one MP4 or WebM. Most streaming pages work this way; before,
  VoltGet had to refuse them.

**Browser**
- Tabs, private tabs, bookmarks, history and suggestions while typing. Links that open a window open a tab.
- Press a link or a picture for long to download it. Files a page makes itself are saved. File upload, full-screen video
  and the sign-in window of a server work.
- Advertising hosts and pop-ups are blocked; you can turn that off. Choose your search engine.

**Downloads**
- Queues, with times to start and stop: every day, some days, or once.
- A link has expired? "New address" checks that another link leads to the same file and goes on from where it was. The
  in-app browser can find it.
- Search, sort and filter the list; choose several at once; priority; a network for each download.
- Download a series from one line, such as `photo[01-20].jpg`. Import and export links.
- Torrents: availability, trackers, the priority of each file.
- Save the name and password of a site once.

**Battery and data**
- Wait for the charger, or while the battery is low. An allowance for mobile data, with a warning before it is used up.
- The list needs far less of the processor while something downloads.

**The app**
- With "Wi-Fi and mobile data together" off, mobile data is left alone on an unlimited plan too.
- Letters at twice the size, long languages and Arabic: nothing is cut off any more.
- Eighteen languages (two before). A Quick Settings tile with the speed. Shortcuts on the app's icon.
- On a tablet the list and a download stand side by side.

**Engine, shared with Windows and Linux**
- Closing VoltGet while a download was just being started or tried again no longer leaves that start running.
- The mobile data allowance counts what really came over the network; it could be well off in either direction.
- A server that does not answer holds up its own download only, not the next one or the start of VoltGet.
- Downloads started together to which a server gives one and the same name no longer write into one file.
- A speed limit set in the moment a download starts takes hold at once. The same for torrents.
- "Resume" pressed right after "Pause", while a download was just starting, is no longer lost.
- A server that asks for a pause between requests is no longer taken for one that allows few connections.

It installs over preview.1 and preview.2 and keeps their downloads. Two permissions are new: to start at the minute a
schedule says (Android asks you first), and to go on after the phone was restarted.

## What it does

- Downloads with VoltGet's own engine, the one of Windows and Linux: many connections, adapted to each server; pause,
  resume and recovery; checks by length, validators and SHA-256.
- HTTP, HTTPS, FTP, magnet links and torrent files, with a choice of the files in a torrent.
- Share a link from any app, or select it and choose "Download with VoltGet", or paste it.
- A browser inside the app, for downloads that need the site's sign-in. It finds video and sound on a page and saves
  streams in one piece.
- Downloads go on with the app closed, with one quiet notification, through Android's own transfer job (Android 14 and
  later) or a foreground service (8 to 13). They go on after Android ended the app.
- Wi-Fi and mobile data together, only if you turn it on. Unmetered networks only, speed limits, proxies.
- Files are saved to Download/VoltGet, where every app finds them. "Save a copy" reaches an SD card or a cloud app.
- Saved passwords sealed by the Android Keystore. No account, no ads, no tracking.
- Eighteen languages, right to left too; light and dark; large text.

What does not work yet is in [LIMITATIONS.md](LIMITATIONS.md), and it is worth reading before a test.
