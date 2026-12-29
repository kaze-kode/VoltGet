# Providers

Implementation: `crates/voltget-app-api/src/providers.rs` (the registry,
manifests, discovery, running a resolver), `spawn_session` in
`crates/voltget-app-api/src/lib.rs` (where a resolver is asked and its
answer fetched), `crates/voltget-app-api/src/bin/voltget-test-resolver.rs`
(a resolver for tests), `apps/desktop/src/renderer/src/windows/PlatformPanels.tsx`
(`ProvidersPanel`), `apps/desktop/src-tauri/src/platform.rs` (`providers`,
`set_provider_enabled`, `open_providers_folder`).

A provider turns an address into something VoltGet can download. One
registry lists two kinds:

| Kind | What it is |
|---|---|
| **Debrid** (built in) | The Real-Debrid account ([DEBRID.md](DEBRID.md)). It is listed here; how it is used is decided by the download's route, not by this registry. |
| **URL resolver** (installed) | A program the user puts in VoltGet's providers folder and turns on. For an address on a host it names, VoltGet runs it once and downloads the address it answers with. |

Only URL resolvers can be installed. A manifest of any other kind is refused.

## The registry

`CoreState::providers()` returns one `ProviderDescriptor` per provider, the
built-in one first, then every folder under the providers folder in folder
order. The same list is shown in Options > Providers, by the local API's
`providers` method and by `voltget provider list`.

| Field | Meaning |
|---|---|
| `id` | `real_debrid`, or the manifest's id (the folder's name for a broken one). |
| `name`, `version` | From the manifest; for the built-in one, "Real-Debrid" and VoltGet's version. |
| `api_version` | The provider contract, `1`. `0` for a broken one. |
| `kind` | `debrid` or `url_resolver`. |
| `capabilities` | Built in: what `voltget_debrid::realdebrid::capabilities()` reports (`unrestrict_links`, `torrents`, `cached_lookup`, `file_selection`, `host_list`). A resolver: `["resolve"]`. |
| `permissions` | `hosts` it is asked about (built in: `api.real-debrid.com`), `holds_secret` (true only for the built-in one), `runs_program` (true for every installed one). |
| `health` | See below. |
| `timeout_secs` | The manifest's; `30` is shown for the built-in one; `0` for a broken one. |
| `builtin`, `enabled` | The built-in one is enabled exactly when an account is connected. |

### Health

| State | When |
|---|---|
| `ready` | Built in with an account connected; or installed, turned on, and its last run did not fail. |
| `not_connected` | Built in, no account connected. |
| `disabled` | Installed and usable, not turned on. |
| `failing` (`reason`) | Turned on, and its last run failed; `reason` is how. |
| `broken` (`reason`) | Its manifest cannot be read or is refused, or its program is not usable. It cannot be turned on. |

`failing` is kept in memory only (`ProviderState`): a restart, or turning the
provider off or on, clears it. The next successful run clears it too.

## Installing

A resolver lives in its own folder:

```text
<state folder>\providers\<id>\provider.json
<state folder>\providers\<id>\<program>.exe
```

For the installed app the state folder is
`%APPDATA%\com.voltget.desktop\state`. Options > Providers has **Open the
providers folder**, which creates the folder if it is not there and opens it
in Explorer. There is no installer, no download and no update of providers:
the user copies the files in.

Discovery (`discover`) reads every sub-folder each time the list is asked for
and each time a resolver might be needed. Nothing is cached.

### The manifest (`provider.json`)

At most 64 KiB of JSON. Unknown fields are refused (`deny_unknown_fields`).

| Field | Type | Rule |
|---|---|---|
| `id` | string | 1 to 40 characters from `a-z`, `0-9`, `-`, `_`; equal to the folder's name; not `real_debrid`. |
| `name` | string | Not blank; at most 80 bytes. |
| `version` | string | At most 40 bytes (may be empty). |
| `api_version` | integer | Must be `1` (`PROVIDER_API_VERSION`). |
| `kind` | string | Must be `"url_resolver"`. |
| `program` | string | A path relative to the provider's folder, made only of plain names (no `..`, no drive, not absolute), ending in `.exe` (any case), naming a file that exists. |
| `hosts` | array of strings | 1 to 64 host names. None empty; none containing `/`, `:`, a space or `*`. |
| `timeout_secs` | integer | 1 to 60. Optional; default 10. |

Example:

```json
{
  "id": "example",
  "name": "Example Files",
  "version": "1.0",
  "api_version": 1,
  "kind": "url_resolver",
  "program": "resolver.exe",
  "hosts": ["files.example.com"],
  "timeout_secs": 10
}
```

A host matches itself and every name below it: `example.com` serves
`example.com` and `dl.example.com`, not `badexample.com`. Case is ignored on
both sides (a manifest that writes `Files.Example.com` serves
`files.example.com`), and a dot at the end of a manifest's host is dropped.

## Turning one on

* Installed providers are **off** until the user turns them on:
  `GlobalSettings.providers_enabled` is a list of ids, empty by default.
* `set_provider_enabled(id, true)` checks, at that moment, that a folder has
  a valid manifest with that id and a usable program; otherwise it is
  refused ("there is no usable provider with that id"). Turning off always
  succeeds.
* In the UI: the **On** check box in Options > Providers (Advanced detail
  level). It is disabled for a broken provider; the built-in one shows
  "Built in" instead. The local API and the command line can list providers
  but cannot turn them on or off.

## When a resolver is asked

Each time a download's session starts (`spawn_session`: the first start, a
resume, a retry), if:

* the download is not a torrent and not streamed media, and
* at least one provider is turned on, and
* an installed, turned-on provider with a valid manifest lists the host of
  the address the download was created with,

then the **first** such provider, in folder order, is run for that address.
If none matches, nothing happens and the download proceeds as usual.

## The process contract

What VoltGet does (`run_resolver`):

| Aspect | What happens |
|---|---|
| Program | The `.exe` from the manifest, started directly (an argument list, not a command line through a shell). |
| Arguments | Two: `--voltget-provider` and `1`. |
| Working folder | The provider's own folder. |
| Environment | Cleared, then only `SystemRoot`, `SystemDrive` and `windir` are copied in (when VoltGet has them). No `PATH`, no `USERPROFILE`, no `TEMP`. |
| Window | `CREATE_NO_WINDOW`. |
| Standard input | One JSON line, then closed: `{"api_version":1,"op":"resolve","url":"<address>"}`. The address is the one the download was created with; a user name and password in it were already moved out when the download was created. |
| Standard output | Read to its end, at most 64 KiB (`MAX_ANSWER`). More is a failure. |
| Standard error | Discarded. |
| Time | Everything (writing the request, reading the output to its end) must finish within `timeout_secs`. |
| Containment | Just after it starts, the process is put in a Windows job object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` (`voltget_helpers::process::job::Job`), so processes it starts are in the job too. |
| End | When the run ends, whatever happened, the whole job is terminated, the process is killed, VoltGet waits up to 2 s for it to go, and the job handle is closed. |

What the program must do: read the line, print **one JSON line** on standard
output, and exit (or at least close standard output) before the timeout. A
program that prints its answer and stays running times out.

The answer is the first line of the output that is not blank:

```json
{"url":"https://cdn.example.com/abc/file.zip","file_name":"file.zip"}
{"error":"this link has expired"}
```

| Field | Meaning |
|---|---|
| `url` | The address to download. Must parse, be `http` or `https`, have a host, and carry no user name or password. |
| `file_name` | Optional. Passed through the file-name sanitiser; used only when the user did not give a name. |
| `error` | The provider refuses; its first 200 characters become part of the failure message. Checked before `url`. |

The exit code is not looked at.

### Failure

Any of these fails that download, and only that one:

* the program cannot be started, or is no longer there;
* no answer within the timeout;
* more than 64 KiB of output; output that is not UTF-8; nothing printed;
* a first line that is not JSON of that shape;
* `error` set; no `url`; a `url` that is not an `http` or `https` address
  with a host, or that carries a login.

The download fails with `ErrorCode::ProviderFailed` (`provider_failed`),
kind `Rejected`, message "the provider could not resolve this address: ...".
It is not retried automatically (a `Rejected` error is not retryable). The
advice for it is situation `provider_unavailable`, action `retry`. The UI
says "The installed provider for this site could not find the file." The
provider's health becomes `failing` with the reason.

### Fetching the answer

* The engine downloads the answered address; the download's record, queue,
  destination and limits are the usual ones.
* The resume key is `provider:<id>:<original address>`, so a resumed
  download is matched by the address the user gave, not by the answer.
* The request refuses local destinations (`LocalDestinations::Deny`:
  loopback, unspecified and link-local addresses, including the cloud
  metadata address; private LAN addresses stay allowed) and refuses a
  redirect from HTTPS to HTTP.
* The journal records `provider_used` with the provider's id.

## What a provider is given, and what it is not

VoltGet hands a resolver the address and nothing else: no cookie, login,
header, referer, debrid token or environment from VoltGet.

The address a resolver answers with is fetched with none of the download's
own cookie, login (its own or a saved site login), `Authorization` or
custom headers, even when it is on the **same** origin as the address the
user gave. The referer and a custom User-Agent are not credentials and are
still sent. Like a link on a web page, it may not reach an address on this
computer and may not be redirected from HTTPS to HTTP.

What this is not: a sandbox. The program runs as the same Windows user, with
the same rights, and can read that user's files and use the network like any
other program the user runs. The job object only makes sure it, and what it
starts, end with the run; it limits nothing else. Install only programs you
trust.

## Providers and the universal resolver

A provider is the exception. Every HTTP download already has the engine's
universal resolver (`voltget_core::source::universal`), which turns an
address into a link by behaviour alone, never by a site's name, in this
order:

| Stage | What it does |
|---|---|
| `browser` | What the browser saw succeed for this download, when the browser extension handed it over (`voltget_core::source::evidence::BrowserEvidence`): used while it is live (at most 10 minutes, less when the link says it expires sooner), only for a `GET`, only about this download (its address, its site, or a request its page made), probed through the network with the browser's cookie for that link's own origin, and taken only when it serves a file of the length the browser saw. Memory only: never in the job store, the resume state, a log or an answer. The engine stage exists and is tested; nothing passes evidence to it yet (the extension, the bridge and the session are still to carry it). |
| `redirect` | The download's own address followed again, its redirects followed safely. |
| `landing_page` | The page the address ended on, read for the file (links, a confirmation `GET` form, a meta or `Refresh`-header refresh, data attributes, media elements, the JSON a page carries for its scripts, an API's JSON reply). |
| `origin_page` | The page the browser came from (its `Referer`), read the same way. |
| fallback | A specialised resolver (`crates/voltget-app-api/src/resolvers/`), chosen by address in `resolvers::select`; today only a MediaFire direct link pasted without its page. |

Each link found is probed before it is taken, and every link is proven to
serve the same file (`verify_source`) before it writes over bytes already on
disk. A page that cannot be read safely is refused with a reason, never
guessed: `sign_in_required`, `human_check`, `post_only`, `script_required`,
`expired`, `low_confidence`, `no_link` and the rest of
`voltget_core::source::ResolveError`. The first five are what only the
browser can get through (`ResolveError::needs_browser`): VoltGet never signs
in, answers a human check, submits a form that posts, or runs a page's
script for anybody.

What a link is served as counts too. A link the server names as another kind
of file than the one expected (a `.pdf` where a `.zip` was asked for) is no
longer taken for a new download, and one served as a program (`Setup.exe`)
where no program was expected is never taken at all. A length an API or a
page's data declares beside a link, in whole bytes, makes the link certain
when the link serves exactly that length; a length in other units is
ignored. A page whose download link answers with a sign-in challenge, or
sends the browser to a sign-in page, is reported as `sign_in_required`
rather than `no_link`.

An installed URL resolver is a separate route. When one serves a download's
host, its answer is downloaded *instead of* the address, with pages not read
(`page_resolution` off) and with none of the user's credentials; the
universal resolver then only follows that answer again. A provider is never
handed browser evidence.

## UI

Options > Providers (`ProvidersPanel`, shown from the Advanced detail level):
a table with **On**, **Provider** (name and version), **Serves** (the hosts)
and **State** (the health, with its reason); a line on isolation; **Open the
providers folder**; **Refresh**.

## Limits

* URL resolvers only; one address in, one address out. No lists, no
  torrents, no streams, no account or login of their own.
* The first matching provider in folder order is the only one asked; there
  is no fallback to a second.
* The answer is trusted to name the same file: no check ties it to the
  original address beyond the resume key.
* A resolver is run on every session start, including every resume.
* Health `failing` does not survive a restart.

## Not done

* No signature or publisher check on a provider's program.
* No process isolation beyond the cleared environment and the job object
  (no restricted token, no AppContainer, no limit on memory, CPU, files or
  network).
* The job is created and the process assigned to it just after the process
  has started, not with the process suspended. In that short window a
  process it starts is outside the job and is not ended with it. A failure
  to create or assign the job is not reported, and then only the direct
  process is killed.
* No provider management through the local API or the command line.
* No built-in provider other than Real-Debrid.

## Tests

Unit (`providers.rs`): a manifest must name itself (id equals folder, lower
case, not `real_debrid`), its hosts (no wildcard), contract 1 and kind
`url_resolver`; a program never comes from outside its folder (`..`, an
absolute path, `sub\..`, a `.bat`, empty, missing are refused); hosts match
themselves and below, not a longer name (no test covers case or a
trailing dot). Integration
(`crates/voltget-app-api/tests/providers.rs`, with `voltget-test-resolver`
copied in as `resolver.exe`): the registry lists `real_debrid` as built in,
holding a secret, not connected; an installed provider is listed off; one
whose program is `..\resolver.exe` is broken and cannot be turned on, nor
can an unknown id; turning a sound one on makes it ready. A provider that
hangs, crashes, prints garbage, prints 200 KiB, refuses, answers with a
login or with a `file:` address fails its download with `provider_failed`
while an unrelated download completes; the hang is cut off at its 2 s
timeout; health becomes `failing`. An answer pointing at this computer's
loopback fails with `blocked_destination` and the origin receives nothing.
Given a cookie, a download resolved to another origin on the LAN completes
without the cookie reaching it, the provider's name `resolved/../name.bin`
becomes a plain name in the download folder, and the journal records
`provider_used`. `voltget-test-resolver` itself answers an error when its
environment still has `PATH` or `USERPROFILE`.
