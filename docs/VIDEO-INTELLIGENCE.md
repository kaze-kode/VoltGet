# Video Intelligence System (V1.0)

The living specification of VoltGet's browser video downloading: what the
parts are, the contracts between them, and the rules every part keeps. The
Stage A audit that this builds on is the development records;
the evidence for each package is in the development records.

## 1. The user's path

Open a video → the VoltGet tab over the player → **Download** (the
recommended choice: the best quality) starts at once and its Progress window
opens; the arrow (collapsed until opened) lists every real choice, each also
started at once → a complete, verified file.

The right-click **Download with VoltGet** on a video does the same with the
recommended choice. Round 93 (owner requirements 1–3) removed the
confirmation step from these one-click paths: the person's click on VoltGet's
own button or menu item is the explicit action. Nothing starts a download
without it. The clipboard rule is unchanged: copied pages and text never
prompt; only an identifiable download link may.

**Reading order (round 93).** A manifest the player itself loaded (HLS, DASH)
is read natively first, on every site: one GET, no helper process. The site
reader (yt-dlp) runs only when the browser saw no manifest (YouTube), when the
native read gives no choice, or for a page with nothing captured; any failure
of it falls back on what the browser saw. A Vimeo page is read through its
player (`player.vimeo.com/video/ID`, `?h=` for unlisted) with the page as
referer, and an embedded player with the embedding site's origin as referer
(`embedder_url`, feature `media_embedder`). Numbered segment series and
byte-range pieces are never offered as files.

**One whole file over a stream (round 93, speed).** On a known video site, a
captured stream whose recommended choice is at least 128 MB (or 4.5 minutes,
when only its length is known; an HLS master's length comes from the variant
the probe already reads for keys) is checked against the site reader for at
most 6 s. When the site recommends the same picture or better as one whole
file (picture and sound together, fetched as it is), that is the answer: the
Core's file engine downloads it with many connections at once (Vimeo 720p:
80-86 Mbit/s against 60-64 for its HLS). In the choices, such a single MP4
counts as compatible as the best named codec at its level even when the site
names no codec, and wins ties with a stream.

**First click, progress and cancelling (2026-12-27).** This replaces what the
paragraphs above say about the first click and the 6 s wait.

* The first click opens the menu at once and downloads nothing. Rows appear as
  they are found and never move; later ones go under "More choices". When the
  button itself names a choice (`1080p · TS`), one click downloads exactly it.
* A reading runs over a port (`voltget-media`): `analyze` in, any number of
  `progress`, one `done`. Closing the port (menu closed, page left) ends it in
  the extension, in the bridge (`media_cancel`) and at the helper processes.
* The native choices are the first answer. The site's one whole file is looked
  up while they are already shown and is added as another choice (`one_file`),
  never swapped in for one that was shown.
* Features `media_progress`, `media_cancel`, `media_output`. `media_analyze`
  gains `progress`, `fresh`, `target` (tab, frame and player, opaque),
  `duration_ms`, `several`; the answer gains `partial` and `code` (`protected`,
  `sign_in`, `region`, `refused`, `expired`, `gone`, `timed_out`, `network`,
  `server_busy`, `helper_missing`, `not_readable`, `unsupported`, `no_video`,
  `busy`, `failed`), which the browser says in its own language.
* One connection reads four videos at once and holds sixteen; the rest are told
  `busy`. Nothing else on the connection waits for a reading. The same question
  asked twice at the same time by the same browser is read once.

**File type.** `outputs` of a choice are the files it can become:
`original`, `mp4`, `mkv`, each with its `container` and `processing`. Nothing
asked for: `original`. None re-encodes; only an MP3 choice converts.

**Exactly the chosen one.** A choice names its representation (`mark`: a hash
of its address without the query, resolution, rate and groups). If the source
no longer has exactly that one, the download stops with `media_choice_gone`,
keeping what it has; it never takes another.

**Which video (lib/videos.js `pick`).** What a frame loaded since the player
last began a source; when that cannot decide (several blob players in a frame,
an old capture, a page's service worker) the player's own length must match
the stream's, or it is not offered.

## 2. Parts and responsibilities

| # | Part | Where | Does | Never does |
|---|---|---|---|---|
| 1 | Discovery | extension `lib/media.js`, `grabber.js` | Collects media *candidates* per tab, frame, element and navigation epoch: manifests, direct media, the page itself | Decide what is downloadable; keep anything beyond the session |
| 2 | Analysis | Core `media_analysis.rs` (+ `voltget-media::probe`, `voltget-helpers::ytdlp`) | Turns candidates into a `MediaAnalysis`: real formats, languages, subtitles, sizes, live/DRM state | Invent a format; return a URL to the browser |
| 3 | Quality intelligence | `voltget-media::choices` (Rust), mirrored in `extensions/browser/lib/choices.js` for display only | Ranks complete combinations, removes true duplicates, marks the recommended one | Present a video-only stream as having sound |
| 4 | Planning | Core `media_job.rs` (`plan_*`) | Makes an executable plan from a `MediaChoice`: tracks, processing, disk needed | — |
| 5 | Router | Core `media_router.rs` | Chooses the backend for each track: Core file engine, native HLS, native DASH, or yt-dlp's downloader for deliveries the Core does not speak | Advertise acceleration a backend does not do |
| 6 | Transfer | Core engine (unchanged) | Files and segments, with the existing retry, resume and connection budgets | — (Multi-WAN and torrent are not touched) |
| 7 | Processing | `voltget-helpers::ffmpeg` | Stream copy, mux, join, original-audio extraction, MP3 encode, subtitle sidecar/embed | Re-encode video; transcode when a copy keeps quality |
| 8 | Verification | `ffmpeg::validate_playable` + `voltget-media::mp3` + checks against the plan | Codec, container, streams, language, duration against the plan, full integrity | Accept a file because it has the right name |
| 9 | Reporting | `map_media_failure`, `MediaState`, progress phases | One job, honest phases (downloading, merging, converting, verifying), honest errors | Collapse unrelated failures into one message |

## 3. Contracts

### 3.1 Native messaging (protocol v1, additive, feature `media_v2`)

The app lists `media_v2` in `hello_ok.features`. An extension that does not
see it keeps the old `add` path; an app that receives an old `add` behaves as
before.

`media_analyze` (extension → app):

```json
{ "page_url": "https://…", "page_title": "…", "frame_url": "https://…",
  "candidates": [ { "url": "https://…", "kind": "hls|dash|video|audio|page", "mime": "…", "size": 123 } ],
  "cookies": [ … per candidate origin, as `add` ], "user_agent": "…", "private": false }
```

Answer `media_analysis`:

```json
{ "analysis_id": "32 hex", "state": "ready|unsupported|protected|live|unavailable|error",
  "title": "…", "duration_secs": 212.4, "engine": "native|site",
  "options": [ { "id": "v1", "kind": "video", "label": "1080p60 · H.264 · AAC", "height": 1080, "fps": 60,
                 "vcodec": "h264", "acodec": "aac", "container": "mp4", "has_audio": true, "hdr": false,
                 "size": { "bytes": 245000000, "exactness": "exact|estimated|unknown" },
                 "processing": "none|merge|remux|convert", "needs": [], "recommended": true } ],
  "audio_languages": [ { "code": "en", "name": "English", "default": true } ],
  "subtitles": [ { "code": "ar", "name": "Arabic", "auto": false, "formats": ["vtt", "srt"] } ],
  "reason": "…", "existing": [ { "download_id": 12, "state": "downloading|completed|paused", "option": "v1" } ] }
```

Rules:
* **No URL leaves the Core.** Options are ids into the Core's in-memory
  analysis (15 min, at most 64 per app run). Signed addresses stay in memory.
* Every option is **complete**: a video option either has audio or says that
  merging adds the chosen audio (`processing: merge`). A video-only stream is
  never offered as a finished video.
* MP3 options exist only when the Core can run the approved FFmpeg.
* Sizes carry their exactness (§6).

`media_download` (extension → app):

```json
{ "analysis_id": "…", "option_id": "v1", "audio_language": "en", "subtitles": ["ar"],
  "subtitle_mode": "sidecar|embed", "mp3_preset": "high|standard|compact", "confirm": true, "private": false }
```

Answer `media_queued` `{ "download_id": 12 | null, "confirmation": "shown|started" }`. With
`confirm: true` (the default from every browser surface) VoltGet shows its
confirmation and creates nothing until the user starts it.

`add` gains an optional `confirm: true` for the context menu (§1).

### 3.2 Core

* `VoltGetCore::analyze_media(MediaAnalyzeRequest) -> MediaAnalysis`
* `VoltGetCore::create_media_download(analysis_id, MediaChoice, CreateOptions) -> DownloadId`
* `MediaRequest` (the persisted job request) gains: `kind: File` (a direct file
  that is post-processed), `selection` (`format_ids` for site media; `variant`
  for native streams), `subtitles`, `subtitle_mode`, `mp3_preset`,
  `title_hint`. All `#[serde(default)]`, so older job stores load unchanged.

### 3.3 State model (`MediaState`)

Shared by the tab, the popup and the app:

| State | Meaning | Shown as |
|---|---|---|
| `no_media` | Nothing playable seen | (tab hidden) |
| `waiting` | A player exists, no source seen yet, and it is **not** playing | "Waiting for the video to start" |
| `detecting` | Playing, sources still arriving | "Looking for the video…" |
| `analyzing` | Asking VoltGet | "Reading qualities…" |
| `ready` | Options available | the menu |
| `unsupported` | The player's source cannot be downloaded (e.g. MSE with no manifest, site not supported) | "VoltGet can't download this player's video" |
| `protected` | DRM | "This video is protected (DRM)" |
| `live` | A live stream (capture offered) | "Live · Record" |
| `unavailable` | The source refused (gone, expired, sign-in) | the reason |
| `disconnected` | Native host missing or app not running | "VoltGet isn't running" / "isn't installed" |
| `refused` | The app refused the request | VoltGet's own reason |
| `error` | Anything else | the message |

"Play the video first" exists only as `waiting`, and only when the element
reports `paused === true` and has never played.

## 4. Choices (quality intelligence)

1. Collect complete combinations: muxed formats as they are; for each
   video-only format, the best audio (in the chosen language) merged.
2. Remove duplicates by the user-visible key (height, fps, HDR, codec family,
   container, audio language) — keep the smaller download when the key is
   equal; never merge across codec families or frame rates.
3. **Recommended**: the highest resolution and frame rate up to the source's
   best, preferring, at equal resolution and fps, the choice that plays
   everywhere (H.264/AAC in MP4) over AV1/VP9 when the size cost is below
   about 30 %; otherwise the more efficient codec, labelled.
4. Audio: **Original audio** (copied, the default audio choice) per language,
   then **MP3** High (VBR V0, ~245 kbit/s), Standard (VBR V2, ~190 kbit/s,
   default) and Compact (CBR 128 kbit/s), only when FFmpeg is ready. When the
   original is already MP3, MP3 means Original.

## 5. Router

| Delivery (from native probe or yt-dlp `protocol`) | Backend |
|---|---|
| http/https file | Core file engine (segmented, resumable) |
| HLS (`m3u8`, `m3u8_native`) | native HLS |
| DASH manifest | native DASH |
| other yt-dlp protocols (fragment lists, `http_dash_segments_generator` without a manifest, etc.) | yt-dlp downloader, confined (policy proxy, job object, no shell), progress from its JSON template |

One job, one progress, one result record (`MediaOutput.backend`).

**Segments (round 93, speed).** A stream's tracks share one segment queue,
interleaved by their place in the presentation, so the audio arrives beside
the video, not after it; the segment pace and the connection caps bound the
whole queue. A track joined byte for byte is appended in order as its
segments arrive; a `joined` record (segments, bytes), rewritten before each
segment's own file is deleted, lets a resumed attempt cut the track back to
it. Measured on a 939 MB DASH video on a hard disk: 19 s after the video's
last byte became 6 s.

**Multi-period DASH** (ad breaks, chapters): every period is planned with the
same choice (`plan_dash_periods`) and joined as its own sequence, each opened
by that period's initialization section, so its timestamps follow the last
(`PeriodsPlan::joined`; FFmpeg joins the sequences by stream copy). Periods a
stream copy cannot join (a track appears or disappears, the container or a
codec family changes, DRM in any period) are refused before anything is
fetched, naming the two periods. Subtitles are not offered for multi-period
presentations: a first-period track would cover only part of the programme.
The output is decoded to the end before it is published, so a join that does
not play through fails rather than completing.

## 6. Sizes

* `exact`: a byte length the source states for this exact output (direct
  file `Content-Length`/`Content-Range` total; yt-dlp `filesize`; a finished
  job).
* `estimated`: computed (bitrate × duration; yt-dlp `filesize_approx`; a
  stream's bytes ÷ segments × segments total). Always shown with "≈".
* `unknown`: no basis. Shown as nothing.

## 7. Files

* Name from the verified title (site metadata or the page title the user
  saw), else the URL's last meaningful segment; sanitised by
  `naming::sanitise_file_name` (Windows-illegal and bidi characters, reserved
  names, 200-byte cap), NFC-normalised; one numbering scheme (`name (2).ext`).
* The extension is the real container (`mp4`, `mkv`, `webm`, `m4a`, `opus`,
  `mp3`, `ts`). Subtitles: `name.<lang>.vtt` / `.srt` beside the video.

## 8. Helpers (shipped with VoltGet)

FFmpeg/ffprobe (LGPL build), yt-dlp, and the JavaScript runtime yt-dlp needs
for some sites are installed with VoltGet under `media\` next to
`VoltGet.exe`. Every file of each bundle is pinned by SHA-256 and re-checked
before use; DLLs are held open against replacement while a helper runs.
Nothing is found on `PATH`, nothing needs Python, Node.js or Deno installed.
Extractor updates come only through VoltGet's signed update channel (§9).

## 9. Extractor updates

A component manifest signed with VoltGet's update key lists the new yt-dlp
build (URL, size, SHA-256, minimum app version). VoltGet downloads it beside
the current one, verifies signature and hash, runs a self-test (version, then
an extraction of a bundled local page), and only then switches; the previous
build is kept for one-click rollback. No code downloaded any other way is run
(`yt-dlp -U` is never used, `--no-remote-components` always set).

## 10. Evidence rules

Levels: code implemented → unit verified → integration verified → real media
output verified → real browser verified → installer verified. A test that
needs a real helper fails without it (`DevCache::required`); a skipped case is
reported as SKIPPED, never PASS; every gate run records the exact helper
builds it used (`scripts/media-gate.mjs`, `crates/voltget-helpers/src/evidence.rs`).
No single test invocation runs longer than one hour.
