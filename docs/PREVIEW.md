# Previewing media while it downloads

Implementation: `crates/voltget-app-api/src/preview.rs` (the copy),
`apps/desktop/src-tauri/src/native.rs::preview_download` (opening it),
the row menu's **Preview** (`model/commands.ts`).

## What it does

**Preview** on a video or audio download that is still going copies what has
arrived *from the first byte on* into a private preview file and opens it
with the default player. The download is not touched — its part file is only
read — and keeps going.

* **What is copied** is the contiguous start of the file as the resume
  manifest records it (the first committed range beginning at byte 0),
  including the written journal's newer ranges (`PARTIAL-FILES.md`), so it
  trails the transfer by at most a tenth of a second. A download that is not
  segmented writes in order, so all of its part file is the start. At most
  512 MB is copied.
* **Not before 1 MB** has arrived from the start: less is nothing a player
  can show, and the row says *not enough has arrived from the start of the
  file yet*.
* **One preview per download**, in `state/preview`, named with the file's own
  extension so Windows picks the player. It is **marked as from the Internet**
  (Mark of the Web) exactly as the finished file will be.
* **Cleaned up** when the download finishes (the file itself opens then),
  when it is removed, and whenever VoltGet starts.

## What can be previewed

| Download | Preview |
|---|---|
| Direct HTTP/HTTPS or FTP, audio or video by its own extension | yes |
| Anything else by extension (a program, an archive, a document) | never — a program is never handed to a player |
| A stream (HLS/DASH) or a video page | no: assembled from segments at the end |
| A torrent with a chosen audio or video file, while it runs | yes, its largest one; see below |
| A Multi-WAN torrent (`TORRENT-MULTIWAN.md`), while it runs | yes, the same way through libtorrent; see below |
| A paused or queued torrent | not offered: the engine reads only a torrent it runs |
| Finished | no: Open plays the file itself |

The extension list is fixed (`MEDIA_EXTENSIONS`), not the category: a user
can map a category to anything, a player must only ever get media.

**Whether the start plays** depends on the format and is the player's to
decide: MKV, WebM, MPEG TS, MP3 and most audio play from their start; an MP4
whose index is at the end of the file cannot until the end has arrived.
Segmented downloads fetch several parts of a file at once, so the start
grows as the first connection's range completes, not byte for byte.

## Torrents

Every torrent, standard or Multi-WAN (`TORRENT-MULTIWAN.md`), runs on
libtorrent (`TORRENT.md`), and its preview takes the same steps in both,
through the shim (`crates/voltget-torrent-lt/shim/lt_shim.cpp`). A torrent's
pieces land anywhere in its files, with gaps between them, so the file on disk
cannot say where its start ends; the engine makes the preview instead
(`TorrentEngine::copy_file_start`).

* **Which file**: the largest chosen file that is media by its own extension.
  The preview is named after that file.
* **Asked for too early**, the engine fetches that file's first 32 MiB
  (`TORRENT_PREVIEW_START`) before the rest of the torrent
  (`TorrentEngine::want_file_start`): each piece of that range gets a
  deadline, earliest first (`set_piece_deadline`), so libtorrent asks its
  peers for them ahead of the rest. Nothing else moves: no new connection is
  made (a Multi-WAN torrent keeps the adapters the scheduler placed), the
  pieces are hash-checked as any other, and what the row counts is the chosen
  files' verified bytes, so a piece fetched early is counted once. Only one
  start is wanted at a time: asking for another replaces it, and the torrent's
  piece order is asked for again when the deadlines are cleared.
* **What is copied**: each piece from the file's first on, only if libtorrent
  says it has it (passed its hash check), read back through libtorrent
  (`read_piece`), never from the file on disk: libtorrent can report a piece
  verified while its write is still queued, and its read sees that write. The
  copy stops at the first piece not there now; nothing is waited on.
* **The end of the file is not fetched early.** A preview is a copy of the
  start, so an MP4 whose index sits at the end would not play from it either
  way. A player reading the torrent as a stream would need it; VoltGet does
  not serve one. (The piece order **first and last pieces first** fetches both
  ends of every wanted file for the whole download; that is a choice the user
  makes, not the preview's.)
* **Not running**: a torrent the engine is not running (paused, queued, or
  before the engine has started) cannot be read. The row does not offer
  Preview then (`previewable` needs a running torrent), and the API's answer
  says why.

Before the torrent consolidation (Torrent program S9, 2026-10-08) standard
torrents ran on librqbit and their preview read librqbit's file stream; that
engine and its one-stream-at-a-time limit are gone from the app.

## Tests

`preview::tests` (media names only; only the start is copied; never over an
existing file; clearing takes only that download's preview, `7-` is not
`70-`), `tests/preview.rs` (the preview is byte for byte the origin's start,
one per download, gone on completion; a program is refused; cleared at start
and on removal), `test/preview.test.tsx` (offered only where the Core says,
asked of the shell by id). Torrents: `preview::tests` (the largest chosen media
file, by extension), `voltget-torrent/tests/local_swarm.rs`
(`a_files_start_comes_first_when_wanted_…`: unasked, the film starts only with
the filler done; asked, with the filler under half done; a mutation without
the request fails it; nothing is copied before it arrives, and the copy is the
film's own start), `tests/torrent.rs`
(`a_torrents_film_can_be_previewed_while_it_downloads`: through the Core, early,
byte for byte, not offered while paused, gone on completion);
`tests/torrent_multiwan.rs` (`a_multi_wan_torrents_film_can_be_previewed_…`,
built with `torrent-multiwan`: over both adapters, early, byte for byte, the
film's bytes unlike the file before it, counted once; mutations without the
deadlines, reading from the piece start, or copying past a missing piece
each fail it); `test/preview.test.tsx` (a downloading torrent row offers
Preview by mouse and by keyboard, and only when the Core says so).
