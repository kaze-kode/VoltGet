# Local API

Implementation: `crates/voltget-local-api/src/lib.rs` (protocol, pipe name,
token, client), `crates/voltget-app-api/src/local_api.rs` (the server in the
Core and every method), `crates/voltget-browser/src/pipe.rs` (the pipe
itself, shared with the browser bridge), `apps/desktop/src-tauri/src/platform.rs`
(`local_api_status`, `set_local_api_enabled`).

The local API lets a program on this computer, running as the same Windows
user, call the running VoltGet: list, add, pause, resume, cancel and remove
downloads, start and stop queues, test rules, read the journal and the
statistics. The server calls the same Core methods the desktop app calls.
The `voltget-cli` command line ([CLI.md](CLI.md)) is its only client in
this repository.

## Transport

A named pipe, one per Windows user:

```text
\\.\pipe\voltget-api-v1-<user SID>
```

`voltget_local_api::pipe_name()` returns it; it is
`voltget_browser::pipe::pipe_name_for("api")`, the same function that names
the browser bridge's pipe (`voltget-browser-v1-<SID>`). There is no TCP port.
Named pipes exist on Windows only; on other systems `pipe_name` returns an
"unsupported" error.

## Who can connect

| Check | Where |
|---|---|
| The pipe's security descriptor has owner = the current user and a protected DACL with one entry: full access for the current user's SID. No other account, and no group, is in it. | `OwnerOnlyDescriptor::for_current_user` (SDDL `O:<sid>D:P(A;;GA;;;<sid>)`) |
| Remote (SMB) clients are refused. | `reject_remote_clients(true)` |
| The first instance is created with `FILE_FLAG_FIRST_PIPE_INSTANCE`: if the name already exists, VoltGet does not serve. | `PipeListener::bind` |
| The client checks that the pipe it opened is owned by its own user before it writes anything, so a pipe squatted by another account never receives the token. | `verify_server_owner` |
| Every request carries the token; a wrong one is answered once with `unauthorized` and the connection is closed. | `serve` |

What this does not stop: any program already running as the same user can
open the pipe and read the token file, exactly as the command line does.
The server does not check which program is at the other end.

## The token

* **File:** `local-api.token` in the Core's state folder. For the installed
  app that is `%APPDATA%\com.voltget.desktop\state\local-api.token`.
* **Made:** the first time the server starts, as 32 random bytes from the
  operating system's generator, written as 64 lowercase hex characters
  (through `local-api.tmp` and a rename). It is kept across restarts. A file
  that is not 64 hex characters is replaced with a new token.
* **Permissions:** the file gets no ACL of its own. It takes the
  permissions of the folder it is in, which for the installed app are those
  Windows gives a folder under `%APPDATA%`: the user, administrators and
  SYSTEM, and no other account.
* **Rotation:** none. There is no command to make a new token; deleting the
  file makes a new one at the next start of the server.
* **Read by the server** once, when it starts listening. A token file changed
  while it runs is not noticed until the API is turned off and on, or
  VoltGet restarts.
* **How a client finds it:** it reads `<state folder>\local-api.token`
  (`read_token`). The client has to know the state folder; the command line
  uses `--data`, then `VOLTGET_DATA`, then `%APPDATA%\com.voltget.desktop`,
  and adds `state`.
* **Compared** in constant time over the whole string; an empty token or
  one of another length never matches.

## Agents

AI agents have a door of their own on the same pipe ([MCP.md](MCP.md)):

* **Off by default.** While it is off there is no agent token.
* **A token of its own:** `local-api-agent.token`, made when agents are
  turned on and deleted when they are turned off; an old one never works
  again. The two tokens are never interchangeable, and `voltget-cli mcp`
  reads only this one.
* **A list of its own** of methods (`automation::METHODS`); everything else
  is `unknown_method`. Each is judged by the user's permissions at the time
  of the request.
* Turning agents off ends their open connections before the setting has
  returned; a request in hand is not answered.
* At most 8 of the 16 connections, 20 requests a second and 60 new
  downloads a minute for all agents together, and 2 videos read at once.

The command line can be turned off while agents stay on, and the reverse.

## Framing

* One JSON object per line, UTF-8, ending with `\n`. One answer per request,
  in the order the requests came.
* A request line is at most **1 MiB** (`MAX_MESSAGE`, 1,048,576 bytes,
  newline included). A longer line, or a last line with no newline, is
  answered with `bad_request` (id 0) and the connection is closed. A line
  that is not UTF-8 closes the connection with no answer.
* A line that is not a request (bad JSON, missing fields) is answered with
  `bad_request` and id 0, and the connection stays open.
* The server does **not** bound the size of an answer. The client in
  `voltget-local-api` reads an answer line of at most **64 MiB**
  (`MAX_ANSWER`), enough for `list` of 10,000 downloads, and fails with a
  protocol error past it. Requests stay at 1 MiB.

Request:

```json
{"v":1,"token":"<64 hex>","id":1,"method":"info","params":{"id":7}}
```

| Field | Type | Meaning |
|---|---|---|
| `v` | integer | Protocol version. Must be `1`. |
| `token` | string | The token from `local-api.token`. |
| `id` | integer (u64) | Chosen by the client; echoed in the answer. |
| `method` | string | See the method table. |
| `params` | any JSON | Optional; `null` when absent. |

Answer, one of:

```json
{"id":1,"result":{ ... }}
{"id":1,"error":{"code":"not_found","message":"no download with id 7"}}
```

A method with nothing to return answers `"result":null`.

## Bounds

| Bound | Value | What happens past it |
|---|---|---|
| Connections at once | 16 | A 17th is accepted and closed at once, with no answer. |
| Requests per connection | 100 per second (a window that restarts one second after it began) | `busy`; the connection stays open. |
| Request line | 1 MiB | `bad_request`, connection closed. |
| Idle time | 60 s (`IDLE`) waiting for the next request line to end | The connection is closed, with no answer, so idle connections cannot hold every slot. |
| Answer line (client side) | 64 MiB (`MAX_ANSWER`) | The client stops reading and reports a protocol error. |

## Errors

`error.code` is one of:

| Code | Meaning | Raised when |
|---|---|---|
| `unauthorized` | No token, or the wrong one. | Token mismatch; the connection is closed after the answer. |
| `bad_request` | Not a request. | Bad JSON, a line too long, `v` other than 1. |
| `unknown_method` | No such method. | The `method` string is not in the table. |
| `not_found` | No such download or queue. | `info` on an unknown id; any Core call that fails with `UnknownDownload`; a queue id or name that matches nothing. |
| `invalid` | Understood and refused. | A parameter of the wrong type, or the Core refused it (`InvalidRequest`, `InvalidTransition`, `AwaitingConfirmation`). |
| `busy` | Too many requests. | More than 100 in the current second on this connection. |
| `internal` | Anything else. | Every other Core error. |

`message` is the Core's own sentence for the error, in English.

## Methods

Built from the `dispatch` match in `local_api.rs`. A download id is the
number the Core gave it (`DownloadId`). A queue is its numeric id or its
name (compared ignoring ASCII case, trimmed).

| Method | Parameters | Result |
|---|---|---|
| `version` | none | `{"version": "<VoltGet version>", "protocol": 1}` |
| `list`, `search` (the same) | `query` (optional `SearchQuery`: `text`, `domain`, `states`, `kinds`, `category`, `tags`, `created_from`, `created_to`, `min_bytes`, `max_bytes`); `states` (optional list of states; when not empty it replaces `query.states`); `limit` (optional, default 1000, clamped to 1..10,000) | Array of `DownloadSummary`, newest first, each `url` without user name and password |
| `info` | `id` | `DownloadDetails`: the summary (as above), `final_url` cut to `scheme://host/...` (`redact::urls`), every mirror's `url` without user information |
| `add` | `url` (required; http, https, ftp or a `magnet:` link); `folder` (a full path; absent or empty: the folder the Core would choose); `file_name`; `start` (default `true`); `category` (an existing category id); `tags` (list); `mirrors` (list of addresses); `checksum` (`{"algorithm": "sha256"\|"sha512"\|"md5", "value": "<hex>", "trust": "user"\|"same_source"}`); `queue` (id or name); `exports` (list of `{"destination": <id>, "delete_local": false}`, started once it completes). Or, in place of `url`: `metalink`, the text of a Metalink document (at most 1 MiB), with `folder`, `start`, `category`, `tags` and `queue`: a download for each file it names, its addresses treated as a document's (never this computer), its SHA-2 digest vouching for its mirrors | `{"id": <new id>}`; with `metalink`, `{"ids": [<id>, …]}` |
| `limit` | `id`; `bps` (bytes per second; `null` removes the cap) | `null` |
| `pause` | `id` | `null` |
| `resume`, `retry` (the same) | `id` | `null` (`start_download`) |
| `cancel` | `id` | `null` |
| `remove` | `id`; `delete_file` (default `false`; refused as `invalid` until the user allows scripts to delete files, as are `export`, and `add` with `exports`, with `delete_local`) | `null`. With `delete_file: true` the files the download made are deleted too, each only while it is still the one it made; when some stay, `{ "files_kept": { "deleted", "kept": [{ "path", "reason" }], "kept_total", "folder", … } }`. |
| `advice` | `id` | `Advice`: `situation`, `automatic`, `action`, `at_unix_ms` |
| `journal` | `id` (optional: one download); `limit` (optional; the journal's default 200, at most 5,000) | Array of `JournalEvent`, newest first: `seq`, `at_ms`, `download`, `kind`, `code`, `detail` |
| `queues` | none | Array of `{"id", "name", "running", "max_active", "downloads", "limit_bps"}` |
| `queue.start` | `queue` | `null` |
| `queue.stop` | `queue` | `null` |
| `rules` | none | Array of `Rule` |
| `rules.test` | `url` (required); `file_name`; `mime`; `size` | `RuleOutcome`: what the rules would set (`category`, `folder`, `queue`, `priority`, `speed_limit`, `single_connection`, `avoid_metered`, `tags`, `dont_start`), `set_by`, `trace`, `conflicts`. Nothing is created. |
| `providers` | none | Array of `ProviderDescriptor` ([PROVIDERS.md](PROVIDERS.md)) |
| `cloud.destinations` | none | Array of `CloudDestination`: `id`, `label`, `target` (provider and place), `conflict`, `account`, `attention`. Never a token, key or upload address. |
| `cloud.providers` | none | Array of `{"provider", "sign_in", "note"}`: how each provider is connected in this build (`device`, `paste_code`, `keys`, `bot_token`, `unavailable`) |
| `export` | `id`; `destination`; `delete_local` (default `false`) | `{"export": <seq>}`. The download must be completed. ([CLOUD-EXPORT.md](CLOUD-EXPORT.md)) |
| `export.cancel` | `id`; `export` (the seq) | `null` |
| `export.retry` | `id`; `export` | `null`. Goes on from the provider session when there is one. |
| `media.formats` | `page`; `fresh` (default `false`) | `MediaAnalysis`: what the page's video can be saved as. `analysis_id` is good for 15 minutes. It ends when its connection closes. |
| `media.download` | `analysis_id`; `option_id`; `output` (`original`, `mp4`, `mkv`; default `original`); `audio_language`; `subtitles`; `folder`; `file_name`; `start` | `{"id": <new id>}`. Exactly that choice, or refused. |
| `network` | none | The snapshot's `interfaces` (array of `InterfaceStatus`) |
| `stats` | `days` (optional, default 30; the Core clamps to 1..3,650) | `analytics::Summary`: `from`, `to`, `per_day`, `completed`, `failed`, `cancelled`, `bytes`, `success_rate`, `top_failures`, `largest`, `most_retried`, `longest_waiting` and the rest |

`add` goes through `create_download`, the same path the Add dialog uses: a
user name and password written into the address are moved to the sealed
login store before anything is stored, and the Core's own checks (among
them: a folder that is not a full path, a queue or category that does not
exist, a checksum that is not a digest of its algorithm) refuse what they
refuse, as `invalid`. A queue given by a name or id that matches nothing is
`not_found`, before the Core is asked.

## What an answer holds

* No password, cookie, header value or debrid token: none of these are in
  `DownloadSummary` or `DownloadDetails`.
* `url` is the address the download was created with, without user
  information, and with the value of every signing or expiry parameter
  (`signature`, `token`, `Expires`, `X-Amz-*`, ...; `redact::signed_query`)
  replaced by `REDACTED`. The path and the other parameters are kept, so it
  still says which file it is. Mirror addresses in `info` are treated the
  same way. (Until MASTER PROMPT 2 a signed link given to `add` came back in
  full.)
* `final_url` (after redirects, often a signed CDN link) is cut to its host.
* `destination` is the full local path.
* Journal `detail` is already redacted when it is written (`journal::clean`,
  `redact::urls`).

## Versioning

* The protocol version is `1` (`PROTOCOL_VERSION`), in every request's `v`
  and in the pipe's name (`-v1-`). A request with another `v` is refused
  with `bad_request` ("this VoltGet speaks protocol 1").
* The token is checked before the version, so a wrong version with a wrong
  token is answered `unauthorized`.
* Methods may be added without a new version; a client learns that one is
  missing from `unknown_method`. Results are serialized Core types, and new
  fields appear in them as the Core adds them.

## Turning it off

* **Options > MCP & CLI** ("Allow the command line and scripts to control
  VoltGet"). It also shows whether the API is listening now and, at the
  Expert detail level, the pipe's name.
* The command behind it is `set_local_api_enabled(enabled)`: it sets
  `GlobalSettings.local_api_disabled`, saves the settings, and starts or
  stops the listener at once.
* `local_api_disabled` is `false` by default: the API is on. It is written
  to the settings only when `true`.
* An embedder of the Core serves the API only if it sets
  `CoreConfig.local_api = true`. The desktop app does; `CoreConfig::new`
  defaults it to `false`, so tests and other embedders do not serve unless
  they ask.
* Turning it off stops the listener: the pipe name goes away, new
  connections fail, and every connection already open is ended too (each
  runs in a `JoinSet` owned by the listener task, which the stop aborts).
* Shutdown stops the listener too.

## Two VoltGets

The pipe name has no data folder in it, only the user's SID. The first Core
to bind it serves; any other Core started by the same user fails
`PipeListener::bind`, logs "the local API is served by another VoltGet, or
its name is taken; not serving", and does not retry. Its Options page shows
"Not listening". The desktop app itself runs once per user
(`tauri_plugin_single_instance`); a second VoltGet is, in practice, a test,
a development build or another embedder.

A client that reads its token from one data folder while another Core holds
the pipe is refused with `unauthorized` (the command line exits 6).

## Limits

* Windows only.
* No events or subscriptions: a client polls (`info`, `list`, `journal`).
* No methods for settings, rules editing, categories, schedules, quotas,
  watches, providers on/off, the Security Center, or turning the API itself
  on or off.
* An answer is not bounded by the server; the client in
  `voltget-local-api` gives up on an answer longer than 64 MiB with a
  protocol error. Another client has to set its own bound.
* The token file has no ACL of its own (see The token).
* A client must know the data folder to find the token.

## Not done

* No other client library than the Rust one in `voltget-local-api`.
* No identity beyond the two scopes (scripts, agents): the command line's
  token allows every method.
* No token rotation command.

## Tests

Unit (`voltget-local-api`): tokens compare whole (a prefix, a different
length and two empty tokens do not match); the token is made once, kept,
and a damaged one replaced; the pipe name starts with
`\\.\pipe\voltget-api-v1-S-1-`. Unit (`voltget-browser/src/pipe.rs`): frames
cross the user pipe; a second listener cannot take an existing name; a
missing pipe times out cleanly. Integration
(`crates/voltget-app-api/tests/local_api.rs`, one test over the real pipe,
skipped when another VoltGet already serves this user): `version`, `add`
with a tag, `info` until completed, `list` by state, `queues`, `queue.stop`
and `queue.start` by name, `rules.test`, `providers` lists `real_debrid`,
`stats`, `journal`; `not_found`, `unknown_method` and `invalid` codes; a
wrong token is answered once and the connection closed; a line over 1 MiB
ends the connection; turned off, a connection that was already open stops
working and a new client gets "not running"; turned on again, it serves.
