# Magnet links and .torrent files from Windows

VoltGet can be the app Windows uses for `magnet:` links (from a browser or
any other app) and `.torrent` files (from File Explorer). This is an entry
point only: what arrives goes through the same Torrent window, the same
validation and the same user confirmation as a torrent added by hand.
Nothing starts without the user pressing Download.

```
Windows shell (browser click, Explorer double-click, Open with)
        │   "C:\…\VoltGet.exe" --magnet "%1"   /   --torrent-file "%1"
        ▼
launch::launched_from_args   exact form, strict validation, or refused
        ▼
single-instance handoff      a second launch goes to the running VoltGet
        ▼
launch::Intents              bounded, expiring, in-memory queue
        ▼
Torrent window               takes one at a time; Add or Cancel; next
        ▼
torrent::read / create_torrent_download → the Core, as for any torrent
```

## 1. What is registered, and what is not

| | Registered | Why |
|---|---|---|
| `magnet:` | yes, `VoltGet.Magnet` | VoltGet downloads magnet links (Torrent phase). |
| `.torrent` | yes, `VoltGet.Torrent` | VoltGet reads and downloads torrent files. |
| `voltget://` | **no** | There is no current use for it: the browser extension talks to VoltGet over native messaging. A scheme is not added for "maybe later". |
| `http`/`https` | **never** | VoltGet is not a browser. |

## 2. The Windows mechanism

Per user, under `HKEY_CURRENT_USER` only. No administrator rights, nothing
under HKLM, no service. All of it is VoltGet's own:

```text
HKCU\Software\Classes\VoltGet.Magnet
    (default)          VoltGet magnet link
    URL Protocol       ""
    DefaultIcon        "C:\…\VoltGet.exe",0
    shell\open\command "C:\…\VoltGet.exe" --magnet "%1"
HKCU\Software\Classes\VoltGet.Torrent
    (default)          VoltGet torrent file
    DefaultIcon        "C:\…\VoltGet.exe",0
    shell\open\command "C:\…\VoltGet.exe" --torrent-file "%1"
HKCU\Software\Classes\.torrent\OpenWithProgids
    VoltGet.Torrent    ""                  (one value, beside the others)
HKCU\Software\VoltGet\Capabilities
    ApplicationName, ApplicationDescription
    URLAssociations\magnet     = VoltGet.Magnet
    FileAssociations\.torrent  = VoltGet.Torrent
HKCU\Software\RegisteredApplications
    VoltGet            Software\VoltGet\Capabilities
```

That makes VoltGet appear in **Open with** for `.torrent` files and in
**Settings → Apps → Default apps** for both.

**Never written:** the shared `Software\Classes\magnet` and
`Software\Classes\.torrent` keys (on most machines another app owns them;
on the QA machine an FDM-style `magnet` key and FDM's `.torrent` default
were there and were left exactly as they were), and Windows' `UserChoice`.

All paths, ProgIDs and value names are constants in
`apps/desktop/src-tauri/src/protocol.rs`; registration, status, repair,
uninstall and the tests all read them from there. Whole keys can only be
removed if VoltGet owns them (`hkcu::owned`): its ProgIDs, its key under
`Software`, and its test scratch keys.

## 3. Windows decides the default

Since Windows 8 the user's default for a scheme or extension lives in a
hash-protected `UserChoice` key that no app may set. VoltGet does not try,
and the Options page does not pretend to: there is no "make VoltGet the
default" switch.

Options → General → **Windows integration** shows, for each of magnet
links and `.torrent` files, what Windows would actually do, asked of
Windows itself (`AssocQueryString`, which honours the user's choice):

| State | Shown |
|---|---|
| nothing registered | Not registered — **Register** |
| registered, Windows resolves to VoltGet | VoltGet opens these — **Unregister** |
| registered, Windows resolves elsewhere or asks | Registered. Windows still opens these with another app, or asks which one to use. — **Unregister** |
| VoltGet's keys point at another copy, or are incomplete | Registered for another copy of VoltGet — **Repair**, **Unregister** |

**Open Windows default apps** opens `ms-settings:defaultapps?registeredAppUser=VoltGet`
(a constant) for the user to choose. Registered and default are never
confused: a default that still names VoltGet's ProgID after VoltGet
unregistered is reported as not VoltGet (Windows asks the user again).

On a machine where no other app has a working magnet handler and the user
never chose one, Windows resolves magnet links to VoltGet as soon as it is
registered; the page says so, because Windows says so. This was the case on
the QA machine, and a plain `Start-Process magnet:…` (no class, the way a
browser hands a link to Windows) opened VoltGet.

## 4. Who may register

The same rule as starting with Windows (`autostart::registrable`): a
development build, or a copy under a Cargo `target` folder or the temp
folder, refuses — the command would outlive that build. The Options rows
then say *Available in the installed copy of VoltGet.* and Register/Repair
are disabled; Unregister always works. `VOLTGET_DEV_SHELL_REGISTER=1`
allows a development build for QA, which removes its registration after.

**Repair** rewrites VoltGet's own keys for this executable. At every
launch, an existing registration for another copy (moved, updated into a
new folder) is repaired automatically if this copy may register. A
registration is never *created* except by the user.

## 5. Launch parsing and security

The commands are fixed text around one quoted executable path and Windows'
own `"%1"`. An executable path containing `"` cannot be registered (and
cannot exist on Windows). The incoming value is **data**: it is never passed
to `cmd.exe`, PowerShell or any shell, and never interpolated into a
command.

`launch::launched_from_args` accepts Windows' forms **exactly**:
`VoltGet.exe --magnet <value>` or `VoltGet.exe --torrent-file <value>` —
three arguments, the flag second. Anything else with one of those flags is
refused whole:

* extra or missing arguments (a value with a `"` that broke out of its
  quotes arrives as several arguments; the single-instance handoff also
  splits a second launch's arguments on `|`, which a raw `|` in a link would
  trigger);
* a magnet value that is not accepted by the same parser the Core uses
  (`MagnetLink::parse`: a v1 info hash, 40 hex or 32 base32), is longer than
  8 KiB, or contains whitespace, control characters, `"`, `<` or `>`;
* a `.torrent` value that is not an absolute path to an existing **regular
  file** with a `.torrent` extension of at most 32 MiB, or is a device or
  raw path (`\\.\`, `\\?\`, `//./`, `//?/`), or contains control characters.
  A network (UNC) path is accepted, as Explorer can open a `.torrent` from a
  share; checking it contacts that share, as opening it from Explorer did.

A refused launch logs the reason only (never the value) and opens nothing.
Arguments are read with `args_os`, so a file name that is not valid Unicode
is refused rather than stopping VoltGet (security-audit finding).
The older positional forms (a magnet link or `.torrent` path anywhere on the
command line) use the same two validators.

The `.torrent` file is then read by the Torrent window through the existing
path, now bounded: one open handle, which must be a regular file, read with
a hard cap at 32 MiB however the file changes meanwhile; the bytes that were
checked are the bytes the download is created from. The Core's torrent
parser and its path-safety rules (nothing written outside the job folder)
apply as for any torrent.

Tested hostile values include `calc.exe`, a path to `calc.exe`, web and
`file:` URLs, `…" --startup "`, `…" & calc.exe & "`, a BitTorrent v2-only
link, a non-hex hash, CR/LF, `<script>`, an over-long link, and executable
and file paths with spaces, `( )`, `&`, `'`, accented letters and Arabic.
One test substitutes each hostile value into the registered command exactly
as Windows does and splits the result with Windows' own
`CommandLineToArgvW` before routing it.

## 6. Single instance, foreground, and the startup race

A second VoltGet launched by Windows hands its arguments to the running one
(`tauri-plugin-single-instance`) and exits: one process, one tray icon, one
clipboard listener, one notification path. The running VoltGet shows its
main window (restoring it from the tray) and the Torrent window opens in
front with the link or file filled in. Nothing starts until the user
confirms.

Torrents are **queued**, not pushed at the window (`launch::Intents`):

* **in memory only**, at most 16, each dropped after 10 minutes;
* the same torrent twice in a row (a double click) is kept once;
* the Torrent window **takes** the next one when it opens, and the next
  again after Add or Cancel; one arriving while another is on screen waits
  and is counted ("Waiting after this one: N"); none replaces another;
* **startup race:** the plugin can deliver a second launch while the first
  is still inside setup (WebView2's creation pumps messages). Until setup
  ends, torrents are only queued; `launch::ready` at the end of setup opens
  the window for them. The first launch's own `--magnet` goes the same way.
* if the Torrent window closes while torrents still wait (they arrived as
  it closed, or the user closed it with ×, which is Cancel for the one on
  screen), it comes back for them once the old one has gone.

**Known limit (plugin):** the plugin creates its mutex and its message
window microseconds apart; a second launch landing exactly between them
would start a second instance. Not reproducible in practice; fixing it
means replacing the plugin.

## 7. Uninstall

`src-tauri/installer/hooks.nsh` removes exactly what registration writes:
the two ProgID keys, VoltGet's `OpenWithProgids` value, the Capabilities
key and the `RegisteredApplications` value — never the shared `magnet` or
`.torrent` keys, never `UserChoice`. If the user's default still names
VoltGet, Windows finds the ProgID gone and asks again. A Rust test checks
that the hook names every key and value `protocol::values` writes, and none
of the shared keys. An uninstall has not been run as part of this phase.

Explorer itself may create an empty `…\Explorer\FileExts\.torrent\OpenWithList`
key when associations change; it is Windows' own record and holds nothing of
VoltGet's.

## 8. What was tested, and how

**Automated.**
Rust, shell (`protocol.rs` 11, `hkcu.rs` 1, `launch.rs` 12, of which 7 new,
`tests/launch_intents.rs` 5):
* the command quoting for install folders with spaces, `( )`, `&`, `'`,
  accents and Arabic, and reading back only a command VoltGet could have
  written;
* registration writes only VoltGet's keys and values, every other value
  unchanged; on twice is on once; off restores the machine exactly; one
  association off keeps the other and the shared capabilities;
* a copy that may not register writes nothing;
* registered is not default;
* stale/partial detection and repair, which never creates a registration;
* the uninstaller covers exactly what is written;
* a real registry round trip under a scratch key with neighbouring values;
* only VoltGet-owned keys can be removed whole;
* hostile values through Windows' own command-line parser;
* exact flag forms;
* the single-instance `|` split;
* `.torrent` paths (missing, folder, oversized, relative, device, Unicode
  and Arabic);
* queue order, bound, de-duplication and expiry;
* a launch before setup finishes;
* several launches sharing one window in order;
* a refused launch opening nothing;
* a torrent arriving while the window closes;
* the Options commands wired.

Frontend (`windowsIntegration.test.tsx`, 15): the Options rows for every
state, Register/Unregister/Repair/Open defaults, a copy that may not register,
`.torrent` isolated left to right in Arabic, strings and placeholders in all
25 locales, the shell wiring; the Torrent window taking queued torrents in
order, Cancel adding nothing, one arriving mid-screen not replacing it, a
closing window not taking one, and two arriving before the first answer.

**Manually, on the real desktop** (debug build with
`VOLTGET_DEV_SHELL_REGISTER=1`, 32 checks, all passed):
* registration from Options, and the registry read back;
* magnet links and `.torrent` files opened through the Windows shell;
* the running instance reused;
* Cancel adding nothing;
* an Arabic path with spaces, `( )`, `&` and `'`;
* from the tray, with the window in front;
* four at once, in order;
* hostile values;
* not running (a magnet link starts VoltGet);
* a torrent handed over during startup;
* Arabic RTL with the dark theme;
* unregistering from Options;
* every other app's handler value compared before and after (unchanged).

Most invocations used `ShellExecuteEx` with VoltGet's ProgID as the class: the
Windows shell resolved the verb, substituted `%1` and launched the command.
Because Windows resolved magnet links to VoltGet on this machine, one link was
also opened with no class at all (U1), the way a browser does.

**Two bugs found live, fixed, with regression tests** (`7aa5434`):
1. Several arriving at once: the Torrent window could take the next torrent
   before it had drawn the first, replacing it.
2. Closing the Torrent window cleared the queue, losing a torrent that
   arrived as it closed.

**Simulated / not exercised:** a real browser clicking a magnet link on a
web page (the shell path it uses was exercised directly); a physical
double-click in Explorer (the same `open` verb through the shell was used).
The user's own choice of VoltGet in Default apps was not made. That is the
user's setting, and the QA does not change it.

**Packaging-dependent:** the installed copy is the one that registers in
practice; an uninstall run removing the values.

**Deferred:** a `voltget://` scheme, until there is a use for it.
