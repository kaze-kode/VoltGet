# Desktop Integration Pack: Tray, Autostart, Notifications

This page covers the three phases working together as one desktop lifecycle.
Each phase has its own page: [TRAY.md](TRAY.md), [AUTOSTART.md](AUTOSTART.md)
and [NOTIFICATIONS.md](NOTIFICATIONS.md).

## Boundaries

* Core (`crates/*`) knows nothing of the tray, the Run key, notice windows or
  shell activation. All of it lives in the Tauri shell
  (`tray.rs`, `autostart.rs`, `notice.rs`, `windows.rs`).
* The renderer never calls Win32. It asks the shell (`autostart_get/set`,
  `notice_show`, `download_window_open`, the tray menu spec) and decides
  *what* to say; the shell decides *how* Windows shows it.

## Automated (when the pack closed, 2026-09-23)

A snapshot of that day; the current totals are in `PERFORMANCE.md` and the
closure program's report.

| Suite | Result |
|---|---|
| Rust workspace (`cargo test --workspace`, test-support features) | 874 passed, 0 failed, 8 ignored |
| Tauri shell (`cargo test`) | 90 passed, 0 failed |
| Frontend (`vitest`, including locale parity for 25 locales) | 425 passed, 0 failed |
| `tsc` typecheck, production renderer build | clean |
| `cargo clippy --all-targets -D warnings` (workspace and shell) | clean |
| Release build (`cargo build --release`) | builds |
| Browser / native messaging E2E (Chrome) | 19 of 19 |

## Resource and leak pass (manually run, scripted)

Debug build, against a scratch data directory. Two identical rounds, each
50 close-to-tray and restore cycles, 20 Clipboard Monitor off/on, 20 autostart
changes on the real Run key (ending off), 15 desktop notices and 8 Add
windows opened and closed:

| | Baseline | After round 1 | After round 2 |
|---|---|---|---|
| Idle CPU (whole process tree, 30 s) | 0.004 % | 0.009 % | 0.007 % |
| Main process handles | 437 | 478 | 481 |
| Main process threads | 40 | 37 | 37 |
| Processes in the tree | 8 | 8 | 8 |
| Handles across the tree | 3634 | 3694 | 3676 |
| Tray icons | 1 | 1 | 1 |

The first round's rise is the lazily created notice and Add windows; the
second round adds 3 handles and the tree gives 18 back, so nothing grows with
repetition. No new timers or polling loops: the tray, the Run key and the
notices are all event driven, and the clipboard listener is a message-only
window.

## The lifecycle, end to end (manually run, scripted)

One continuous run on a real desktop, debug build, real Run key
(`VOLTGET_DEV_AUTOSTART=1` for the run), a real download from a public test
server:

1. manual start shows the window; 2. one tray icon; 3. close hides to the
tray; 4. a copied link while hidden shows the desktop notice, with the file
name only (no query token) and the foreground left alone; 5. its Download
button opens Add Download with the link; 6. the tray restores the window;
7. a real 10 MB download starts; 8. the window is hidden while it runs;
9. it completes (10,485,760 bytes on disk) and the completion notice appears;
10. Open Folder opens Explorer on the folder; 11. the tray turns Clipboard
Monitor off, and a copied link is then ignored; 12. Options shows it off, and
turning it on in Options updates the tray check mark; 13. autostart turned on
in Options; 14. the Run value is exactly `"...\VoltGet.exe" --startup`, not
disabled; 15. exit, then the registered command line run as Windows would:
running, one tray icon, no window; 16. the foreground left alone, and the
clipboard watched; 17. autostart off in Options; 18. both values gone;
19-20. Exit from the tray, and all 9 processes of the tree gone.

Repeated in dark theme and Arabic: the tray menu in Arabic, the clipboard and
completion notices right to left and dark with the file name intact, and the
Options window right to left and dark. 29 of 29 checks.

**Found live, and fixed:** after step 15 the foreground was VoltGet's
*hidden* main window. The window was created with Tauri's default focus, so
WebView2 pulled focus into it while it was invisible. It is now created
unfocused, every show path focuses it explicitly, and a Rust test pins the
setting. A manual launch and a tray restore were rechecked: the window is
foreground and the page has keyboard focus.

## Not tested, packaging-dependent, deferred

* **Not tested:** a physical sign-out/sign-in cycle (the sign-in launch was
  simulated with the exact registered command line); a physical mouse click
  on the icon (a posted message takes the same path); multiple monitors.
* **Packaging-dependent:** a toast that launches VoltGet after it has exited
  (needs a COM activator; toasts themselves work since the installer registers
  the AppUserModelID, `NOTIFICATIONS.md` §7); the installed path as the only
  one allowed to register.
* **Deferred:** notification history, and the items listed at the end of
  each phase page. Protocol registration has since been built
  (`PROTOCOL-REGISTRATION.md`), and the installer QA runs an uninstall
  (`INSTALLER.md`).
