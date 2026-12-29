// SPDX-License-Identifier: AGPL-3.0-only
/**
 * Build VoltGet Setup: app → payload → uninstaller → setup → release checks.
 *
 *   node apps/installer/scripts/build-setup.mjs [--skip-app] [--out <dir>]
 *        [--final] [--allow-dirty] [--require-signature]
 *
 * 1. The native app (apps/slint-native, Slint; no WebView2): the sidecars
 *    (voltget-nm-host, voltget-cli) built and verified by
 *    apps/desktop/scripts/stage-sidecars.mjs, then VoltGet.exe by
 *    apps/slint-native/scripts/release-build.mjs (source paths remapped,
 *    scripts/check-release-binaries.py on the result), then the media helpers
 *    staged by scripts/stage-media.mjs. Each cargo project keeps its own
 *    target folder: VOLTGET_APP_TARGET_DIR (the native app) and
 *    VOLTGET_SIDECAR_TARGET_DIR (the workspace), never the installer's.
 * 2. The install folder: VoltGet.exe, voltget-nm-host.exe, voltget-cli.exe,
 *    extension\ (the committed files,
 *    and its icons placed from the committed brand pack as make-icons.js
 *    places them), media\ (the pinned helpers the app build staged, each
 *    checked against scripts/media-bundle.json), notification-icon.png,
 *    THIRD-PARTY-NOTICES.txt (the native build's, checked current:
 *    third-party-notices.mjs --app native --check) and uninstall.exe (built
 *    here). Every executable must say the release's version, and the
 *    sidecars and helpers must come from the same app build.
 * 3. voltget-pack: the payload, refusing an unmapped file or a VoltGet.exe
 *    whose version resource is not the release's.
 * 4. The setup (its window is native Slint: no WebView2, no bootstrapper),
 *    with the payload. The installer's own binaries are built with the app's
 *    source-path remapping, so they carry no paths of this machine.
 * 5. Release checks, any failure refuses the build: `asInvoker` manifests;
 *    no QA sandbox build (its mark); no build-machine paths or user name in
 *    any shipped file (scripts/check-release-binaries.py's rules); every
 *    executable x64 and importing only Windows' own DLLs.
 * 6. With the release's updater key in TAURI_SIGNING_PRIVATE_KEY (and its
 *    password), Tauri's signer writes `<setup>.sig`, the minisign signature
 *    the updater checks (docs/UPDATER.md); without it the setup is not an
 *    update, and the record says so.
 *    Authenticode is separate from that and off until the owner supplies a
 *    certificate (authenticode.mjs names the variables). With one, VoltGet.exe,
 *    voltget-nm-host.exe, voltget-cli.exe and uninstall.exe are signed in
 *    step 2, before the payload records their hashes, and the setup here,
 *    before its own hash and updater signature. The media helpers are other
 *    projects' files, pinned by hash: never signed. `--require-signature`
 *    refuses to build without a certificate: for anything published.
 * 7. A build record beside the setup (`….build.json`): source commit and
 *    trees, toolchain, every staged file's SHA-256, payload, setup,
 *    uninstaller. Without `--final` it is labelled NON-FINAL
 *    INTEGRATION CANDIDATE.
 *
 * The one version authority is the root Cargo.toml (scripts/version.js keeps
 * the native app's Cargo.toml, and every other place, equal to it). A source tree with changes against its
 * commit is refused unless `--allow-dirty` (and the record lists them).
 *
 * Builds use the installer's own target dir (CARGO_TARGET_DIR, or
 * apps/installer/target) and Build Rule V2 when set by the caller.
 */

import { execFileSync } from 'node:child_process'
import { copyFileSync, existsSync, mkdirSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs'
import { basename, dirname, join, relative, resolve, sep } from 'node:path'
import { fileURLToPath } from 'node:url'
import { createHash as hash } from 'node:crypto'
import { releaseEnv } from '../../desktop/scripts/release-flags.mjs'
import { sign, signingFrom } from './authenticode.mjs'

const HERE = dirname(fileURLToPath(import.meta.url))
const INSTALLER = resolve(HERE, '..')
const REPO = resolve(INSTALLER, '..', '..')
const DESKTOP = join(REPO, 'apps', 'desktop')
const TAURI = join(DESKTOP, 'src-tauri')
const NATIVE = join(REPO, 'apps', 'slint-native')
const args = process.argv.slice(2)
const flag = (n) => args.includes(n)
const opt = (n) => (args.indexOf(n) >= 0 ? args[args.indexOf(n) + 1] : undefined)
/** The mark a QA sandbox build of the setup or uninstaller carries (main.rs). */
const QA_MARK = 'VOLTGET-QA-SANDBOX-BUILD'

function fail(m) {
  console.error(`\n  build-setup: ${m}\n`)
  process.exit(1)
}

// The updater key reaches the signer only (step 6). Taken out of this
// process's environment before anything runs, so no build script, proc
// macro or tool of the dependency graphs built below ever sees it.
const SIGNING = {}
for (const k of ['TAURI_SIGNING_PRIVATE_KEY', 'TAURI_SIGNING_PRIVATE_KEY_PASSWORD', 'TAURI_SIGNING_PRIVATE_KEY_PATH']) {
  if (process.env[k] !== undefined) SIGNING[k] = process.env[k]
  delete process.env[k]
}
// Authenticode: settled before anything is built, so a wrong setting costs no build.
let authenticode = null
try {
  authenticode = signingFrom(process.env)
} catch (e) {
  fail(e.message)
}
if (!authenticode && flag('--require-signature')) fail('--require-signature, and no certificate is configured (apps/installer/scripts/authenticode.mjs)')
const signed = {}
function signFiles(files) {
  if (!authenticode) return
  try {
    sign(authenticode, files).forEach((a, i) => (signed[basename(files[i])] = { publisher: a.publisher, thumbprint: a.thumbprint }))
  } catch (e) {
    fail(e.message)
  }
}
function run(cmd, a, cwd, env) {
  console.log(`  build-setup: ${cmd} ${a.join(' ')}`)
  // Through cmd.exe on Windows (npm and npx are .cmd files), which joins the
  // words with spaces: a path with a space in it ("My Work") must be quoted.
  const shell = process.platform === 'win32'
  const q = (s) => (shell && /[\s&()^]/.test(s) && !/^".*"$/.test(s) ? `"${s}"` : s)
  execFileSync(q(cmd), a.map(q), { cwd, stdio: 'inherit', env: env ?? process.env, shell })
}
const out_ = (cmd, a, cwd = REPO) => execFileSync(cmd, a, { cwd, encoding: 'utf8' }).trim()
const sha256 = (p) => hash('sha256').update(readFileSync(p)).digest('hex')
const ps = (script, env) => execFileSync('powershell', ['-NoProfile', '-Command', script], { encoding: 'utf8', env: { ...process.env, ...env } }).trim()

const manifest = readFileSync(join(NATIVE, 'Cargo.toml'), 'utf8')
const version = /\[package\][^[]*?\nversion\s*=\s*"([^"]+)"/s.exec(manifest)?.[1]
if (!version) fail('no version in apps/slint-native/Cargo.toml')
// Every place the version is written agrees (the workspace is the authority).
run('node', ['scripts/version.js', 'check'], REPO)
const target = resolve(process.env.CARGO_TARGET_DIR || join(INSTALLER, 'target'))
const out = resolve(opt('--out') || join(INSTALLER, 'dist'))
// What the app build takes from this machine: the media helpers it ships (a
// verified local cache, never the network) and the static libtorrent tree it
// links. Without either it is not the product.
if (!flag('--skip-app')) {
  if (!process.env.VOLTGET_MEDIA_CACHE) fail('set VOLTGET_MEDIA_CACHE to the verified media helper cache (scripts/stage-media.mjs): a release without its helpers cannot do what it offers')
  if (!process.env.VOLTGET_LIBTORRENT_ROOT) fail('set VOLTGET_LIBTORRENT_ROOT to the static libtorrent tree (docs/TORRENT.md, "Building")')
}

// ── 0. Source identity ──
// What is shipped is built from these paths; changes against the commit
// (content, not line endings) or untracked files in them are refused.
const SOURCES = ['apps/slint-native', 'apps/desktop/scripts', 'apps/installer', 'crates', 'extensions/browser', 'assets', 'scripts', 'Cargo.toml', 'Cargo.lock']
const commit = out_('git', ['rev-parse', 'HEAD'])
const changes = [
  ...out_('git', ['diff', '--name-only', 'HEAD', '--', ...SOURCES]).split('\n'),
  ...out_('git', ['ls-files', '--others', '--exclude-standard', '--', ...SOURCES]).split('\n')
].filter(Boolean)
if (changes.length && !flag('--allow-dirty')) fail(`the source differs from ${commit.slice(0, 7)}:\n    ${changes.join('\n    ')}\n  commit it, or pass --allow-dirty (recorded in the build record)`)

// Which candidate this is, in every program's ProductVersion and in About:
// several candidates of one version exist before a release.
const buildId = commit.slice(0, 8) + (changes.length ? '-dirty' : '')
process.env.VOLTGET_BUILD_ID = buildId

// ── 1. The app ──
// The sidecars first (stage-sidecars.mjs builds and verifies both from the
// workspace, release flags), then the native VoltGet.exe (release-build.mjs:
// its own target folder, paths remapped, the release-binary check), then the
// media helpers from the verified cache. Each in its own target folder.
const appTarget = resolve(process.env.VOLTGET_APP_TARGET_DIR || join(NATIVE, 'target'))
const mediaOut = join(target, 'stage', 'media-stage')
const appEnv = { ...process.env }
delete appEnv.CARGO_TARGET_DIR
if (!flag('--skip-app')) {
  const sidecarEnv = { ...appEnv }
  if (process.env.VOLTGET_SIDECAR_TARGET_DIR) sidecarEnv.CARGO_TARGET_DIR = process.env.VOLTGET_SIDECAR_TARGET_DIR
  run('node', ['apps/desktop/scripts/stage-sidecars.mjs'], REPO, sidecarEnv)
  run('node', ['apps/slint-native/scripts/release-build.mjs'], REPO, { ...appEnv, CARGO_TARGET_DIR: appTarget })
  rmSync(mediaOut, { recursive: true, force: true })
  run('node', ['scripts/stage-media.mjs', '--cache', process.env.VOLTGET_MEDIA_CACHE, '--out', mediaOut], REPO)
}
const appExe = join(appTarget, 'release', 'VoltGet.exe')
if (!existsSync(appExe)) fail(`${appExe} is missing: build the app first (without --skip-app)`)

// ── 2. Stage ──
const triple = out_('rustc', ['-vV']).split('\n').find((l) => l.startsWith('host:')).slice(5).trim()
// The installer's own release builds: the app's remapping, plus this target
// folder (outside the checkout) as `target\`.
const buildEnv = releaseEnv({ ...process.env, CARGO_TARGET_DIR: target })
const withSep = (d) => (d.endsWith(sep) ? d : d + sep)
buildEnv.CARGO_ENCODED_RUSTFLAGS = [buildEnv.CARGO_ENCODED_RUSTFLAGS, `--remap-path-prefix=${withSep(target)}=target${sep}`].filter(Boolean).join('\x1f')
run('cargo', ['build', '--release', '-p', 'voltget-uninstall', '-p', 'voltget-installer', '--bin', 'uninstall', '--bin', 'voltget-pack'], INSTALLER, buildEnv)
const stage = join(target, 'stage', version)
rmSync(stage, { recursive: true, force: true })
mkdirSync(stage, { recursive: true })
copyFileSync(appExe, join(stage, 'VoltGet.exe'))
for (const name of ['voltget-nm-host', 'voltget-cli']) {
  const src = join(TAURI, 'binaries', `${name}-${triple}.exe`)
  if (!existsSync(src)) fail(`${src} is missing (the app build stages it)`)
  // Built in the same run as VoltGet.exe, just before it: never newer than
  // it and not hours older.
  const lag = (statSync(appExe).mtimeMs - statSync(src).mtimeMs) / 1000
  if (lag < -5 || lag > 6 * 3600) fail(`${src} is not from the build that made VoltGet.exe (${Math.round(lag)} s apart): rebuild the app`)
  copyFileSync(src, join(stage, `${name}.exe`))
}
// The extension as committed: never an untracked or ignored file of this checkout.
for (const f of out_('git', ['ls-files', '--', 'extensions/browser']).split('\n').filter(Boolean)) {
  const to = join(stage, 'extension', ...relative('extensions/browser', f).split('/'))
  mkdirSync(dirname(to), { recursive: true })
  copyFileSync(join(REPO, f), to)
}
// Its icons are generated, not committed (.gitignore): placed from the
// committed brand pack exactly as scripts/make-icons.js places them.
const extensionIcons = [...readFileSync(join(REPO, 'scripts', 'make-icons.js'), 'utf8').matchAll(/\['([^']+)',\s*'extensions\/browser\/icons\/([^']+)'\]/g)].map((m) => [m[1], m[2]])
if (!extensionIcons.length) fail('scripts/make-icons.js places no extension icons')
const brand = new Set(out_('git', ['ls-files', '--', 'assets/brand']).split('\n').filter(Boolean))
for (const [from, to] of extensionIcons) {
  if (!brand.has(`assets/brand/${from}`)) fail(`assets/brand/${from} is not a committed brand file`)
  mkdirSync(join(stage, 'extension', 'icons'), { recursive: true })
  copyFileSync(join(REPO, 'assets', 'brand', from), join(stage, 'extension', 'icons', to))
}
const extManifest = JSON.parse(readFileSync(join(stage, 'extension', 'manifest.json'), 'utf8'))
const iconRefs = [...Object.values(extManifest.icons ?? {}), ...Object.values(extManifest.action?.default_icon ?? {})]
for (const ref of iconRefs) if (!existsSync(join(stage, 'extension', ...ref.split('/')))) fail(`the extension's manifest names ${ref}, which is not staged`)
// The media helpers, as step 1 staged them (stage-media.mjs): every pinned
// file of scripts/media-bundle.json, the pinned build, with the licences,
// notice and manifest stage-media writes; nothing else.
const mediaStage = join(mediaOut, 'media')
if (!existsSync(join(mediaStage, 'manifest.json'))) fail(`${mediaStage} is missing: step 1 stages it (VOLTGET_MEDIA_CACHE)`)
const mediaLag = (statSync(join(mediaStage, 'manifest.json')).mtimeMs - statSync(appExe).mtimeMs) / 1000
if (mediaLag < -5 || mediaLag > 6 * 3600) fail(`${mediaStage} is not from the run that made VoltGet.exe (${Math.round(mediaLag)} s apart): rebuild the app`)
const pins = JSON.parse(readFileSync(join(REPO, 'scripts', 'media-bundle.json'), 'utf8'))
const pinned = new Map(pins.tools.flatMap((t) => t.files.map((f) => [`${t.id}/${f.name}`, f.sha256])))
const mediaFiles = listFiles(mediaStage)
for (const rel of pinned.keys()) if (!mediaFiles.includes(rel)) fail(`media/${rel} is missing from the staged helpers`)
for (const rel of mediaFiles) {
  const src = join(mediaStage, ...rel.split('/'))
  if (pinned.has(rel)) {
    if (sha256(src) !== pinned.get(rel)) fail(`media/${rel} is not the pinned build`)
  } else if (!(rel.startsWith('LICENSES/') || rel === 'NOTICE.txt' || rel === 'manifest.json')) {
    fail(`media/${rel} is not a pinned helper, licence or notice`)
  }
  const to = join(stage, 'media', ...rel.split('/'))
  mkdirSync(dirname(to), { recursive: true })
  copyFileSync(src, to)
}
// The native build's third-party notices, as committed, and current for this
// build's dependency graph (the WebView2 build's list does not describe it).
run('node', ['scripts/third-party-notices.mjs', '--app', 'native', '--check'], REPO)
copyFileSync(join(NATIVE, 'legal', 'THIRD-PARTY-NOTICES.txt'), join(stage, 'THIRD-PARTY-NOTICES.txt'))
// The toast's icon (the AppUserModelId's IconUri): the brand's 256 px render.
copyFileSync(join(REPO, 'assets', 'brand', 'icon-256.png'), join(stage, 'notification-icon.png'))
copyFileSync(join(target, 'release', 'uninstall.exe'), join(stage, 'uninstall.exe'))
const exeVersions = JSON.parse(
  ps("Get-ChildItem -LiteralPath $env:VG_STAGE -Filter *.exe | ForEach-Object { [pscustomobject]@{ n = $_.Name; v = $_.VersionInfo.FileVersion; p = $_.VersionInfo.ProductVersion } } | ConvertTo-Json -Compress", { VG_STAGE: stage })
)
// Round 97 (I6): the whole version, not a prefix: `1.0.10.0` is not `1.0.1`.
const coreVersion = version.split('-')[0]
for (const { n, v, p } of [].concat(exeVersions)) {
  // Built by this run, from this commit: not a leftover of another candidate.
  if (String(p) !== `${version} (build ${buildId})`) fail(`${n} says it is ${p}, this build is ${version} (build ${buildId})`)
  if (String(v) !== coreVersion && String(v) !== `${coreVersion}.0`) fail(`${n} says version ${v}, the release is ${version}`)
}

// VoltGet's own programs, before the payload takes their hashes.
signFiles([].concat(exeVersions).map(({ n }) => join(stage, n)))

// ── 3. Payload ──
const payload = join(target, 'stage', `payload-${version}.bin`)
run(join(target, 'release', 'voltget-pack.exe'), ['--input', stage, '--version', version, '--out', payload], INSTALLER)

// ── 4. Setup ──
// The window is native (Slint, ui/setup.slint): no WebView2 runtime, no
// bootstrapper is shipped or needed.
run('cargo', ['build', '--release', '-p', 'voltget-setup'], INSTALLER, { ...buildEnv, VOLTGET_SETUP_PAYLOAD: payload })
const setupBuilt = join(target, 'release', 'VoltGet-Setup.exe')

// ── 5. Release checks ──
// Both programs must start as the user who runs them: the updater starts the
// setup with CreateProcess, which a requireAdministrator manifest refuses.
for (const exe of [setupBuilt, join(stage, 'uninstall.exe')]) {
  const bytes = readFileSync(exe)
  if (!bytes.toString('latin1').includes('requestedExecutionLevel level="asInvoker"')) fail(`${exe} does not declare asInvoker`)
  if (bytes.includes(Buffer.from(QA_MARK))) fail(`${exe} is a QA sandbox build: never shipped`)
}
const shipped = [...[].concat(exeVersions).map(({ n }) => join(stage, n)), join(stage, 'notification-icon.png'), setupBuilt]
run('python', [join(HERE, 'check-setup-binaries.py'), ...shipped], REPO)
const dumpbin = process.env.VOLTGET_DUMPBIN || findDumpbin()
if (!dumpbin) fail('dumpbin.exe not found (Visual Studio Build Tools); set VOLTGET_DUMPBIN')
const system32 = join(process.env.SystemRoot || 'C:\\Windows', 'System32')
const imports = {}
for (const exe of shipped.filter((p) => p.endsWith('.exe'))) {
  const text = out_(dumpbin, ['/nologo', '/headers', '/dependents', exe])
  if (!/machine \(x64\)/.test(text)) fail(`${exe} is not an x64 executable`)
  const dlls = [...text.matchAll(/^\s+(\S+\.dll)\s*$/gim)].map((m) => m[1])
  const foreign = dlls.filter((d) => !/^(api|ext)-ms-/i.test(d) && !existsSync(join(system32, d)))
  if (foreign.length) fail(`${exe} needs DLLs Windows does not provide: ${foreign.join(', ')}`)
  imports[relative(target, exe)] = dlls
}

// ── 6. Output and the updater's signature ──
mkdirSync(out, { recursive: true })
const name = `VoltGet_${version}_x64-setup.exe`
const setup = join(out, name)
copyFileSync(setupBuilt, setup)
signFiles([setup])
const sha = sha256(setup)
writeFileSync(`${setup}.sha256`, `${sha}  ${name}\n`)
rmSync(`${setup}.sig`, { force: true })
let updaterSignature = 'NOT SIGNED: no TAURI_SIGNING_PRIVATE_KEY (this setup is not an update)'
if (SIGNING.TAURI_SIGNING_PRIVATE_KEY || SIGNING.TAURI_SIGNING_PRIVATE_KEY_PATH) {
  // The signer is the Tauri CLI pinned by apps/desktop's lockfile (its minisign
  // format is what the updater verifies, crates/voltget-update/src/verify.rs):
  // never a package npx would fetch with the key in its environment, and
  // only the version the lockfile names.
  const cliPkg = join(DESKTOP, 'node_modules', '@tauri-apps', 'cli', 'package.json')
  if (!existsSync(cliPkg)) fail('the pinned Tauri signer is not installed: run `npm ci` in apps/desktop first')
  const pinnedCli = JSON.parse(readFileSync(join(DESKTOP, 'package-lock.json'), 'utf8')).packages?.['node_modules/@tauri-apps/cli']?.version
  const installedCli = JSON.parse(readFileSync(cliPkg, 'utf8')).version
  if (!pinnedCli || installedCli !== pinnedCli) fail(`the installed Tauri signer is ${installedCli}, the lockfile pins ${pinnedCli}: run \`npm ci\` in apps/desktop`)
  run('npx', ['--no-install', 'tauri', 'signer', 'sign', setup], DESKTOP, { ...appEnv, ...SIGNING })
  if (!existsSync(`${setup}.sig`)) fail(`the signer wrote no ${setup}.sig`)
  if (sha256(setup) !== sha) fail('the setup changed while it was signed')
  updaterSignature = { file: `${name}.sig`, sha256: sha256(`${setup}.sig`) }
}

// ── 7. Record ──
const file = (p) => ({ size: statSync(p).size, sha256: sha256(p) })
const tree = (p) => out_('git', ['rev-parse', `HEAD:${p}`])
const record = {
  label: flag('--final') ? 'V1.0.0 FINAL' : 'NON-FINAL INTEGRATION CANDIDATE',
  version,
  build_id: buildId,
  built: new Date().toISOString(),
  source: {
    commit,
    branch: out_('git', ['rev-parse', '--abbrev-ref', 'HEAD']),
    trees: Object.fromEntries(['apps/slint-native', 'apps/installer', 'crates', 'extensions/browser'].map((p) => [p, tree(p)])),
    changes_against_commit: changes
  },
  toolchain: { rustc: out_('rustc', ['-V']), host: triple, cargo: out_('cargo', ['-V']), node: process.version },
  app_build: 'apps/slint-native/scripts/release-build.mjs (cargo build --release, paths remapped, check-release-binaries.py); sidecars by apps/desktop/scripts/stage-sidecars.mjs; libtorrent linked statically from VOLTGET_LIBTORRENT_ROOT; media helpers staged from VOLTGET_MEDIA_CACHE',
  media: JSON.parse(readFileSync(join(stage, 'media', 'manifest.json'), 'utf8')).tools.map(({ id, version: v }) => ({ id, version: v })),
  authenticode: authenticode ? signed : 'NOT SIGNED: no certificate configured (Windows SmartScreen warns)',
  updater_signature: updaterSignature,
  native_imports: imports,
  stage: Object.fromEntries(listFiles(stage).map((f) => [f, file(join(stage, ...f.split('/')))])),
  // names, not paths: this record is released beside the setup
  payload: { file: basename(payload), ...file(payload) },
  setup: { file: name, ...file(setup) },
  uninstaller: file(join(stage, 'uninstall.exe'))
}
writeFileSync(join(out, `VoltGet_${version}_x64-setup.build.json`), JSON.stringify(record, null, 2) + '\n')
const mb = (p) => (statSync(p).size / 1048576).toFixed(2)
console.log(`\n  build-setup: ${record.label}\n    ${setup}\n    ${mb(setup)} MB (payload ${mb(payload)} MB), sha256 ${sha}\n    commit ${commit}\n`)

/**
 * Every file under `dir`, as sorted `/` paths relative to it. Round 97 (I6):
 * read from the file system, not from `cmd dir`, whose output is in the
 * console's code page and mangled a non-ASCII folder name into `../..`.
 */
function listFiles(dir) {
  const out = []
  const walk = (d) => {
    for (const e of readdirSync(d, { withFileTypes: true })) {
      const p = join(d, e.name)
      if (e.isDirectory()) walk(p)
      else out.push(relative(dir, p).split(sep).join('/'))
    }
  }
  walk(dir)
  return out.sort()
}

function findDumpbin() {
  try {
    const vs = out_(join(process.env['ProgramFiles(x86)'] || '', 'Microsoft Visual Studio', 'Installer', 'vswhere.exe'), ['-latest', '-products', '*', '-property', 'installationPath'])
    const msvc = join(vs, 'VC', 'Tools', 'MSVC')
    const ver = execFileSync('cmd', ['/d', '/c', 'dir', '/b', '/o-n', msvc], { encoding: 'utf8' }).split(/\r?\n/).filter(Boolean)[0]
    const p = join(msvc, ver, 'bin', 'Hostx64', 'x64', 'dumpbin.exe')
    return existsSync(p) ? p : undefined
  } catch {
    return undefined
  }
}
