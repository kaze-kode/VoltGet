# Testing

Implementation: `scripts/check-all.mjs` (the local gate),
`.github/workflows/ci.yml` (the same steps in CI), the Rust tests under
`crates/*/src` and `crates/*/tests`, the shell's under
`apps/desktop/src-tauri`, the renderer's under
`apps/desktop/src/renderer/src` (`vitest.config.ts`), and the harnesses in
`test-support/`.

Everything here runs on Windows. Nothing downloads from outside the
machine: every origin, proxy, FTP, MMS server and torrent swarm a test uses
is started by the test on this computer.

## The layers

| Layer | Where | Command |
|---|---|---|
| Release version check | repo root | `node scripts/version.js` |
| Browser extension | repo root | `node scripts/check-extension.js`, then `node --test test-support/extension/policy.test.js test-support/extension/pack.test.js test-support/extension/compat.test.js` |
| Renderer types | `apps/desktop` | `npx tsc -p tsconfig.web.json --noEmit` |
| Renderer tests | `apps/desktop` | `npx vitest run` |
| Rust workspace | repo root | `cargo test --workspace --no-fail-fast` |
| Desktop shell | `apps/desktop/src-tauri` | `cargo test --no-fail-fast`, after its inputs are staged |
| All of the above | repo root | `node scripts/check-all.mjs` |
| Long and hardware tests | repo root | `--ignored`, one by one (below) |
| Real browsers, the running app, the installer | `test-support/` | by hand (below) |

The renderer needs its dependencies first: `npm ci` in `apps/desktop`.

## The Rust workspace

The root `Cargo.toml` is the workspace of the sixteen `crates/`; the shell
is not in it. From the repository root:

```
RUST_MIN_STACK=33554432 CARGO_PROFILE_DEV_DEBUG=0 CARGO_BUILD_JOBS=4 VOLTGET_REQUIRE_SEVENZIP=1 cargo test --workspace --no-fail-fast
```

| Variable | Why |
|---|---|
| `RUST_MIN_STACK=33554432` | 32 MiB test-thread stacks: librqbit's session (the test swarm's seeder) and the Core's deep async stacks overflow the default in debug builds |
| `CARGO_PROFILE_DEV_DEBUG=0` | No debug info: the test binaries are large enough without it |
| `CARGO_BUILD_JOBS=4` | Fewer compiler processes at once, to bound memory while building. Optional; neither CI nor `check-all.mjs` sets it |
| `VOLTGET_REQUIRE_SEVENZIP=1` | The real-7-Zip tests (`voltget-archive/tests/sevenzip.rs`) fail when 7-Zip is missing instead of skipping |
| `VOLTGET_DEV_HELPERS=<absolute folder>` | The approved FFmpeg and yt-dlp development cache (`MEDIA-HELPERS.md`). Set: `voltget-helpers/tests/real_helpers.rs` runs against them. Unset: each of those tests says so and returns |

**Test-only features** are switched on by dev-dependencies, so a plain
`cargo test` gets them and a build of the app never does:

| Feature | Crate | What it adds |
|---|---|---|
| `test-trust-roots` | `voltget-core` | Extra trust anchors, so a local HTTPS origin can be used. Enabled through `voltget-app-api`'s dev-dependencies; when testing `voltget-core` alone, pass `--features test-trust-roots` for the tests that need it |
| `test-support` | `voltget-app-api`, `voltget-torrent`, `voltget-debrid`, `voltget-archive`, `voltget-scan`, `voltget-update` | Helpers that put a component in a state (a local swarm, a scripted archive engine, a stand-in provider, a fake update server). Also required by the examples `qa_seed_torrent`, `qa_debrid_provider`, `qa_update_server` and the `voltget-test-resolver` binary |

One crate: `cargo test -p voltget-app-api`; one file: `--test vault`; one
test: add its name.

## The desktop shell

`apps/desktop/src-tauri` has its own `[workspace]` and `Cargo.lock`. Its
build needs the built pages (`frontendDist` is `../out/tauri`) and the
two binaries it ships beside `VoltGet.exe` staged as `externalBin`s: the
Native Messaging host and the command line. `stage-sidecars.mjs` builds
both (`voltget-nm-host`, and `voltget-cli`, whose binary is `voltget.exe`)
and copies them to `src-tauri/binaries` as `voltget-nm-host-<triple>.exe`
and `voltget-cli-<triple>.exe`; the installer then holds `voltget-cli.exe`
(`CLI.md`):

```
cd apps/desktop
node scripts/stage-sidecars.mjs --debug
npm run tauri:build-renderer
cd src-tauri
RUST_MIN_STACK=33554432 CARGO_PROFILE_DEV_DEBUG=0 cargo test --no-fail-fast
```

Its tests: unit tests in `src/` (preferences, windows,
lifecycle and the rest) and `tests/` (`ipc`, `browser_ipc`,
`launch_intents`, `lifecycle_windows`, `scan_gate`).

## The renderer

In `apps/desktop`:

| Command | What |
|---|---|
| `npx tsc -p tsconfig.web.json --noEmit` | Types of the renderer (what CI checks) |
| `npm run typecheck` | The same plus `tsconfig.node.json` |
| `npx vitest run` or `npm test` | Every `src/**/*.test.{ts,tsx}`, in jsdom |
| `npm run check:locales` | Only the locale test |

## The gate: `scripts/check-all.mjs`

`node scripts/check-all.mjs` runs, in order: the version check, the
extension checks, the extension tests, renderer types, renderer tests, the
workspace tests, staging the Native Messaging host (`--debug`), the
renderer build, and the shell tests. Every step runs whatever the earlier
ones did; a summary says which passed and the exit code is 1 if any failed.
`--quick` leaves out the last four (everything that builds Rust).

It sets `RUST_MIN_STACK=33554432`, `CARGO_PROFILE_DEV_DEBUG=0` and
`VOLTGET_REQUIRE_SEVENZIP=1` (unless already set), and passes
`VOLTGET_DEV_HELPERS` through. It does not set `CARGO_BUILD_JOBS`. CI
(`ci.yml`) runs the same steps with the same variables, staging the shell's
inputs before the workspace tests rather than after.

## Ignored tests

`cargo test` skips these; each says in its `#[ignore]` how to run it.

| Test | Command | Notes |
|---|---|---|
| Scale (`voltget-app-api/tests/scale.rs`) | `cargo test --release -p voltget-app-api --test scale -- --ignored --nocapture --test-threads=1` | 10,000 downloads by default, `VOLTGET_SCALE_JOBS` to change it; the numbers are in `PERSISTENCE.md`, `ANALYTICS.md`, `OBSERVABILITY.md` |
| Soak (`voltget-app-api/tests/soak.rs`) | `cargo test -p voltget-app-api --test soak -- --ignored --nocapture` | `VOLTGET_SOAK_ROUNDS` (40 and 20 by default), `VOLTGET_SOAK_SKIP=ftp,looks,quota,watches` for the mixed one |
| Volt Boost benchmarks (`voltget-core/tests/volt_boost.rs`) | `cargo test --release -p voltget-core --test volt_boost <name> -- --ignored --nocapture --test-threads=1` | Six: `volt_boost_benchmark`, `connection_cost_benchmark`, `large_file_auto_convergence`, `volt_boost_2_benchmark`, `multi_wan_aggregation_benchmark`, `protocol_and_failure_benchmark` (add `--features test-trust-roots` for its TLS case) |
| Limiter cost (`voltget-core`, `policy_cost`) | `cargo test --release -p voltget-core --lib policy_cost -- --ignored --nocapture` | A measurement, not pass/fail |
| Real multi-link (`voltget-core/tests/multilink.rs`) | `-- --ignored` | Needs two or more physical adapters and an origin they all reach: `VOLTGET_REAL_URL` (and `VOLTGET_REAL_SHA256`), or `VOLTGET_GATEWAYS`; without them each test returns |
| Real clipboard (`voltget-clipboard/tests/listener.rs`) | `-- --ignored` | Writes to the real clipboard |
| Real toast (shell, `toast.rs`) | `-- --ignored` in `src-tauri` | Shows a real Windows notification |

**Benchmarks and scale tests run one at a time** (`--test-threads=1`) and
in release: run together, they share the CPU and the loopback and skew
every number (`PERFORMANCE.md`).

## By hand: real browsers, the running app, the installer

| Harness | What it drives | Needs |
|---|---|---|
| `test-support/e2e/e2e-browser.mjs --browser chrome\|edge\|brave [--headless] [--only a,b]` | The unpacked extension in a throwaway Chromium profile over the DevTools protocol, against the real native host and a real Core and bridge | `target/debug/voltget-nm-host.exe` and `target/debug/examples/e2e_app.exe` (`cargo build -p voltget-nm-host`, `cargo build -p voltget-browser-bridge --example e2e_app`) |
| `test-support/e2e/e2e-firefox.mjs [--headless] [--only a,b]` | The same scenarios in Firefox over WebDriver BiDi, as a temporary add-on | As above |
| `test-support/app-qa/full-app.mjs [--only a,b] [--soak rounds] [--idle minutes]` | The debug desktop app, over CDP: HTTP, FTP, MMS, torrent, many downloads, resource samples; every file hashed independently | `cargo build` in `src-tauri`; `cargo build -p voltget-testserver --example qa_scenarios`; `cargo build -p voltget-torrent --features test-support --example qa_seed_torrent`; `VOLTGET_DEV_HELPERS` for MMS (`APP-QA.md`) |
| `test-support/app-qa/browser-shell.mjs [chrome,edge,brave,firefox]` | The real extension in headed browsers handing downloads to the debug app through the real native host | As `full-app.mjs` |
| `test-support/app-qa/visual.mjs [--keep]` | Screenshots of the running app in every theme, in Arabic, in High Contrast, in a small window, and every tool window | As `full-app.mjs` |
| `test-support/bench/competitive.mjs` | A black-box comparison with other download managers on local files | `cargo build --release -p voltget-cli`, `cargo build --release -p voltget-testserver --example bench_origin`; other managers run only with `--run-competitors` |
| `bash test-support/installer/qa.sh <folder> [N] [N+1]` | Install, upgrade with the app running, update mode, repair, uninstall, silently; checks that `VoltGet.exe`, `voltget-nm-host.exe` and `voltget-cli.exe` are installed (`INSTALLER.md`) | Two built installers; refuses to run where VoltGet is installed, and never launches the installed app |

The browser harnesses register the native host for the run and remove the
registration however the run ends. Browser profiles are throwaway folders.
The running app binds every socket to a real adapter and cannot reach
loopback, so the app harnesses serve on the machine's LAN address.

## Traps

* **Nothing of VoltGet may be running during `cargo test --workspace`.**
  A running example (`qa_scenarios`, `qa_origin`, `e2e_app`, ...) holds
  its own `.exe` open, and the test build, which links the examples too,
  fails with `LNK1104: cannot open file` — it looks like a build break and
  is not. A running VoltGet (the dev app, an installed one, or a harness's)
  owns this user's local API pipe (`\\.\pipe\voltget-api-v1-<SID>`), and
  `voltget-app-api/tests/local_api.rs` and `voltget-cli/tests/control.rs`
  then print `skipped: another VoltGet already serves this user's local
  API` and pass without testing anything.
* **The app harnesses use fixed ports**: Vite on 5174 (`full-app.mjs`
  refuses to start if it is taken), and the WebView2 DevTools on 9333
  (`full-app.mjs`), 9334 (`browser-shell.mjs`) and 9335 (`visual.mjs`).
  Run one at a time.
* **Benchmarks need `--test-threads=1`**, and release.
* **Scratch data only.** A debug build of the app honours
  `VOLTGET_DEV_DATA` and uses that folder instead of its data folder; a
  release build ignores it. Every harness that starts the app sets it to a
  folder under `%TEMP%`, and `full-app.mjs` and `visual.mjs` refuse one inside
  `%APPDATA%\com.voltget.desktop`. Never run QA against the real
  `%APPDATA%\com.voltget.desktop`: it is the user's own download list,
  settings and history, and nothing in a QA run is written to be undone
  there. A variable that points at the real folder is not caught by the app
  itself, only by those two scripts.
