# Backup and restore

Implementation: `crates/voltget-app-api/src/portable.rs` (the envelope,
`make_backup`, `strip_secrets`, `plan_restore`, `sanitise_restore`,
`stage_restore`, `apply_pending`), `backup`, `plan_restore`,
`stage_restore` and `restore_applied` in `vault.rs`, the call to
`portable::apply_pending` in `VoltGetCore::start` (`lib.rs`); in the shell,
`create_backup`, `pick_restore`, `stage_picked_restore`, `restore_applied`
and `Picked` in `apps/desktop/src-tauri/src/platform.rs`, and
`Prefs::apply_restored` in `prefs.rs`; the **Backup** section of
`DataPanel` in `apps/desktop/src/renderer/src/windows/PlatformPanels.tsx`.

A backup is for getting **this** VoltGet back: every record as the job
store holds it, the analytics and the window settings, in one file. For
moving downloads and set-up to another VoltGet or reading them, use an
export (`IMPORT-EXPORT.md`).

## What a backup holds

| Part | Contents |
|---|---|
| `store` | The job store as it is on disk, saved first so it is current: every download's record (address, file, state, progress figures, tags, history, retries, sources, checksum, the rules that placed it), the settings, queues, schedule, categories, quotas and their usage in the current period, watches and their versions, rules, the tag list and saved filters, and any fields a newer VoltGet wrote into the store |
| `analytics` | The analytics roll-up, from memory (`ANALYTICS.md`) |
| `ui` | The window settings the shell keeps in `ui-preferences.json` (theme, language, notifications and the other keys it accepts) |

Not in a backup: the downloaded files and part files, resume manifests,
the journal, the log files, browser pairings, window positions, the local
API token, and anything else in the data folder.

## Credentials

**Left out unless asked for** (*Include saved passwords and cookies*, off by
default). Whatever is chosen, every backup first loses (`strip_secrets`):

* the plaintext cookie, authorization, login and headers a store from
  before sealing existed may still hold on a request;
* a user name and password inside an address (the request's and every
  source's) — the address is kept without them;
* `final_url`, where the address led last time, removed whole (a signed
  address can carry a token in its query); it is learned again at the next
  run.

Without the option, the sealed secrets go too: each download's sealed
cookie and sealed login, authorization and headers (a download's saved
request headers are sealed with its login, so they go with it), the saved
site logins (origin and user name included), the proxy password and the
debrid token.

**With the option**, only sealed secrets are kept, never decrypted into
the file: the downloads' sealed fields, the proxy password, the debrid
token, and for each site login its origin, user name and sealed password
(any other member of a site login is dropped). A download from a private
window never had its secrets stored, so none are in any backup.

Sealed means Windows DPAPI (`secret.rs`: `CryptProtectData` in user scope,
with a fixed entropy for each purpose): the ciphertext opens only with the
keys of the Windows account that sealed it. In practice that is the same user
on the same computer; DPAPI itself can carry a domain account's keys to
another machine with a roaming profile, and nothing in VoltGet adds a machine
binding. A secret sealed for one purpose (a cookie, a site login's password,
the proxy password, the debrid token, ...) opens for no other, so a sealed
field moved to another field of an edited backup does not open there
(LEAK-D5). VoltGet before V1.0 sealed every purpose with one entropy
(`voltget-app-api/job-cookie/v1`); such a secret, in a store or a backup,
still opens, under the purpose of the field it is in, and is sealed again for
that purpose: the settings' secrets when the Core starts, a download's the
next time its record is written. A secret sealed under any other entropy (a
build from before the VoltGet name) does not open: no other entropy is tried.

## The file

A JSON document, indented, saved where the user chooses
(`voltget-backup.json` by default):

```json
{
  "format": "voltget-backup",
  "version": 1,
  "created_unix": 1758792000,
  "app_version": "0.1.0",
  "credentials": false,
  "store": { "contract_version": 3, "jobs": [ ... ], "settings": { ... } },
  "analytics": { "days": { ... } },
  "ui": { "theme": "dark", "language": "ar" },
  "owner": "01000000d08c9ddf..."
}
```

`version` is the envelope's (`FORMAT_VERSION`, 1); the store inside carries
its own `contract_version` (`MIGRATION.md`). `owner` is a fixed marker
sealed with DPAPI for the account that made the backup: a restore that can
open it knows the backup is its own (`made_here`). A backup without it (made
before it existed) counts as someone else's. The file is written directly
to the chosen path, not through a temporary file.

## Restoring: plan, stage, apply

### 1. Plan: nothing changes

**Restore...** opens a file dialog. The file is read once (at most 256 MB)
and its bytes are kept in the shell (`Picked`): the bytes shown are the
bytes applied, and the file is not read again. `plan_restore` checks:

* at most 256 MiB, JSON, `format` is `voltget-backup`;
* `version` is at most 1: a backup from a newer envelope version is
  refused with *made by a newer VoltGet*;
* the store has a list of downloads.

A backup that fails any of these is refused and nothing is staged. One that
passes is made safe (`sanitise_restore`, below) and described
(`RestorePlan`): when and by which version it was made, its contract
version and whether that is **newer** than this build's, whether it holds
credentials, the downloads listed now and in the backup, how many of the
backup's downloads this build **cannot read** (each tried with the same
reader the store uses at start), the counts of rules, categories, watches
and quotas, whether it carries window settings and analytics, whether it
is **foreign**, and `changed`: one line for each thing it will not take as
it is.

The panel shows the date, the two download counts, a warning for
unreadable downloads, a warning for a newer backup, a warning for a foreign
backup (its rules come back off, its downloads paused, and this VoltGet
keeps its own download folder, helpers, proxy, scan settings, providers and
passwords), whether it holds passwords and cookies, and that the restore
happens at the next start. It does not list the `changed` lines.

### What every restore changes

* Nothing starts by itself: every download comes back not wanted, and one
  recorded as probing, downloading or verifying comes back Paused.
* A custom 7-Zip path is kept only from the account's own backup, and only
  if it is an absolute path whose file name is `7z.exe` (any case).

### A backup from another account, or an older one

A backup is foreign when this account cannot open its `owner` marker:
another Windows account made it, or it has no marker (an older backup). A
foreign backup is restored as untrusted input, like an export:

* its sealed secrets are removed (they cannot be opened here), and this
  VoltGet's own proxy password, debrid token and site logins are put in
  their place; the downloads' sealed cookies and logins are not kept. The
  plan then says it holds no credentials (`credentials: false`);
* its rules come back turned off;
* a download with no recorded source is marked as imported (source kind
  `imported`: it may not reach an address inside this computer or be
  redirected to plain HTTP); one that came from a browser keeps its source;
* a download whose folder a rule could not use (`rules::check_folder`: for
  example the Startup folder or a device name) or that is a network share
  is moved to the download folder set in Options (or, when none is set,
  VoltGet's default, the Windows Downloads folder), under its file name;
* a category's or watch's folder that fails the same test is removed;
* the settings that name a program, a folder or a proxy, and the scan,
  provider, local API and debrid settings (`download_dir`, `helpers_dir`,
  `proxy`, `scan`, `providers_enabled`, `local_api_disabled`, `debrid`),
  are replaced by this VoltGet's own values, read from its store on disk
  when the restore is planned and staged (`current_store`). A setting this
  VoltGet has no value for is left out and comes back as its default.

### 2. Stage

**Restore at next start** re-checks the kept bytes and writes the checked,
sanitised envelope to `state/restore-pending.json` (temporary file,
flushed, renamed). Nothing else changes now. Staging again replaces the
earlier one. There is no button to cancel a staged restore; deleting
`restore-pending.json` before VoltGet next starts does.

VoltGet keeps running on the current state until it exits, and what changes
meanwhile is saved to the current store, which is the one copied aside next.

### 3. Apply, at the next start

`VoltGetCore::start` calls `apply_pending` before it reads the store:

1. No staged file: nothing happens.
2. A staged file that no longer reads as a backup is renamed
   `restore-pending.json.unreadable-<unix time>`, and nothing is replaced.
3. The current store is **copied** to
   `voltget-jobs.json.before-restore-<unix time>.bak`. If the copy fails,
   the restore waits (it stays staged for the next start).
4. The backup's store is written over `voltget-jobs.json` (temporary file,
   flushed, renamed).
5. If the backup has analytics, the current `voltget-analytics.json` is
   copied to `voltget-analytics.json.before-restore-<unix time>.bak` and
   then replaced. A failed copy does not stop the restore.
6. If it has window settings, they are written to `ui-restored.json`; the
   shell then takes every key it still accepts, merges them over the
   current window settings and deletes the file (`Prefs::apply_restored`).
7. The staged file is removed.

The store is then read the usual way (`MIGRATION.md`): a download this
build cannot read is set aside and kept in a copy, a newer store is read as
far as understood and copied aside once, and the main window says so.
`restore_applied` returns where the old store was copied and when the
backup was made. The main window asks once when it opens and, after a
restore, says *The backup made <date> was restored. What was here before
is kept in <path>.*

## Limits, and what is not done

* **Window settings are not copied aside.** The store and the analytics
  are; the window settings are merged over the current ones.
* **A foreign backup keeps the settings as they were at staging.** This
  VoltGet's own values are read when the restore is staged; a change to
  them between staging and the next start is lost with the rest of the
  store.
* The journal is not restored or cleared: its events keep the download
  ids of the library before the restore, and the restored library can give
  those numbers to other downloads.
* A backup does not include files. A restored record of a completed
  download points at a file that may no longer be there.
* If removing the staged file fails after it was applied, the next start
  applies it again, over whatever changed in between (the store is copied
  aside again first).
* Sealed secrets do not survive a move to another Windows account or
  computer (`MIGRATION.md`).

## Tests

Unit (`portable.rs`): a backup without credentials holds no secret at all
(no plaintext cookie, token, header or password, no user information in an
address, no sealed field); with credentials only sealed ones are kept; a
restore is checked before anything is replaced (not JSON, the wrong format
and a newer envelope version are refused; the plan counts downloads now,
in the backup, unreadable, and rules); a staged restore is applied at start
after the current store is copied, the analytics and window settings are
written, nothing staged means nothing happens, and an unreadable staged
file is set aside without replacing anything; a backup made elsewhere is
restored as untrusted (nothing wanted, the running download paused, a
share and the Startup folder replaced by the download folder, marked
imported, no 7-Zip path, no helpers folder, this VoltGet's own download
folder, scan settings, proxy and proxy password, the enabled rule off, a
category's share folder dropped, `credentials` false); this account's own
backup keeps its settings and rules but starts nothing, and keeps a 7-Zip
path only if it is `7z.exe`; a forged (unsealed) owner marker is not this
account. Integration
(`tests/vault.rs`,
`a_backup_restores_at_the_next_start_and_the_old_state_is_kept_aside`): a
backup made without credentials has no sealed cookie; changes made after it
are undone by the restore at the next start; a bad file is refused and
stages nothing; the old store is kept aside; the window settings file is
written.
