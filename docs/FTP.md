# FTP and FTPS

Implementation: `crates/voltget-core/src/ftp.rs` (the client), `run_ftp` and
`ftp_probe` in `crates/voltget-core/src/session/mod.rs` (the download), the
test server `crates/voltget-testserver/src/ftp.rs`, tests
`crates/voltget-app-api/tests/ftp.rs`.

An FTP download is an ordinary VoltGet job: queues, categories, the
scheduler, priorities, speed limits, retries, the part file, malware scan and
archive handling all apply exactly as to HTTP.

## Addresses

| Scheme | Means | Port |
| --- | --- | --- |
| `ftp://` | plain FTP | 21 |
| `ftpes://` | explicit TLS: `AUTH TLS` on the control connection, required | 21 |
| `ftps://` | implicit TLS from the first byte | 990 |

`ftpes://` is FileZilla's name for explicit TLS. If a server refuses
`AUTH TLS`, the download fails; VoltGet never falls back to sending the login
in the clear. With TLS the data connection is protected as well
(`PBSZ 0`, `PROT P`) and resumes the control connection's TLS session, which
servers such as vsftpd require. Certificates are checked against the Windows
store like HTTPS.

A login may be in the address (`ftp://user:password@host/file`), set on the
download, or saved for the server (Options › Connections › Site logins). A
login in the address is moved into the download's sealed login when it is
added, so the stored and shown address never contains the password (HTTP
addresses get the same treatment). Without one, VoltGet logs in as
`anonymous`. A refused login (`530`) fails the download as *Authentication
required* and is not retried.

## Transfer

* Passive mode only: `EPSV`, then `PASV`. The address a `PASV` reply names is
  ignored; the data connection goes to the control connection's host, so a
  server cannot aim it at another machine.
* `TYPE I`; `SIZE` and `MDTM` give the size and the file's identity.
* One connection. FTP servers commonly limit connections per login, and a
  segmented FTP download would need a login per segment; the row says
  "FTP downloads use one connection" rather than implying a limitation of the
  server.
* **Resume**: progress is checkpointed to the resume manifest as it is synced
  to the part file. A pause, a crash or a dropped connection resumes with
  `REST <offset>` from what is on disk, provided the size and modification
  time are what they were; a server that does not answer `REST` starts over
  from zero with the part file truncated. The transfer counts as complete only
  when the server confirms it (`226`) and the size matches.
* **Connections** (control and data) are made by the download's adapter with
  the same binding and destination policy as HTTP, and through the configured
  HTTP CONNECT or SOCKS5 proxy when there is one — never around it. (Many HTTP
  proxies only allow CONNECT to port 443; SOCKS5 carries FTP without that
  restriction.)
* Speed limits, cancellation and the stall timeout apply as for a single HTTP
  stream.
* The password is never written to a log (`PASS <redacted>`), an error, or
  `Debug` output.

## Not supported

Active mode (`PORT`/`EPRT`), directory listings and recursive downloads, SFTP
(an SSH protocol, not FTP), and `auth-int` style data integrity extensions.
