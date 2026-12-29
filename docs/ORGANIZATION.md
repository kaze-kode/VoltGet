# Tags, saved filters, search and duplicates

Implementation: `crates/voltget-app-api/src/organize.rs` (tags, the tag
list, saved filters, search, grouping, duplicate kinds), `set_tags`,
`search`, `duplicates_of` and `duplicates_for` in `vault.rs`; in the
renderer `main/Sidebar.tsx` (tags and saved filters), `main/TagsDialog.tsx`,
`model/downloads.ts` (`matchesQuery`, `hasTag`, `tagsInUse`) and the Tags
page in `windows/PlatformPanels.tsx` (`OrganizationPanel`).

Categories stay what they were (one per download, with a folder). Tags,
saved filters and search sit beside them. Nothing here moves or deletes a
file.

## Tags

A tag is free text on a download. A download has any number up to 32.

* Stored trimmed, inner runs of spaces made one, control characters
  removed, cut to 40 characters. A tag that is empty after that is dropped.
* Compared without case: `Work` and `work` are one tag. The first spelling
  a download got is the one kept.
* Given when a download is created (the request's `tags`, and rules' Add
  tag actions; see `RULES.md`), or later with `set_tags`: a list of
  downloads, tags to add and tags to remove. Removing happens first.
* `set_tags` is all or nothing. It checks that every download exists and
  works out every download's new tags before it changes any: one download
  that would pass 32 tags fails the call and leaves every download as it
  was. Otherwise it saves once and sends one change event per download
  (reason `tags`).
* A tag change is not something that happened to the download: it goes
  into neither the download's history nor the journal.

In the main window, *Tags...* in the menu for the selection opens the Tags
dialog: every tag
in use, ticked when every selected download has it and mixed when some do,
and a box for new tags separated by commas. Saving sends only what changed,
so a mixed tag nobody touched stays as it was on each download.

## The tag list

The tag list gives a tag a colour (`#rrggbb`) and a description (at most
200 characters). A tag does not need to be in the list to be used, and
removing it from the list does not take it off any download. Options, Tags
lists them, sets a colour and adds a name; the description is not editable
there.

## Search

A search is a `SearchQuery`. Every part that is set must hold.

| Field | Holds when |
|---|---|
| `text` | Every word (split on spaces, case ignored) appears somewhere in the file name, the address's host, the category id or a tag. Cut to 200 characters. |
| `domain` | The host is this domain or below it. A leading `*.` is dropped; `/`, `:` or a space is refused. |
| `states` | The state is one of these. |
| `kinds` | The kind is one of `http`, `ftp`, `media`, `torrent`, `debrid`. |
| `category` | The category id is this one (case ignored). |
| `tags` | The download has every one of these tags (at most 32 in one search). |
| `created_from`, `created_to` | Created at or after / before this time (Unix seconds). |
| `min_bytes`, `max_bytes` | The size is known and within the bounds. An unknown size matches no bound. The smallest may not be larger than the largest. |

The Core's kind is decided in this order: a debrid download (a torrent
fetched by a debrid service included), else a torrent, else media, else an
address starting with `ftp`, else HTTP. A torrent has no host, so `domain`
never matches one.

Results are newest first (by creation time, then id). The search is a scan
of the records in memory; there is no index (`PERSISTENCE.md`).

## Grouping

A search can also return groups: key to ids, keys sorted.

| Group by | Key |
|---|---|
| `domain` | the host (empty for a torrent) |
| `day`, `month` | the day or month it was created, in **UTC** (`2026-09-25`, `2026-09`) |
| `category` | the category id |
| `kind` | the kind, as above |
| `state` | the state |
| `tag` | each of its tags: a download with two tags is in two groups, one with none is in the group with an empty key |

## Saved filters

A saved filter is a name (1 to 80 characters), a `SearchQuery` and an
optional grouping, kept with the store. Saving checks the query the same
way a search does.

The sidebar lists saved filters under *Saved filters*, each with how many
downloads it shows now; choosing one shows them. Options, Tags, *Saved
filters* adds, edits and removes them.

## How the renderer shows them

The sidebar's *Tags* section lists every tag in use (each once, in the
spelling first seen, sorted), with its count and its colour from the tag
list. It appears only when some download has a tag.

The renderer does not call the Core's search for the sidebar. It holds
every download already and applies the same rules itself: `hasTag` for a
tag, `matchesQuery` for a saved filter, re-evaluated as downloads come and
go. `matchesQuery` follows `organize::matches` field by field. Both call a
download with a debrid part `debrid` whatever else it is.

## Duplicates

`duplicates_of` (an address about to be added, with a name, size or SHA-256
when known) and `duplicates_for` (a download already here) classify how
other downloads relate to it. Nothing is changed or removed; each other
download appears at most once, strongest relation first.

"The same address" compares addresses without the fragment and without a
user name or password, after the host is put in lower case.

| Kind | When (the first that holds) |
|---|---|
| `exact_verified_duplicate` | Both have a SHA-256 of the finished file, and they are equal (case ignored). |
| `unfinished_counterpart` | The same address, not completed and not cancelled: resuming it is usually better. |
| `different_version` | The same address, completed, and the size or the validator both sides know differs. Unknown on either side is not a difference. |
| `same_request` | The same address otherwise (completed with nothing known to differ, or cancelled). |
| `likely_same_content` | Another address, the same file name (case ignored) and the same known size. A name alone is not enough. |

A SHA-256 of the finished file is on the record for streamed media, and for
a file download only when a SHA-256 checksum was given (`SOURCES.md`). So
`exact_verified_duplicate` is rare for plain downloads. `duplicates_of`
knows no validator for the new address, so from it `different_version`
rests on the size alone.

The Add window's *Already in VoltGet* check does not use these kinds: it
asks `find_existing` by address. `duplicates_of` is a Tauri command and
`duplicates_for` is Core API only; nothing in the UI shows the kinds yet.

## Limits

| Limit | Value |
|---|---|
| Tag length | 40 characters (`MAX_TAG_LEN`) |
| Tags on one download | 32 (`MAX_TAGS_PER_DOWNLOAD`) |
| Entries in the tag list | 1,000 (`MAX_TAGS`); tags in use on downloads are not capped by it |
| Saved filters | 200 (`MAX_FILTERS`) |
| Saved filter name | 80 characters |
| Words in a search | 200 characters |

A stored tag list and saved filters are repaired when read: empty or
duplicate tags, filters with no name, a duplicate id or an invalid query
are dropped.

## Scale

Measured by B17 (`tests/scale.rs`, `the_vault_at_ten_thousand_downloads`,
release build): 10,000 downloads carrying 1,000 distinct tags, with 200
rules, 500 watches, three years of analytics and a journal of about half a
million events in the same store.

| Operation | Time |
|---|---|
| Search by words (median of 10) | 17.6 ms |
| Search by tag (median of 10) | 15.0 ms |
| Everything, grouped by tag | 19.9 ms |
| By domain, grouped by month | 13.6 ms |
| Duplicates of one address | 18.6 ms |
| Tagging 1,000 downloads at once | 76.6 ms |

One machine, one run; the test prints the numbers and asserts only that the
answers are right.

## What is not done

* No renaming or merging of tags across downloads.
* Grouping is in the Core only (and its `search_downloads` command, which
  the renderer does not call; the local API's search asks for no groups).
  The UI does not group, and a saved filter's grouping cannot be set from
  Options.
* The saved filter editor sets words, site and tags only. Editing a filter
  there replaces its query with those three fields, so other parts (states,
  kinds, category, dates, sizes) set through the API are lost.
* Days and months group by UTC, not local time.
* Duplicate kinds are not shown in the UI.
* An import merges the tag list and adds the export's saved filters by
  name: a filter whose name (case ignored) is already here is left out, and
  the one here keeps its own query (`IMPORT-EXPORT.md`).

## Tests

Unit (`organize.rs`): tags are cleaned and never doubled, and the 32 limit
holds; a search needs every part, and an unknown size matches no size
bound; grouping by tag puts a download in each of its tags; duplicates are
told apart (verified, unfinished, different version, same request, likely
same content, a name alone is not enough); saved filters and the tag list
are validated and repaired.

Integration (`tests/vault.rs`): tags given at creation, search by tag
(case ignored) and by domain and words, grouping by domain; `set_tags` adds
and removes; tags and saved filters survive a restart; an unknown id is
refused with nothing half-applied (no test covers one download passing 32
tags). Duplicates: the same request, an exact
verified duplicate by SHA-256 from another address, an unfinished
counterpart matched across host case and a fragment. Scale: B17 above.
