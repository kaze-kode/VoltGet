# AI agents (MCP)

Implementation: `crates/voltget-cli/src/mcp.rs` (the protocol),
`mcp_tools.rs` (the tools), `crates/voltget-app-api/src/automation.rs` (what
an agent may do: every decision is made there, in the running VoltGet),
`apps/slint-native/src/options/pages_automation.rs` (the settings page).

`voltget-cli mcp` is a Model Context Protocol server over standard input and
output. It holds no downloads, queues or settings of its own: each tool is a
call to the VoltGet that is running, so everything appears in the ordinary
list and follows its queues, speed limits and network choices. There is no
network port, no cloud service, no AI model in VoltGet and no key to enter.

## Turning it on

1. **Options > MCP & CLI > Allow AI agents to use VoltGet.** It is off until
   you do.
2. Connect your app. The page has each of these with your own path in it and
   a Copy button:

| App | How |
|---|---|
| Claude Code | `claude mcp add voltget -- "<folder>\voltget-cli.exe" mcp` |
| Codex | `codex mcp add voltget -- "<folder>\voltget-cli.exe" mcp` |
| Cursor and others | `{"mcpServers": {"voltget": {"command": "<folder>\\voltget-cli.exe", "args": ["mcp"]}}}` in its `mcp.json` |
| VS Code | the same under `servers` in place of `mcpServers` |

VoltGet has to be running. If it is not, or agents are off, a tool says so.

## What an agent may do

| Permission | Default | Allows |
|---|---|---|
| Add downloads and videos | on | `add_downloads`, `add_magnet`, `get_video_formats`, `download_video` |
| (always) | | see, wait for, pause and resume downloads that agents added; take completed ones off the list; the kinds of network adapter |
| See my other downloads and statistics | off | the same for reading every download, and `get_statistics` |
| Control those downloads, and start and stop queues | off | pause, resume and take off the list; `list_queues`, `start_queue`, `stop_queue` |
| Set a download's speed limit | off | `set_download_limit` |
| Folders agents may save to | the download folder | other folders you add |

"Agents" are one group: one agent sees what another added.

An agent can never, through VoltGet:

* delete a file. `remove_from_list` takes completed downloads off the list
  and leaves their files; it refuses an unfinished one, because what has
  arrived would be lost;
* read a password, cookie, token or signed address: answers carry a site's
  name, not the address;
* see a download from a private window, whatever is allowed;
* change settings, rules, accounts or its own permissions, or run a program.

What it asks for is checked in VoltGet:

* **Addresses:** http, https and ftp, with no user name or password in them,
  and not this computer (by name, number or where a redirect or its DNS
  answer leads; checked again for every connection). Computers on your own
  network can be reached, as when you type an address.
* **Not encrypted:** an http or ftp download waits for you to confirm it in
  VoltGet. The tool says `waiting_for_user`. A magnet link keeps only its UDP
  trackers and peers that are not on this computer or in your own network. A
  tracker's name is replaced by the address found for it, so it cannot lead
  elsewhere later. HTTP and HTTPS trackers and web seeds are left out, because
  they can redirect VoltGet anywhere. The torrent is still found through the
  rest and the DHT; one that needs a private web tracker is added by hand. A Metalink list is refused: its
  files are added one by one, each within these bounds.
* **Folders:** a full path inside an allowed folder, after links and junctions
  are followed, checked when it is added and again when it starts. A network
  or device path is refused.
* **Amounts:** 50 downloads in a call, 60 new ones a minute, 20 requests a
  second, 2 videos read at once, 8 connections.

Turning agents off ends every connection at once and deletes their token.
The activity journal records which method was asked for and whether it was
done or refused, never an address, name or path.

**The limit of this:** VoltGet governs what goes through VoltGet. An agent
that can run commands as you can also read your files or use `voltget-cli`
itself. Give such an agent only what you would give a program you run.

## Tools

| Tool | Arguments |
|---|---|
| `add_downloads` | `downloads` (list of `url`, `file_name`, `checksum`), `folder`, `start` |
| `add_magnet` | `magnet`, `folder`, `start` |
| `get_video_formats` | `page_url`, `refresh` |
| `download_video` | `analysis_id`, `option_id`, `output` (`original`, `mp4`, `mkv`), `audio_language`, `subtitles`, `folder`, `file_name`, `start` |
| `list_downloads` | `states`, `text`, `limit` |
| `get_download` | `id`; the answer has the checksum result |
| `wait_for_download` | `id`, `timeout_seconds` (50; at most 600) |
| `pause_downloads`, `resume_downloads`, `remove_from_list` | `ids` |
| `list_queues` | |
| `start_queue`, `stop_queue` | `queue` |
| `set_download_limit` | `id`, `bytes_per_second` (at least 16384; `null`: none) |
| `get_statistics` | `days` |
| `get_network_status` | |

`download_video` saves exactly the choice named or fails; it never takes
another quality in its place. Names, titles and error texts come from web
sites and are cut and cleaned, but an agent should treat them as data.

A tool that fails answers with `isError: true` and the reason. A call that
is cancelled (`notifications/cancelled`) closes its connection, and VoltGet
stops reading the video if nobody else waits for it.

## Protocol versions

2026-07-28 (each request states its version; `server/discover`), and for
clients from before it, 2025-11-25 and 2025-06-18 (`initialize`). Only tools
are offered: no resources, prompts, sampling or tasks. A message is at most
1 MiB, one per line; 32 calls are worked on at once and more wait.

## Tests

`crates/voltget-app-api/tests/automation.rs` (every permission, address,
folder and bound, over the real pipe), `crates/voltget-cli/tests/mcp.rs` (the
real program, both protocol versions, every tool), and unit tests in the
files above.
