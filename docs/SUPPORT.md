# Supporting VoltGet 1.0

For whoever answers a user's question, and for the user. Engineering detail is in the documents linked.

## 1. Which build is this?

| Question | Where |
|---|---|
| Version | **Help › About VoltGet** (or the version in the status bar). `voltget-cli --version` prints the CLI's own. |
| Commit and toolchain | The build record released beside the installer: `VoltGet_<version>_x64-setup.build.json` (`source.commit`, the trees, every shipped file's SHA-256). |
| Installer hash | `VoltGet_<version>_x64-setup.exe.sha256`, beside the installer; also in the build record and the release's `SHA256SUMS.txt`. |
| What is installed | `%LOCALAPPDATA%\Programs\VoltGet` (just me, the default) or `C:\Program Files\VoltGet` (everyone). `voltget-install.json` there lists every file the installer wrote. |

## 2. Where the data and logs are

| What | Where | Notes |
|---|---|---|
| Library, settings, queues, rules | `%APPDATA%\com.voltget.desktop\state\voltget-jobs.json` | Passwords, tokens and cookies in it are sealed with Windows DPAPI for this account; they cannot be read on another account or PC. |
| Copies kept by VoltGet | same folder: `*.unreadable-*.bak`, `*.recovered-*.bak`, `*.from-contract-*.bak`, `*.before-migration-*.bak` | Made before VoltGet ever writes over data it could not read, or migrates (MIGRATION.md). |
| Logs | `%APPDATA%\com.voltget.desktop\logs\voltget-YYYYMMDD.log` | One file per day, kept 14 days, at most 25 MiB a day and 50 MiB in all. Addresses are cut to their host and fields that look like secrets are redacted; still, read a log before sharing it. |
| Event journal | `%APPDATA%\com.voltget.desktop\state\journal\` | What happened to each download, by day. |
| Browser registrations | `%LOCALAPPDATA%\com.voltget.desktop\native-messaging\` and `HKCU\Software\<browser>\NativeMessagingHosts\com.voltget.native` | |
| Downloads in progress | the download folder (`…\Downloads` by default) and VoltGet's staging folders | Never removed by uninstalling. |

Ask for **About** (version and build), then **Export diagnostics…** (Help, or Options; see
"Diagnostics bundle" below) or the newest log file. The
*Expert* interface level (Simple / Advanced / Expert) shows diagnostics and error codes in the app.

## 3. Common problems

| The user sees | What it means | What to do |
|---|---|---|
| The browser does not hand downloads to VoltGet | The extension is missing, off, or its link to VoltGet needs repair | **Browser Integration**: the browser's row says *Needs repair* → **Repair** (or **Repair All**). Check the extension is installed and enabled in that browser. A browser in a private window is not captured unless that is allowed in the extension's options. |
| "The link has expired" / *Refreshing source* | The site's temporary link ran out | VoltGet asks the page the link came from for a new one and checks it is the same file before resuming. If the site wants a login, sign in, then **Resume**. |
| *Authentication required* | The site asks for a login | Add the login when asked (it is stored sealed), then **Resume**. |
| *Source mismatch* | The new link leads to a different file (size, validator or checksum) | VoltGet does not mix two files. Start the download again from the site, or remove it. |
| Network error vs source error | The error code tells them apart (docs/ERRORS.md): a network fault (no route, DNS, reset, timeout) is retried and moves to another connection; a source fault (404/410, a page instead of the file, a refusal) is that link's problem | The *Expert* level shows the code; the log line for the download names it. |
| Stuck behind a proxy or firewall | VoltGet goes direct unless a proxy is set | **Options › Proxy** (HTTP, SOCKS5 or System). A strict SOCKS5 proxy is never bypassed: if it fails, the download waits. |
| How to update | VoltGet 1.0.0 does not look for updates by itself | Download the new version from the page you got this one from, check its SHA-256, and install it over this one. Downloads, settings and history stay. |
| Update failed (once updates are set up) | Download interrupted, the signature did not check, or the server could not be reached | Nothing was changed: the installed version keeps working, and the update is offered again. An update whose signature does not check is never installed. |
| "Cannot write to the folder" | The download folder is read-only, on a removed drive, or not allowed | Choose another folder in **Options › Downloads**, or fix the folder's permissions. |
| Disk full | Not enough space to finish | Free space, then **Resume**: what was downloaded is kept. |

## 4. Recovering

* **A partial download** resumes from its bytes: **Resume**. After a crash or restart, downloads that were
  running come back *Paused* with their progress.
* **A damaged library**: VoltGet starts anyway, reads what it can, says so once, and keeps the file as it was
  (`*.recovered-*.bak` / `*.unreadable-*.bak`). Support can restore it with VoltGet closed.
* **Going back to an earlier version**: not supported in place. With VoltGet closed, put the
  `voltget-jobs.json.before-migration-…bak` (and `cloud-secrets.json.before-migration-…bak`) copies back in
  place of the current files, then install the older version. Anything changed since the upgrade is lost.
* **Turning browser integration off**: disable or remove the extension in the browser.
  `voltget-nm-host.exe --unregister` (in VoltGet's folder) removes VoltGet's own registrations for this user;
  **Browser Integration › Repair** puts them back.
* **Removing VoltGet**: Windows Settings › Apps › VoltGet › Uninstall. Downloaded files, settings and history
  stay; delete `%APPDATA%\com.voltget.desktop` by hand to remove the settings and history too.

## 5. Escalating to engineering

Send: the version and the build record's `source.commit`, Windows version, the newest log (read it first),
what was done, and the error code if shown. Engineering reproduces on the same commit; the release's evidence
is listed in the release-candidate freeze record.

## Diagnostics bundle (ENG-093)

**Export diagnostics…** writes one JSON file where the
user chooses; VoltGet sends it nowhere. It holds the version and OS, the
settings, the download counts and the newest 500 downloads' summaries, the
scanner and Cloud provider status, and the last 2,000 lines of VoltGet's own
log. Before it is written, everything in it is scrubbed without trusting
any field to have marked its secrets (`voltget_app_api::diagnostics`):

* a field whose name says it holds a secret keeps only that it was set;
* account and user names are masked;
* every address is cut to its scheme and host (no path, query, login or
  session URL), and `Bearer` and other token markers in text are masked;
* your user folder becomes `%USERPROFILE%` on Windows and `$HOME` on Linux.

The job store, `cloud-secrets.json`, the local API token and sealed upload
sessions are never read for it.
