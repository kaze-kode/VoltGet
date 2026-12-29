# Export and import

Implementation: `crates/voltget-app-api/src/portable.rs` (the document,
`strip_userinfo`, `read_export`, `plan_import`,
`folder_from_elsewhere_ok`), `export`, `plan_import` and `import` in
`vault.rs`; in the shell, `export_downloads`, `pick_import`, `import_picked`
and `Picked` in `apps/desktop/src-tauri/src/platform.rs`; the **Export and
import** section of `DataPanel` in
`apps/desktop/src/renderer/src/windows/PlatformPanels.tsx`.

An export is for taking downloads and their set-up to another VoltGet,
or for reading: a versioned JSON document with no password, cookie or
sealed secret in it. It is not a
backup: it does not bring back settings, history or credentials
(`BACKUP.md`).

## What an export holds

```json
{
  "format": "voltget-export",
  "version": 1,
  "created_unix": 1758792000,
  "app_version": "0.1.0",
  "downloads": [
    { "id": 12, "url": "https://example.com/files/report.pdf", "file_name": "report.pdf",
      "folder": "C:\\Users\\me\\Downloads", "state": "completed", "size": 48213,
      "created_unix": 1758700000, "completed_unix": 1758700042, "category": "documents",
      "tags": ["work"], "sha256": "9f2c...", "mirrors": ["https://mirror.example.net/report.pdf"],
      "had_credentials": true }
  ],
  "categories": { ... }, "queues": { ... }, "schedule": { ... }, "rules": { ... }, "organization": { ... }
}
```

| Part | Contents |
|---|---|
| `downloads` | Every listed download: id, address, file name and folder, state, size, when added and finished, category, tags, SHA-256 when known, the other sources' addresses |
| `categories` | The category list with its extensions and folders |
| `queues` | The queues: names, how many run at once, speed limits, whether running, which downloads are in each |
| `schedule` | The schedule's rules |
| `rules` | Every rule, as stored |
| `organization` | The tag list (colours) and the saved filters |

**Never in an export:** a password, cookie, token or header value, or any
sealed secret. Addresses (the download's and every mirror's) have their
user name and password removed (`strip_userinfo`). A download that had a
cookie, a login, an authorization or custom headers says
`had_credentials: true` and no more. The settings, the proxy, debrid, site
logins, quotas, watches, history, retries, the journal and the analytics
are not exported.

Not removed: a token in an address's **query** (a signed download link
stays signed in the export), and the folders and file names, which say
something about the computer they came from.

**Export...** asks where to save (`voltget-export.json` by default) and
writes the document indented.

## Importing

### The plan: nothing is added

**Import...** opens a file dialog; the file is read once (at most 256 MB),
its bytes are kept in the shell (`Picked`), and the plan is shown. The same
bytes are imported if the user goes on; the file is not read again.

`read_export` refuses a file over 256 MiB, one that is not JSON, one whose
`format` is not `voltget-export`, one with a `version` above 1 (*made by a
newer VoltGet*), and one with more than 200,000 downloads. `plan_import`
then sorts the downloads, by their position in the file:

| Group | Meaning |
|---|---|
| `new` | Will be added |
| `already_here` | Its address is already a download here, or appears earlier in the same file |
| `invalid` | Not an address VoltGet can download: it does not parse, has no host, or its scheme is not http, https, ftp, ftps, ftpes, mms, mmsh or mmst (a magnet link is counted here) |

Two addresses are the same when they match after scheme and host are
lower-cased, default ports dropped, and the fragment and any user
information removed; path and query must match exactly (`batch::dedupe_key`).

The panel shows the three counts and asks before importing.

### What importing does

For each `new` download, one request, all created together through the
batch path (one write of the store):

* the address and the other sources, the file name, the tags;
* the folder only if a rule could use it (`rules::check_folder`) and it is
  not a network share (`\\server\...`); otherwise VoltGet's download folder;
* the category if a category with that id exists here (ignoring case);
* marked as **imported** (source kind `imported`): an address from a file
  is trusted no more than one from a web page, so it may not reach an
  address inside this computer or be redirected to plain HTTP;
* **not started**: each is added Queued and waits for the user.

This VoltGet's own enabled rules apply to them as to any new download. A
request that is refused is counted in `failed`.

Then:

* **Rules**: every rule in the export is added **turned off**, with its
  name, priority, conditions, actions and stop flag. An imported rule can
  move files and must be read before it is turned on. A rule identical to
  one already here (same name, exact case, same conditions, actions and
  *match all*) is not added again; priority and the stop flag are not
  compared.
* **Tag list**: each tag's entry (its colour) is set here, merged by name.
* **Saved filters**: each is added unless a filter with the same name
  (ignoring case) is already here, which keeps its own.

The report (`ImportReport`): the ids created, how many were already here,
invalid, failed, the number of rules added and of saved filters added
(`filters`). The panel says how many downloads were added and how many
rules were imported turned off; it does not show the filter count.

## What an import does not bring

* The state, size, SHA-256 and times of a download: each import is a new
  download, from the start.
* Categories, queues and the schedule: they are in the export but not read
  back. A download's category is used only if the same category already
  exists here.
* Credentials of any kind.

## Limits

* One export or import of at most 256 MiB; at most 200,000 downloads in
  one export.
* Importing the same file twice adds no download, rule or saved filter
  twice. A rule changed in any compared part (even its name's case) is a
  new rule and is added. At most 500 rules in all; a rule past that is not
  added.
* The envelope's version is 1; a newer one is refused, not read as far as
  understood.

## Tests

Unit (`portable.rs`,
`exports_are_versioned_and_imports_skip_what_is_already_here`): an export
reads back; an address already here and the same address with another case
and a fragment are `already_here`, `javascript:` is `invalid`; version 2 is
refused; user information is stripped from an address and the query kept.
Integration (`tests/vault.rs`,
`an_export_imports_elsewhere_without_a_secret_and_with_its_rules_off`): a
download with a cookie is exported without it and marked
`had_credentials`; in a second VoltGet planning adds nothing, the import
adds the download Queued with its tag and the rule turned off, and
importing again adds no download.

## Internet Download Manager lists (ENG-076)

An IDM download list (`.ef2`, from IDM's Tasks › Export) is imported as
downloads that wait to be started (`pick_import_idm`, then
`import_idm_picked`). The plan shows what would be added before anything is.

* Read in IDM's ANSI code page (Windows-1252) or UTF-16 with a byte-order
  mark; one `<` … `>` block per download.
* Each address goes through the batch checks (schemes, host, length,
  duplicates in the file and with downloads already here); at most 20,000.
* Kept: the referer (an `http(s)` address only), the file name, the
  User-Agent.
* Saved logins and cookies are secrets: imported only when the user asks,
  then sealed like every download's; never shown in the plan.
* An imported address is trusted no more than a web page's: one that points
  at this computer is refused when it starts, as any link from a site is.

## Batch: address patterns (ENG-072)

A pasted batch can stand for many addresses at once when the request asks
for it (`BatchRequest.patterns`):

| Pattern | Means |
|---|---|
| `[1-20]` | 1, 2, … 20 |
| `[01-99]` | 01, 02, … 99: zero-padded to the first bound's width |
| `[0-100:5]` | 0, 5, … 100 (a step) |
| `[20-1]` | counting down |
| `[a-z]`, `[A-Z]` | letters, one case |

Several ranges in one line multiply, the leftmost changing slowest.
Brackets that are not this grammar (an IPv6 host such as `[::1]`, a literal
`[draft]`) stay as written. Each address made is judged as a line of its own
(scheme, length, duplicates, a login moved out of the address). A line that
stands for more than 1,000 addresses is refused whole before anything is
made (`pattern_too_large`), a range that cannot count (`[1-9:0]`) is
`bad_pattern`, and the batch adds at most 1,000. `preview_batch` makes the
same judgement with nothing created, so the preview's count is the count
added.
