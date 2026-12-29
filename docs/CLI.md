# Command line (`voltget-cli`)

Implementation: `crates/voltget-cli/src/control.rs` (the commands that
control a running VoltGet, their exit codes and output), `crates/voltget-cli/src/main.rs`
(argument dispatch and the older engine-only modes), `crates/voltget-local-api`
(the client it uses; see [LOCAL-API.md](LOCAL-API.md)).

The installer puts it in VoltGet's install folder, next to `VoltGet.exe`, as
**`voltget-cli.exe`**. It is not added to `PATH`: run it by its full path,
or add the folder yourself. It is built from the `voltget-cli` crate, whose
binary is `voltget`; `apps/desktop/scripts/stage-sidecars.mjs` builds it and
stages it as a Tauri `externalBin` under the name `voltget-cli`. It is not
shipped as `voltget.exe` because Windows file names ignore case and
`VoltGet.exe` is the app. A build from source (`cargo build -p
voltget-cli`) produces `voltget.exe` in `target\debug` or
`target\release`; the examples below use `voltget-cli`.

It has two kinds of command:

* **Control commands** talk to the VoltGet that is already running, over its
  local API. Nothing is downloaded by the command line itself: it asks the
  Core, and the download is an ordinary VoltGet download (queue, rules,
  malware scan, Mark of the Web, list entry).
* **Engine commands** (`interfaces`, `probe`, `get`, `diag`, `bench`) are
  older diagnostics that run the download engine inside the command-line
  process, with no Core. See the last section.

## Control commands

```text
voltget-cli add <url> [--folder DIR] [--name NAME] [--no-start] [--queue Q]
                      [--category ID] [--tag T]... [--mirror URL]... [--sha256 HEX]
voltget-cli list [--state STATE]...
voltget-cli info <id>
voltget-cli wait <id> [--timeout SECONDS]
voltget-cli formats <page>
voltget-cli video <analysis> <format> [--output original|mp4|mkv]
                      [--folder DIR] [--name NAME] [--no-start]
voltget-cli network
voltget-cli mcp
voltget-cli pause <id>
voltget-cli resume <id>
voltget-cli retry <id>
voltget-cli cancel <id>
voltget-cli remove <id> [--delete-file]
voltget-cli queue [list]
voltget-cli queue start <name|id>
voltget-cli queue stop <name|id>
voltget-cli rule [list]
voltget-cli rule test <url> [--name NAME] [--mime TYPE] [--size BYTES]
voltget-cli provider [list]
voltget-cli stats [--days N]
voltget-cli journal [<id>] [--limit N]
voltget-cli advice <id>
voltget-cli version
```

Each command is one local API call:

| Command | API method | Parameters sent |
|---|---|---|
| `add <file.meta4>` | `add` | A Metalink file on this computer (`.meta4`, `.metalink`, at most 1 MiB): its text as `metalink`, with `start`, `folder`, `queue`, `category` and `tags` as for an address. A download for each file it names; its addresses are a document's and never reach this computer. `--name`, `--mirror`, `--sha256` and `--export` are refused (exit 2): the file's own names, mirrors and checksums are used. |
| `add <url>` | `add` | `url` (a `magnet:` link too); `start` (false with `--no-start`); `folder` from `--folder`; `file_name` from `--name`; `queue` from `--queue` (a number is sent as a queue id, anything else as a name); `category` from `--category`; `tags` from every `--tag`; `mirrors` from every `--mirror`; `checksum` `{"algorithm":"sha256","value":<hex>,"trust":"user"}` from `--sha256`; `exports` from every `--export <destination>` |
| `list` | `list` | `states` from every `--state` (none: every state) |
| `info <id>` | `info` | `id` |
| `wait <id>` | `info`, once a second | `id`. Ends when the download completes (exit 0), or fails, is cancelled or paused, waits for you, or `--timeout` is up (exit 5). |
| `formats <page>` | `media.formats` | `page` |
| `video <analysis> <format>` | `media.download` | `analysis_id` and `option_id` as `formats` printed them; `output` from `--output` (default: the original file), `folder`, `file_name`, `start`. That format or none: never another in its place. |
| `network` | `network` | none |
| `mcp` | | Serves AI agents over standard input and output until its input closes: [MCP.md](MCP.md). |
| `pause`, `resume`, `retry`, `cancel`, `advice` `<id>` | the method of the same name | `id` |
| `remove <id>` | `remove` | `id`, `delete_file` (true with `--delete-file`). Files are deleted only after **Options > MCP & CLI > Allow scripts to delete downloaded files** is turned on; until then this, and `export --delete-local`, is refused (exit 5). |
| `limit <id> <bytes-per-second\|off>` | `limit` | `id`, `bps` (`off`, `none` or `0` send `null`) |
| `cloud` or `cloud list` | `cloud.destinations` | none |
| `cloud providers` | `cloud.providers` | none |
| `export <id> <destination>` | `export` | `id`, `destination`, `delete_local` (true with `--delete-local`) |
| `export cancel\|retry <id> <export>` | `export.cancel` / `export.retry` | `id`, `export` |
| `queue` or `queue list` | `queues` | none |
| `queue start\|stop <q>` | `queue.start` / `queue.stop` | `queue`: a number as an id, anything else as a name |
| `rule` or `rule list` | `rules` | none |
| `rule test <url>` | `rules.test` | `url`; `file_name` from `--name`; `mime` from `--mime`; `size` from `--size` (a number of bytes) |
| `provider` (any second word) | `providers` | none |
| `stats` | `stats` | `days` from `--days` (default 30) |
| `journal [<id>]` | `journal` | `limit` from `--limit` (default 50); `id` when given |
| `version` | `version` | none |

States for `--state`: `queued`, `probing`, `downloading`, `paused`,
`verifying`, `completed`, `failed`, `cancelled`. `resume` and `retry` are the
same call (`start_download`). `list` asks for no `limit`, so it shows at most
the API's default of 1,000 downloads, newest first.

### Common flags

| Flag | Meaning |
|---|---|
| `--json` | Print the API's answer as pretty-printed JSON on standard output, exactly as VoltGet gave it. |
| `--data DIR` | VoltGet's data folder. The token is read from `DIR\state\local-api.token`. |

Without `--data`, the data folder is `VOLTGET_DATA` if set, else
`%APPDATA%\com.voltget.desktop` (where the installed app keeps its data).
A development build started with `VOLTGET_DEV_DATA` keeps its data there;
the command line does not read that variable, so pass the same folder with
`--data` or `VOLTGET_DATA`.

Flags may come anywhere **after** the command word (`voltget-cli list
--json`); the first argument must be the command. A flag that takes a value
takes the next argument. The only switches (flags with no value) are
`--no-start` (`add`), `--delete-file` (`remove`), `--delete-local`
(`export`) and `--json`. Any other argument starting with `--` that is not a
known flag is a usage error (exit 2): a misspelt `--delete-files` is refused
rather than removing the record and keeping the file. So is a flag that
belongs to another command (`remove 7 --delete-local`) and an argument the
command does not read (`pause 7 8`): one command acts on one download.

## Output

With `--json`, the answer as JSON. Without it, a short text form on standard
output:

| Command | Text output |
|---|---|
| `list` | One line per download: id, state, total size (B, KiB, MiB or GiB; `?` when unknown), file name. `(no downloads)` when there are none. |
| `info` | The file name and state, then `id`, `address`, `saved to`, `size` (downloaded of total), `tags` when any, `error` (message and code) when failed, `advice` (situation and action) when there is some, then one `export` line per export (seq, state, destination, bytes accepted of total). |
| `cloud list` | id, provider, label, account, and `[sign_in_again]` or `[storage_full]` when the destination needs attention. `(no destinations: add one in Options › Cloud)` when there are none. |
| `formats` | the title and state, the analysis, then one line per choice: its id, label, size and what it can be saved as. |
| `wait` | as `info` |
| `network` | name, kind, `up` or `down` for each adapter. |
| `add` | `added download <id>`; for a Metalink file, `added downloads <id>, <id>, …` |
| `export` | `export <seq> started` |
| `queue list` | id, name, `running` or `stopped`, number of downloads. |
| `rule list` | id, version, `on` or `off`, name. `(no rules)` when none. |
| `rule test` | `matched` or `no match` and the name, for every enabled rule in the order looked at; then `category`, `folder`, `queue`, `priority`, `tags` when set. |
| `provider list` | id, health state, name. |
| `stats` | the period, completed / failed / cancelled counts, bytes downloaded, success rate, the most frequent failure codes. |
| `journal` | sequence number, kind, download id, detail. |
| `advice` | situation and action (`nothing to do` when there is none). |
| `version` | `VoltGet <version> (local API 1)` |
| `pause`, `resume`, `retry`, `cancel`, `queue start`, `queue stop` | Nothing. The exit code says it worked. |
| `remove` | Nothing, or, with `--delete-file`, the files that stayed: how many were deleted and kept and in which folder, then each kept file with the reason (`replaced`, `not recorded`, `link`, `in use`, …). A file is deleted only while it is still the one the download made. |

The text form uses two non-ASCII characters: an arrow in `info` and
`advice`, and a multiplication sign in `stats`. Scripts should use `--json`.

Errors go to standard error as `error: <message>`, with or without `--json`.

## Exit codes

Defined in `control.rs` (`EXIT_*`, `code_of`):

| Code | Meaning | From |
|---|---|---|
| 0 | Done. | An answer with no error. |
| 2 | The command line was wrong. | An unknown command, an unknown `--` flag, a missing or non-numeric id, a flag with no value, a non-numeric `--size`, `--days` or `--limit`, `queue`/`rule` with an unknown second word. Except for an unknown flag and a flag with no value, the usage text follows the message. |
| 3 | VoltGet is not running, or its local API is off. | No token file in the data folder, or no pipe after 2 s of retrying. |
| 4 | No such download or queue. | `not_found` |
| 5 | Refused. | `invalid`, `unknown_method`, `bad_request` (bad parameters, a state that does not allow the action, an address the Core will not take). |
| 6 | The token was refused. | `unauthorized` |
| 7 | Anything else. | `busy`, `internal`, a pipe owned by another account, a connection closed with no answer (for example the 17th connection, or one idle for 60 s), an answer longer than 64 MiB or not valid JSON. |

`--version` (or `-V`) prints this program's own version (`voltget-cli 1.0.0`)
and exits 0, without a running VoltGet; `version` asks the running app for
its own and its local API's.

No arguments, `help`, `-h` and `--help` print the usage to standard error
and exit 2. The usage text names the program as it was run: `voltget-cli`
as installed, `voltget` as built from source.

## Examples

```text
> voltget-cli add https://example.com/file.iso --tag work --queue Night
added download 42

> voltget-cli list --state failed --state paused
    42  failed          1.2 GiB  file.iso

> voltget-cli info 42 --json
{ "summary": { "id": 42, "state": "failed", ... }, ... }

> voltget-cli queue stop Night
> voltget-cli remove 42 --delete-file
> voltget-cli stats --days 7 --json
```

In a script (PowerShell):

```powershell
# The installer puts VoltGet in Program Files (per machine)
& "$env:ProgramFiles\VoltGet\voltget-cli.exe" add $url --no-start --json | ConvertFrom-Json
if ($LASTEXITCODE -eq 3) { "VoltGet is not running" }
```

## Engine commands

These predate the local API. They run `voltget_core`'s download session in
the command-line process: no Core, no queue, no rules, no record in
VoltGet's list, no malware scan and no Mark of the Web on the file.

| Command | What it does |
|---|---|
| `voltget-cli interfaces [--json]` | Lists adapters and why each is or is not usable. |
| `voltget-cli probe <url>` | Asks each eligible adapter whether the origin serves byte ranges. |
| `voltget-cli get <url> -o <file> [opts]` | Downloads over the chosen adapters, and says where the file was saved: beside `<file>`, as `name (1)`, when another file is there. |
| `voltget-cli diag <url> -o <file> [opts]` | As `get`; then says where the per-connection binding evidence is (the `VOLTGET_LOG=debug` log, one entry per connection as it is made) and how to cross-check it (`netstat -no`). It prints no table. |
| `voltget-cli bench <url> -o <file> [opts]` | Each adapter alone, then all together, and a table of the times. Needs at least two adapters. Refuses (exit 1) when `<file>`, or an unfinished download of it, is there already; between its runs it deletes only the file the run before made. |

Options for `get`, `diag`, `bench`: `-o`/`--out <path>` (required),
`-i`/`--interface <name>` (repeatable; default every adapter eligible by
default), `--sha256 <hex>`, `--json` (progress as one JSON object per line
on standard output; not for `bench`), `--cookie <value>`. An unknown option
is a usage error, and so is anything after the address of `probe`.

Exit codes: 0 done, 1 failed (no adapter, a bad address, the download
failed, no adapter reached the origin, a `bench` run failed), 2 usage. Logging goes to standard
error, filtered by `VOLTGET_LOG` (default `warn`).

## Limits

* `voltget-cli.exe` is not on `PATH`. The Options > MCP & CLI page says it
  is in VoltGet's own folder, next to `VoltGet.exe`, and its sample
  commands (`voltget-cli list --state failed`, ...) assume it is on `PATH`
  or run from that folder.
* Control commands need the running app with its local API on, and the
  right data folder.
* The command line exposes a subset of the API: no `search` query, no
  `limit` for `list`, no `checksum` other than SHA-256.
* A queue whose name is a number can only be reached by its id.

## Tests

Unit (`control.rs`): commands become the calls and parameters they name
(`add` with `--no-start`, tags, a queue name and `--sha256`; `queue stop 2`
as an id; `remove --delete-file`); a missing or non-numeric id and an
unknown command are refused; a misspelt switch (`--delete-files`) is
refused; API errors map to their exit codes; `--data` chooses the folder.
The installer's QA (`test-support/installer/qa.sh`) checks that
`voltget-cli.exe` is installed. Integration
(`crates/voltget-cli/tests/control.rs`, the
real binary against a Core serving the real pipe, skipped when another
VoltGet already serves this user): `add --tag --json` returns an id; `info`
until completed shows the tag; `list --state completed`; `stats --days 1
--json`; `queue list`; exit 4 for an unknown id, 2 for `pause seven`, 5 for
a `javascript:` address, 6 with a wrong token in the file, 3 after the Core
has shut down.
