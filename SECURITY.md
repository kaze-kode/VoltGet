# Security

## Report a problem

Use **Security › Report a vulnerability** on this repository, or write to voltget@kazekode.com with "Security" in the subject.
Please do not open a public issue for it. Say what you did, what happened, the VoltGet version and the system. Do not send
passwords, cookies or private links.

We read every report. We tell you whether we can confirm it, and name you in the release notes if you like.

## Which versions get fixes

The newest release. VoltGet offers it by itself.

## What VoltGet promises

- An update or a yt-dlp package is installed only if it is signed with KazeKode's key, whichever server it came from. A
  failed check is never answered by trying another server. An older release is never offered as an update.
- The browser extension and the command line talk to VoltGet on your own computer. No port is opened.
- AI agents (MCP) have no access until you switch it on, see only the downloads they started, write only to folders you
  allow, and cannot delete files, read passwords or change settings.
- Saved passwords are encrypted by the system.

VoltGet is not a sandbox for the programs that use it, and the Windows installer does not yet have a Windows certificate.
[docs/UPDATER.md](docs/UPDATER.md), [docs/LOCAL-API.md](docs/LOCAL-API.md) and [docs/MCP.md](docs/MCP.md) have the details.
