# Proxy

Options › Proxy decides how VoltGet reaches the internet: directly, through a
proxy entered there, or through whatever Windows is set to. The same answer
applies to every route that makes connections: HTTP/HTTPS downloads, FTP/FTPS,
streams (manifest, segments, yt-dlp), probes, the debrid provider's API and the
updater.

**The rule behind all of it:** a configured proxy that cannot be used (it is
unreachable, refuses the password, or a Windows proxy script fails) stops the
download with a reason. VoltGet never quietly connects directly instead.

## Kinds

| Kind | Names resolved by | Sign-in | Notes |
|---|---|---|---|
| HTTP (CONNECT) | the proxy | Basic, Digest, NTLM and Negotiate with the user name + password; NTLM/Negotiate with the user's own Windows sign-in only when they allowed it for this proxy | TLS runs end to end through the tunnel; the proxy sees host and port, never the path. |
| HTTPS (TLS to the proxy) | the proxy | as HTTP | The proxy's certificate is checked as an origin's is (a refused one is never sent anything); `CONNECT` and the sign-in travel encrypted; an HTTPS origin's own TLS runs inside the tunnel. FTP cannot go through it. (ENG-053) |
| SOCKS5 | the proxy | user name + password (RFC 1929) | |
| SOCKS4a | the proxy | a user id only | SOCKS4 for IPv4 addresses, SOCKS4a for names. It has no password, so the UI hides that field and none is sent. An IPv6 address cannot be reached through SOCKS4 and fails with that reason. |
| Windows settings (`system`) | per the answer | none | See below. Host, port and user name are not used. |

A PAC list ("follow Windows") is tried in its order (ENG-053): a proxy
that cannot be reached or cannot open the tunnel hands the connection to the
next entry, and to a direct connection only where the script lists
`DIRECT`. A refused sign-in or a destination the download may not reach ends
it. A proxy the user entered has no list: nothing ever goes around it.

Plain HTTP without a tunnel (ENG-053). CONNECT stays the only way by default,
so a proxy never sees the paths or headers of what goes through it. Some
proxies refuse to tunnel to port 80 and take plain-HTTP requests as they are
instead. Only for a proxy the user entered and allowed it for
(`plain_http_via_get`), and only after the proxy refused a tunnel to port 80
with 403 or 405, a plain-HTTP download's requests then go to the proxy in
absolute form with its sign-in, and the log says once that the proxy sees
their addresses and headers. HTTPS is never sent this way.

Signing in to an HTTP proxy (ENG-052). The configured account answers
whatever the proxy asks: Basic, Digest (computed over `CONNECT` and the
host:port), NTLM or Negotiate (through Windows SSPI, on the same connection).
Basic is sent unasked only until the proxy has asked for something else; from
then on that proxy is answered as it asked, so a Digest or Windows proxy is
not sent the password in clear again. The user's own Windows sign-in is used
only for an HTTP proxy they entered and allowed it for (`windows_sign_in`),
never for "follow Windows" (system or PAC) or SOCKS, so a proxy the network
names cannot collect it. A refused answer, a challenge nothing may answer, or
more than four rounds ends the attempt (`proxy_auth_rejected`); a proxy that
closes the connection after its challenge is answered on the next one.

Proxy passwords are sealed with DPAPI before they are saved, never returned to
the UI, and never appear in an error message.

## Following Windows

With **Use Windows proxy settings**, VoltGet asks WinHTTP, once per download, for
the proxy to use for that address. WinHTTP evaluates what the user's Internet
settings say:

* a fixed proxy (`host:port`, or `http=…;https=…;socks=…` per scheme);
* a proxy auto-config (PAC) script. WinHTTP fetches and runs it, so VoltGet
  carries no JavaScript engine of its own;
* proxy auto-discovery (WPAD).

What a failure means is deliberate:

* **Auto-detection finding nothing** (no WPAD server, the usual case at home with
  "Automatically detect settings" on) means *no proxy*, as it does for Windows
  and every browser. A fixed proxy, if one is also set, still applies.
* **A configured PAC script that cannot be fetched or run** is an error. The
  settings say a script decides, so the download stops.

A `socks=` entry is used as SOCKS4, which is what Windows means by it. Resolution
runs off the async threads because a PAC script may be downloaded. WinHTTP only
resolves http and https, so an FTP address is asked about as the same host over
http. Debrid routes are resolved for the provider's API address, and the updater
for its release host.

**Import from Windows** reads the same settings and fills in the form. It never
saves anything. A fixed proxy fills kind, host and port. Automatic configuration
selects *Use Windows proxy settings*. Windows' bypass list fills the bypass box.

## Bypass list

"Connect directly to" is a list of hosts that skip the proxy, one per line (`;`
and `,` also separate entries). It applies to a proxy entered here and is added
to Windows' own list when following Windows.

| Entry | Covers |
|---|---|
| `intranet.example` | exactly that host |
| `.example.com` | example.com and every name under it |
| `*.example.com`, `10.1.*` | a wildcard pattern (`*` matches any run of characters) |
| `192.168.1.20`, `::1` | that address |
| `10.0.0.0/8`, `fd00::/8` | an address range. Only literal addresses match; names are not resolved to decide |
| `<local>` | names without a dot, such as `localhost` or `nas` |

A host on the list is connected to directly, from the same adapter the download
would use. A host off the list still requires the proxy. The list is kept when
the proxy itself is changed, is limited to 200 entries of up to 253 characters,
and accepts only the characters those forms need.

## Test Connection

**Test Connection** opens a connection to `www.microsoft.com:443` the way a
download would: the saved settings, the bypass list, the adapter choice and the
proxy's sign-in. Only the connection is made: nothing is requested from the
site. The result says whether
it went through a proxy (`host:port`) or directly, how long it took, or why it
failed. The password is never in the message. The Core call
`test_proxy(target)` accepts any http, https or ftp address; the UI uses the
default.

## Not covered by the proxy

* **MMS** recordings: FFmpeg's MMS client cannot use VoltGet's proxy, so an MMS
  download with a proxy configured is refused rather than sent around it
  (docs/MMS.md).
* **Torrent** peer traffic has its own proxy story, covered in docs/TORRENT.md.

## Tests

`crates/voltget-app-api/tests/proxy.rs` runs real downloads through local HTTP
CONNECT, SOCKS5 and SOCKS4a proxies. The proxy's own counters are the evidence
that traffic went through it. The same file covers bypass entries going direct
while other hosts still need the proxy, validation, Test Connection through a
live, a refusing and a dead proxy, and the Windows mode against this machine's
own settings. `voltget-core/src/net/system_proxy.rs` unit-tests the parsing of
Windows proxy lists; `net/proxy.rs` unit-tests the bypass rules.
