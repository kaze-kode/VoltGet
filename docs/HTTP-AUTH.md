# Site logins and a download's request context

Implementation: `voltget-core/src/net/auth.rs` (Basic and Digest),
`voltget-core/src/net/sspi.rs` and `InterfaceClient::answer_integrated` in
`net/client.rs` (Windows sign-in: Negotiate, NTLM, Kerberos),
`RequestContext` in `voltget-core/src/net/context.rs` (what goes where),
`voltget-app-api/src/credentials.rs` (saved logins, validation, sealing).

## Logins

A download can carry a user name and password of its own, or use one saved
for its site (Options › Connections › Site logins). Either is used the same
way:

* **Only in answer to a challenge.** Nothing is sent until the origin answers
  `401` with `WWW-Authenticate`. A server that never asks never receives the
  password, and one that only redirects never sees it.
* **Only to that origin.** The login belongs to the scheme, host and port of
  the URL the user gave; a redirect to another host, or a debrid link on a
  provider's host, gets none of it.
* **Basic** (RFC 7617) and **Digest** (RFC 7616: MD5, MD5-sess, SHA-256,
  SHA-256-sess, `qop=auth`, `userhash`), the strongest the server offers.
  Digest is answered per request — the request's own method (a POST or PUT is
  answered for itself, ENG-042) and URI, a nonce count that
  rises with every request, a fresh client nonce — so every range of a
  segmented download is admitted. A nonce the server rotates (`stale=true`)
  is answered again without failing the download.
* **A refused login is not retried — it waits for a new one.** The same
  credentials refused a second time are never sent again. The download does
  not fail: it waits, Queued, as *waiting for a login*
  (`WaitReason::Credentials`), with the error kept. It goes again by itself
  when a login is saved for its site (`set_site_login`), when its own login
  is changed (`set_download_login`), or when the user retries. The same
  holds for FTP's "not logged in" (530) and for a proxy that refuses its
  sign-in (woken by a change of proxy settings). A 403 is not a login
  problem and stays Failed (`docs/RETRY.md`).
* `auth-int` and Bearer challenges are not answered. A bearer token can
  still be configured directly (below).

## Windows sign-in: Negotiate, NTLM and Kerberos

Company intranets, SharePoint and IIS file servers ask for Windows
integrated authentication: `WWW-Authenticate: Negotiate` (SPNEGO: Kerberos
where a domain can issue a ticket, NTLM otherwise) and/or `NTLM`.

**Windows does the cryptography.** VoltGet implements no NTLM or Kerberos:
it hands tokens between Windows' Security Support Provider Interface (SSPI:
`AcquireCredentialsHandle`, `InitializeSecurityContext`) and the HTTP
headers. Negotiate is preferred when a server offers both.

**Whose credentials.**

| When | Identity |
|---|---|
| The download has its own login, or one is saved for its site | That user name (`DOMAIN\user`, `user@domain` or `user`) and password, handed to SSPI for one call and wiped. It is the login the user gave that site, so it is also used for that site's Basic or Digest. |
| Otherwise, when the site is in the Windows sign-in policy | The Windows logon of the user running VoltGet. Nothing is stored or read: SSPI uses the logon session. |
| Otherwise | Nobody: the challenge is the answer, and the download waits for a login (`WaitReason::Credentials`), exactly as for a refused Basic login. |

**The policy** (Options › Connections › Windows sign-in; `windows_sign_in`
in the settings, `set_windows_sign_in`): the Windows logon goes, without
asking, to **intranet sites** (a name without dots such as `fileserver`,
`localhost`, a name under `.local`, or a private, link-local or loopback
address; on by default, as Windows' own Intranet zone does) and to **listed
sites** (host names; `*.corp.example` is that domain and every name under
it; at most 64). Any other site asking for Windows sign-in does not get it:
offering the logon to every server that asks would let any web page collect
sign-in attempts. Changing the policy lets downloads waiting for a login go
again.

**Connection-bound.** Every leg of the handshake travels on the same
connection, and that connection is then authenticated
(`InterfaceClient::answer_integrated`):

* A request is sent as usual. A `401` offering Negotiate or NTLM has its
  body read to the end (at most 64 KiB), and the handshake runs on that
  connection: token, server challenge, token, up to four legs. SSPI calls
  run off the async reactor (Kerberos may reach a domain controller).
* Such connections speak **HTTP/1.1 only** (ALPN offers `http/1.1`): Windows
  does not do integrated authentication over HTTP/2.
* An authenticated connection is pooled **under the identity** (the pool key
  names the user, never a password) and carries later requests (every range
  of a segmented download) with no header, as IIS expects. A connection
  authenticated for one identity is never given to a request for another or
  for none; every download has its own clients, so nothing is shared between
  downloads.
* Once an origin is known to want Windows sign-in, a new connection to it
  signs in with its first request instead of first being refused.
* A server that authenticates **every request** (not the connection) is
  answered on every request.
* A refused sign-in (the server answers a plain challenge again) is a `401`
  like any refused login: the download waits for a login; an explicit login
  that Windows refused can be changed or removed on the download.
* **Only the credential origin.** The identity travels to the client only on
  requests to the origin of the URL the user gave (`ConnectionAuth`); a
  redirect to another host, a provider's or a debrid link gets no token.
* **Extended Protection (channel binding).** On HTTPS the handshake carries
  the TLS channel's `tls-server-end-point` binding (RFC 5929: the server
  certificate's hash with its own signature hash, SHA-256 for MD5 or SHA-1),
  so a server that requires Extended Protection can accept it and a token
  relayed to another TLS channel is refused there.
* A proxy's own sign-in stays separate (`PROXY.md`, ENG-052): Basic, Digest,
  NTLM and Negotiate with the proxy's own account, and the Windows logon only
  for an HTTP proxy the user allowed it for. Windows sign-in to an origin
  works through a proxy (inside the tunnel).
* Errors carry the SSPI status code only (`Windows sign-in handshake failed
  (0x8009030c)`), never a user name or password.
* **Which mechanism answered.** `Negotiate` carries Kerberos when a domain
  can issue a ticket for `HTTP/host` and NTLM otherwise, and the header looks
  the same either way. Every accepted sign-in is logged (info) with the
  mechanism it actually used:
  `Windows sign-in accepted host=… port=… scheme="Negotiate" mechanism="Kerberos"`
  (or `"NTLM"`); a refusal is logged the same way, and a proxy's
  (`Windows sign-in to the proxy accepted`). The mechanism is what Windows
  says it negotiated (`SECPKG_ATTR_NEGOTIATION_INFO`), else what the tokens on
  the wire carried (`sspi::token_mechanism`: a Kerberos AP-REQ/AP-REP, an
  NTLM message, or SPNEGO around either). The line names no user and carries
  no token. A domain site that should use Kerberos but logs `NTLM` has a
  missing or wrong `HTTP/host` service principal name.

**Tests.** The test origin checks every token with Windows itself
(`voltget-testserver/src/windows_auth.rs`: `AcceptSecurityContext` per
connection, the authenticated user read back with `QueryContextAttributes`,
and the user name each NTLM AUTHENTICATE message carried). On this machine
the current user's logon really authenticates; Negotiate falls back to NTLM
inside SPNEGO for lack of a domain. Given the TLS channel's binding, the
origin hands it to `AcceptSecurityContext` with every token, as IIS does with
Extended Protection on, and records the mechanism of each accepted handshake
(for a same-machine Negotiate handshake Windows names only "Negotiate", so the
origin then reads it from the NTLM message the handshake carried).

`voltget-core/tests/windows_auth.rs`: Negotiate, NTLM and both offered,
current user, over four connections, each authenticated once and then reused
without a header, the origin seeing the Windows user; no identity: nothing
sent, 401; wrong explicit credentials refused by Windows, the origin seeing
the given `DOMAIN\user`, the error naming neither; a redirect to another
origin carrying no token; a per-request server; a crash and resume; through
a proxy; client and server both reporting NTLM for Negotiate here; one
`Windows sign-in accepted … mechanism="NTLM"` line per handshake the origin
accepted, naming no user and carrying no token; **Extended Protection**:
in process and end to end over HTTPS, a handshake bound to the channel the
server sees is accepted and one bound to another channel (a relayed token) is
refused by Windows with `SEC_E_BAD_BINDINGS` (0x80090346), for Negotiate and
NTLM; `real_domain_negotiate_uses_kerberos` (ignored, below).
`voltget-app-api/tests/windows_sign_in.rs`: an intranet (loopback)
site by default; a site outside the policy waiting for a login until the
policy lists it; a refused explicit login replaced; HTTPS over HTTP/1.1 with
the channel binding; the policy surviving a restart; bad site names refused.
Unit: challenge parsing, pool keys, the channel-binding hash choice, the
policy's intranet rules and patterns; the mechanism read from crafted
Kerberos, NTLM and SPNEGO tokens, from every truncation of them and from random
bytes; Windows' own first Negotiate token here reading as NTLM.

**Not validated here.** **REAL KERBEROS DOMAIN VALIDATION PENDING**: this
machine is not joined to a domain, so the Kerberos leg of Negotiate (a ticket
for `HTTP/host`) has not run; the code path is the same SSPI calls with the
same service name. On a domain-joined machine, as a domain user, against a
file on an IIS site with Windows authentication:

```text
set VOLTGET_KERBEROS_URL=https://intranet.corp.example/files/test.bin
cargo test -p voltget-core --test windows_auth real_domain -- --ignored --nocapture
```

It passes only if every accepted sign-in logged `mechanism="Kerberos"`; the
desktop app's log shows the same line for a download made there.
**Extended Protection "Required" on a real IIS** has not been run: Windows
itself enforces the binding against the test origin (above), but not IIS's
own setting. An explicit login that Windows **accepts** needs a second
Windows account with a known password, which was not created; the explicit
path is proven by the user name reaching the server and Windows refusing a
wrong one.

## A download's own request context

| Field | Sent to | Stored |
| --- | --- | --- |
| Cookie | its origin only | sealed |
| Login | its origin, when challenged | sealed |
| `Authorization` value (e.g. `Bearer …`) | its origin only; wins over a login | sealed |
| Custom headers | its origin only | sealed |
| Torrent tracker / web seed address carrying a secret (passkey, signed link, login) | that tracker or web seed | sealed (`TORRENT.md`) |
| User-Agent | every request | plain |
| Referer | every request | plain |

Custom headers that the engine sets itself or that change what is fetched or
where are refused when the download is created: `Host`, `Range`, `If-Range`,
`Accept-Encoding`, `Content-Length`, `Transfer-Encoding`, `Connection`,
`Cookie`, `Authorization`, `Proxy-*`, `Sec-*` and the other hop-by-hop
headers. Values may not contain line breaks; at most 32 headers, 8 KiB each.

"Sealed" means encrypted with the Windows data-protection API for the user
before the job store is written, exactly as cookies are; `Debug` output
never prints them. A download from a private browser window keeps none of
them past the process. Saved site logins keep the user name in plain text
(it is what the list shows) and the password sealed; the password never
returns to the UI.

Strict resume (refuse to resume on weaker evidence than a strong validator)
is a per-download policy, on by default.

## Large files

Offsets are 64-bit end to end. `crates/voltget-core/tests/large_offsets.rs`
resumes a 5 GiB resource whose first 5 GiB are recorded as done in a sparse
part file: the engine asks only for ranges at 5 GiB and above, writes them
there, and finishes a file of the full length with every tail byte at its
offset.
