# SPDX-License-Identifier: AGPL-3.0-only
# N-DISK-02 / N-DISK-03 on a real small volume (Phase N, N5). OWNER-RUN:
# needs an elevated PowerShell (diskpart attaches the VHDX).
#
# Creates a small expandable VHDX, attaches it, makes one NTFS partition with
# a free drive letter, runs the ignored disk_faults test with its destination
# on that volume (VOLTGET_TEST_SMALL_VOLUME), then detaches and deletes the
# VHDX whatever the test did.
#
#   powershell -ExecutionPolicy Bypass -File test-support\app-qa\disk-full.ps1 `
#       [-SizeMB 64] [-Work D:\VoltGet-disk-full] [-TargetDir <CARGO_TARGET_DIR>]
#
# The test: crates/voltget-app-api/tests/disk_faults.rs
#   a_volume_filled_mid_download_keeps_the_reserved_file_and_refuses_the_next_one
# Run from the repository root. The cargo output is saved beside the VHDX
# (disk-full-test.log) and copied to the console.
param(
    [int]$SizeMB = 64,
    [string]$Work = (Join-Path $env:TEMP "VoltGet-disk-full"),
    [string]$TargetDir = $env:CARGO_TARGET_DIR
)
$ErrorActionPreference = 'Stop'

$admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $admin) { throw "disk-full.ps1 needs an elevated PowerShell (diskpart attaches the VHDX)." }
if (-not (Test-Path Cargo.toml)) { throw "run from the repository root" }

# A drive letter nothing uses, from Z down.
$used = (Get-PSDrive -PSProvider FileSystem).Name
$letter = ('Z','Y','X','W','V','U','T','S','R','Q','P','O','N','M') | Where-Object { $used -notcontains $_ } | Select-Object -First 1
if (-not $letter) { throw "no free drive letter" }

New-Item -ItemType Directory -Force $Work | Out-Null
$vhdx = Join-Path $Work "voltget-small.vhdx"
if (Test-Path $vhdx) { throw "$vhdx already exists; remove it (detach it first if attached)" }
$log = Join-Path $Work "disk-full-test.log"

function Invoke-DiskPart([string[]]$lines) {
    $script = Join-Path $Work "diskpart.txt"
    Set-Content -Path $script -Value $lines -Encoding ascii
    $out = & diskpart /s $script
    $code = $LASTEXITCODE
    Remove-Item $script -Force
    $out | ForEach-Object { Write-Host "  diskpart: $_" }
    if ($code -ne 0) { throw "diskpart failed ($code)" }
}

$attached = $false
try {
    Invoke-DiskPart @(
        "create vdisk file=`"$vhdx`" maximum=$SizeMB type=expandable",
        "select vdisk file=`"$vhdx`"",
        "attach vdisk",
        "create partition primary",
        "format fs=ntfs quick label=VGSMALL",
        "assign letter=$letter"
    )
    $attached = $true
    $vol = "${letter}:\"
    Write-Host "small volume at $vol ($SizeMB MB)"

    $env:VOLTGET_TEST_SMALL_VOLUME = $vol
    if ($TargetDir) { $env:CARGO_TARGET_DIR = $TargetDir }
    $env:CARGO_INCREMENTAL = '0'
    & cargo test -j 2 -p voltget-app-api --test disk_faults `
        a_volume_filled_mid_download_keeps_the_reserved_file_and_refuses_the_next_one `
        -- --ignored --nocapture 2>&1 | Tee-Object -FilePath $log
    $testCode = $LASTEXITCODE
    Write-Host "test exit code $testCode; log at $log"
}
finally {
    Remove-Item Env:VOLTGET_TEST_SMALL_VOLUME -ErrorAction SilentlyContinue
    if ($attached -or (Test-Path $vhdx)) {
        try { Invoke-DiskPart @("select vdisk file=`"$vhdx`"", "detach vdisk") } catch { Write-Warning "detach: $_" }
    }
    if (Test-Path $vhdx) { Remove-Item $vhdx -Force }
}
exit $testCode
