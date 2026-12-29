# Windows Media (MMS) streams

Implementation: `Run::mms` in `crates/voltget-app-api/src/media_job.rs`; the
test server `crates/voltget-testserver/src/mmsh.rs`; tests
`crates/voltget-app-api/tests/mms.rs`.

`mms://`, `mmsh://` and `mmst://` addresses are accepted and become media
downloads (`MediaKind::Mms`). VoltGet does not implement the MMS protocols
itself: it records the stream with the approved FFmpeg helper
(`docs/MEDIA-HELPERS.md`), which reads MMS over HTTP (`mmsh`) and the MMS TCP
protocol (`mmst`).

* `mms://` is tried as `mmsh://` first — what Windows Media Services answered
  on port 80, and what survives firewalls — then as `mmst://`.
* FFmpeg copies the stream without re-encoding into an ASF file named after
  the address (`.wmv`, `.wma`, or `.asf`), under a name nothing else has.
  Progress is the recorded size, read from FFmpeg's `-progress` output.
* FFmpeg is started with an argument list, never through a shell, in a
  private temporary folder, with a clean environment, contained in a job
  object and killed on cancel (`voltget-helpers::process`).
* A stalled server ends the recording after 30 s without data
  (`-rw_timeout`); a live stream records until the user stops it (24 h at
  most).

## Honest limits

* **Without FFmpeg** the download fails at once as *needs FFmpeg*
  (`NeedsHelper`), is not retried, and the message says what is missing.
  FFmpeg is installed with VoltGet (an LGPL build, `docs/MEDIA-HELPERS.md`),
  so this happens only when its files are missing or were changed.
* FFmpeg makes its own connections, so VoltGet's **adapter binding and
  Multi-WAN do not apply** to MMS.
* **A configured proxy refuses MMS**: FFmpeg's MMS client cannot use it, and
  VoltGet never sends a download around the proxy. The message says so.
* The download's destination policy is checked before FFmpeg starts: an MMS
  address from a web page that resolves to this computer is refused.
* No MMS resume: an interrupted recording starts again.

## Validation

`tests/mms.rs` records an ASF made by the approved FFmpeg 9.0.1, served by a
test server that frames it as Windows Media Services did (`$H` header, `$D`
data packets, `$E` end; describe then play request), through both `mmsh://`
and `mms://`. FFmpeg logs "Error during demuxing: I/O error" at the end of an
MMSH stream and still exits successfully with the complete recording; this
is FFmpeg's end-of-stream handling, not data loss. Public MMS servers are
essentially gone (Microsoft deprecated MMS), so no real-service validation was
possible here.
