# Rules

Implementation: `crates/voltget-app-api/src/rules.rs` (the rule book,
validation, evaluation), `apply_rules`, `rule_facts` and `test_rules` in
`vault.rs`, `register` in `lib.rs` (where rules run), the Rules page in
`apps/desktop/src/renderer/src/windows/PlatformPanels.tsx` (`RulesPanel`).

A rule is `IF conditions THEN actions`. Rules run once, when a download is
created, and set how it is placed and started. They never run again on a
download that exists.

## Where they run

Every download is created through `register` (the Add window, a batch, a
browser handoff, the local API, an import, a watched address). Rules run
there after the address is checked and before anything else is validated.
What they set then goes through the same checks as values typed by hand: a
folder that is not a full path, a queue or a category that does not exist,
more than 32 tags, are refused, and the download is not created.

A rule's outcome is a set of values on the request. A rule cannot run a
program, change a security setting or skip the malware scan: there is no
action for any of these.

## Conditions

| Condition | Holds when |
|---|---|
| Domain | The address's host is this domain or below it (`example.com` matches `dl.example.com`, not `badexample.com`). Case ignored; a user name or port in the address does not count. |
| Route | The download is `http`, `https`, `ftp` (ftp, ftps, ftpes), `media` or `torrent`. |
| Extension | The file name ends in one of these extensions (dot optional, case ignored). |
| MIME | The MIME type is this one (`video/mp4`) or in this family (`video/*`). Parameters after `;` are ignored. |
| Size at least / at most | The size is known and at least / at most this many bytes. |
| File name | The name matches a pattern: `*` any run, `?` one character, case ignored. |
| Category | The category the request has is this one (by category id); when it has none, the category VoltGet detects from the file name and MIME type. |
| Tag | The request already carries this tag (case ignored). |
| Browser | The download was sent by this browser, or by any browser with `*`. |
| Provider | The debrid route was chosen (`real_debrid`), or `none` when it was not. |
| Network type | The adapter that would carry it now is Ethernet, Wi-Fi, cellular or other. |
| Metered | That adapter is metered (anything Windows does not report as unmetered counts as metered) or not. |
| Queue | The request names this queue. |
| Time window | The local time is from one minute of the day up to (not including) another, on the ticked days. A window may wrap midnight; the part after midnight belongs to the day it started. |

A fact nobody knows never matches. What is known depends on where the
download came from:

* **Size** is known only when a browser reported it, or a local API caller
  gave one. The Add window sends none, so size conditions never hold there.
* **MIME type** comes from the browser, or from the Add window's probe.
* **Category** sees the category the request carried (what the user
  chose) or, when it carried none, the one VoltGet detects from the file
  name (the one given, or the last part of the address) and the MIME type.
  **Tag** sees only the tags the request carried. A category or tag set by
  an earlier rule is not seen by a later rule's conditions.

## Actions

| Action | Sets |
|---|---|
| Set category | The category (by id). |
| Set folder | The folder to save into. Must be a full path (see Validation). |
| Set queue | The queue. |
| Set priority | Low, Normal or High. |
| Set speed limit | A cap in bytes per second, or no cap. |
| Set acceleration | One connection, or Volt Boost's automatic choice. |
| Avoid metered | Keep metered adapters out of this download. |
| Add tag | Adds a tag. |
| Don't start | Adds the download without starting it, unless the user chose to start it (see Which rule wins). |
| Export to | Once the download completes, exports it to a Cloud Export destination; optionally removes the local copy afterwards, only once the destination vouched for its contents ([CLOUD-EXPORT.md](CLOUD-EXPORT.md)). |

Each action sets one field. Tags and exports add up (one export per
destination); every other field has one winner.

## Which rule wins

1. Enabled rules run in order of **priority** (the Order column; lower
   first), then by id. The order they were made in does not matter.
2. **Match all** needs every condition to hold; **match any** needs one. A
   rule with no conditions never matches (and cannot be saved).
3. For each field, the **first** rule to set it wins. A later rule that also
   sets it is recorded as a conflict and not applied. A rule setting the same
   field twice keeps its first action, and that is not a conflict.
4. **What the user chose in the Add window wins.** A field the request
   already set is left alone, and a rule that wanted it is recorded as a
   conflict with the user. The Core counts these as set by the user:

   | Field | Counted as the user's when |
   |---|---|
   | Folder | the request has a folder |
   | Category | the request has a category |
   | Queue | the request names a queue |
   | Priority | the request's priority is not Normal |
   | Speed limit | the request has a limit |
   | Acceleration | the request chose one |
   | Metered | the request said whether to use metered adapters |
   | Starting | the request is to start at once and has no source (no browser, no import) |

   So Download Now in the Add window, a batch added to start, the local
   API's or voltget-cli's `add` without `--no-start`, a watched address's
   new version and Download Again of a download without a source are the
   user's choice to start, and a Don't start rule does not hold them back. A
   browser's hand-over or an add from the extension starts by default, not
   by choice, so Don't start applies to it. Priority Normal chosen on
   purpose cannot be told from the default, so a rule may change it. The
   Add window sends a queue only when the user picks one, so a Set queue
   rule applies to a download added there otherwise.
5. **Stop**: a rule marked stop that matches ends evaluation; no rule after
   it is looked at.
6. Tags from every matching rule are kept, each once (case ignored), and
   never conflict.

The evaluation is a pure function of the rule book and the facts: the same
facts give the same outcome.

## Why a field is what it is

Every rule has a **version**, 1 when made and raised by every edit,
including turning it on or off. A download keeps `rules_applied`: for each
field a rule set, the field, the rule's id, its version at that moment and
its name. Properties shows these rows on General and under History, *Why it
is set up this way* ("Set by rule ... (version N)"). Editing or removing the
rule later does not change them.

The journal gets one `rule_applied` event per download a rule set anything
on, with the rule names in its detail, each name once, separated by
commas. Rules that only produced conflicts are not named.

## The rule tester

Options, Rules, *Rule tester*: an address goes through `test_rules`, which
evaluates the rules exactly as creation would (the current adapter and the
current local time included) and returns the outcome and a trace: each
enabled rule in order, whether it matched, which of its conditions held,
what it applied, and whether it stopped. Nothing is created and nothing
changes.

The tester in the UI sends only the address: no folder, category, queue,
size, MIME type or browser. It shows the folder, category, priority, tags
and Don't start it would set, which rules matched, and how many conflicts
there were. It does not show a queue, speed limit, acceleration or metered
result, although the Core returns them.

## Validation

A rule is refused when it is saved, not when it runs:

* a name of 1 to 80 characters, at least one condition and one action;
* a domain is a host name (no `/`, `:` or space; a leading `*.` or `.` is
  dropped);
* an extension is at most 16 characters with no `/`, `\` or `.`;
* a MIME type contains `/`;
* a text condition is not empty and at most 260 characters;
* a time window has two different times and at least one day;
* a category or tag to set is 1 to 40 characters;
* a speed limit passes the same check as one set by hand;
* **a folder** must be an absolute path of at most 240 characters, with no
  `.` or `..`, no device path (`\\?\`, `\\.\`), not the Startup folder (a
  path containing `\Microsoft\Windows\Start Menu\Programs\Startup`, any
  case), and in no component a reserved name (`CON`, `PRN`, `AUX`, `NUL`,
  `CONIN$`, `CONOUT$`, or `COM` or `LPT` followed by one digit or by a
  superscript 1, 2 or 3; the part before the first dot counts, any case),
  a name ending in a dot or a space (Windows drops it, so the folder made
  is not the one named), or any of `: * ? " < > |`. It is checked again,
  like any destination, when a download is created. The same test decides
  which folders an import or another account's backup may keep
  (`IMPORT-EXPORT.md`, `BACKUP.md`).

A category or queue a rule names is not checked against the lists when the
rule is saved. If it no longer exists when a download is created, that
download is refused.

A stored rule book is repaired when it is read: rules that fail validation
and duplicate ids are left out (and logged), and the id counter is put past
every id.

## Import

An export carries the rules. Importing it adds each one **disabled**, with
a new id and version 1: an imported rule can move files and must be read
first. A rule identical to one already here (same name, conditions,
actions and match all) is not added again. Rules past the limit are not
imported. The downloads in the same import are created before the rules
are added, so the imported rules do not apply to them.

A backup made by another Windows account, or with no owner marker, brings
its rules back turned off (`BACKUP.md`).

## Limits

| Limit | Value |
|---|---|
| Rules | 500 (`MAX_RULES`) |
| Conditions, and actions, per rule | 32 each (`MAX_PARTS`) |
| Rule name | 80 characters |
| Text in a condition | 260 characters |
| Folder path | 240 characters |
| Tags on one download, after rules | 32; more and the download is refused |

## What is not done

* Rules do not run again on existing downloads, and there is no "apply to
  selected".
* No action for a file name, a login, headers, mirrors or a checksum.
* Conditions cannot see a category or tag set by an earlier rule.
* The UI tester cannot give a file name, size, MIME type or browser.
* The Add window's queue list shows the main queue before anything is
  picked, and that shown value is not a choice: a Set queue rule can move
  the download. Once the user picks a queue in the list (the main queue
  included, after picking another), that pick is their choice and no rule
  changes it.

## Tests

Unit (`rules.rs`): a matching rule sets its values and names itself; the
first rule to set a field wins and later ones are conflicts; priority, not
creation order, decides; stop ends evaluation; what the user set is never
overridden; match any and match all; domains match only the domain and
below; unknown facts never match; a time window wrapping midnight; file
name patterns, including an adversarial one; invalid rules and folders
refused (including the Startup folder, `CONIN$`, a superscript `COM` name
and names ending in a dot or space); an edit raises the version and a
disabled rule does not run; tags
add up without duplicates; a damaged book is repaired; 500 rules over 2,000
evaluations stay under 5 s in a debug build.

Integration (`tests/vault.rs`): a rule places a download, sets its category
and tag and holds it back, and the download names the rule and version; the
tester gives the same answer and creates nothing; a folder the user chose
wins; a rule with a relative folder is refused; rules survive a restart and
the journal records `rule_applied`. An export imported elsewhere brings its
rule disabled.
