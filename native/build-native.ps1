# SPDX-License-Identifier: AGPL-3.0-only
# Builds VoltGet's native dependencies (libtorrent 2.1.2, OpenSSL 3.6.5, Boost 1.92.0) from the pinned manifest in
# this folder, with the overlay triplet `x64-windows-static-rel`: static libraries and the static C/C++ runtime,
# release only. VoltGet links the runtime statically everywhere (.cargo/config.toml), so VoltGet.exe needs no
# Visual C++ Redistributable: libtorrent built against the DLL runtime made it import MSVCP140.dll (S8).
#
#   pwsh native/build-native.ps1 [-Vcpkg <vcpkg root at the pinned commit>] [-Cache <binary cache dir>]
#
# The result is native/vcpkg_installed/x64-windows-static-rel, which voltget-torrent-lt's build.rs finds by itself
# (or set VOLTGET_LIBTORRENT_ROOT to another tree built the same way). A cold build takes about 11 minutes; with a
# warm binary cache, about a minute. Nothing here is downloaded at VoltGet's build time: only by this script.
param(
    [string] $Vcpkg = $env:VCPKG_ROOT,
    [string] $Cache = (Join-Path $PSScriptRoot 'vcpkg-cache')
)
$ErrorActionPreference = 'Stop'
$pinned = 'c72a20fe8c964763f33e833e6d9f6cc058fc5936'
if (-not $Vcpkg) { throw 'Pass -Vcpkg <root> or set VCPKG_ROOT (a clone of microsoft/vcpkg at the pinned commit).' }
$head = (git -C $Vcpkg rev-parse HEAD).Trim()
if ($head -ne $pinned) {
    throw "vcpkg at $Vcpkg is at $head; check out $pinned (git -C `"$Vcpkg`" checkout $pinned) so every build gets the same ports."
}
New-Item -ItemType Directory -Force -Path $Cache | Out-Null
$env:VCPKG_BINARY_SOURCES = "clear;files,$Cache,readwrite"
$env:VCPKG_DISABLE_METRICS = '1'
if (-not $env:VCPKG_MAX_CONCURRENCY) { $env:VCPKG_MAX_CONCURRENCY = '2' }
# Paths computed first: `--opt=(expr)` is not expanded by Windows PowerShell 5.1.
$installRoot = Join-Path $PSScriptRoot 'vcpkg_installed'
$triplets = Join-Path $PSScriptRoot 'triplets'
# libtorrent from the pinned port plus VoltGet's patch (ports/libtorrent; docs/TORRENT.md, "libtorrent patch").
$ports = Join-Path $PSScriptRoot 'ports'
# vcpkg's own working folders beside this one, never inside the vcpkg checkout.
$work = if ($env:VOLTGET_NATIVE_WORK) { $env:VOLTGET_NATIVE_WORK } else { Join-Path $PSScriptRoot 'vcpkg-work' }
& (Join-Path $Vcpkg 'vcpkg.exe') install `
    "--x-manifest-root=$PSScriptRoot" `
    "--x-install-root=$installRoot" `
    "--overlay-triplets=$triplets" `
    "--overlay-ports=$ports" `
    "--downloads-root=$(Join-Path $work 'downloads')" `
    "--x-buildtrees-root=$(Join-Path $work 'buildtrees')" `
    "--x-packages-root=$(Join-Path $work 'packages')" `
    --triplet=x64-windows-static-rel `
    --clean-after-build
if ($LASTEXITCODE -ne 0) { throw "vcpkg failed ($LASTEXITCODE)" }
$root = Join-Path $PSScriptRoot 'vcpkg_installed\x64-windows-static-rel'
# A record of exactly what was built, for the release notes.
Get-ChildItem (Join-Path $root 'lib') -Filter *.lib | Sort-Object Name | ForEach-Object {
    '{0}  {1}' -f (Get-FileHash $_.FullName -Algorithm SHA256).Hash.ToLower(), $_.Name
} | Set-Content -Encoding utf8 (Join-Path $PSScriptRoot 'native-libs.sha256')
"native dependencies ready in $root"
