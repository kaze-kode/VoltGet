# SPDX-License-Identifier: AGPL-3.0-only
<#
.SYNOPSIS
  VoltGet Setup's install, upgrade and uninstall checks, for a clean Windows.

.DESCRIPTION
  Run on the test machine only, never on a PC whose VoltGet you use: it installs and removes the real program there.
  Writes evidence\<scenario>-<time>\result.json (and the setup's log) beside this script. Sends nothing anywhere.

.EXAMPLE
  powershell -ExecutionPolicy Bypass -File clean-windows-validate.ps1 -Scenario install-user -Setup .\VoltGet-Setup.exe
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [ValidateSet('install-user', 'verify-user', 'upgrade', 'upgrade-running', 'uninstall-user', 'install-machine', 'verify-machine', 'uninstall-machine')]
    [string]$Scenario,
    [string]$Setup,
    [string]$OlderSetup,
    [int]$LaunchSeconds = 8
)

Set-StrictMode -Version 2
$ErrorActionPreference = 'Stop'

$UninstallKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\VoltGet'
$DataDir = Join-Path $env:APPDATA 'com.voltget.desktop'
$Exit = @{ OK = 0; FAILED = 1; USAGE = 2; DECLINED = 3; CONFLICT = 4; IN_USE = 5 }

$stamp = Get-Date -Format 'yyyyMMdd-HHmmss'
$Evidence = Join-Path $PSScriptRoot "evidence\$Scenario-$stamp"
New-Item -ItemType Directory -Force -Path $Evidence | Out-Null
$checks = New-Object System.Collections.ArrayList

function Check([string]$Name, [bool]$Ok, [string]$Detail = '') {
    [void]$checks.Add([pscustomobject]@{ check = $Name; pass = $Ok; detail = $Detail })
    $mark = if ($Ok) { 'PASS' } else { 'FAIL' }
    Write-Host ("{0}  {1}  {2}" -f $mark, $Name, $Detail)
}

function Need-Setup([string]$Path) {
    if (-not $Path -or -not (Test-Path -LiteralPath $Path)) { throw "This scenario needs an existing setup: -Setup or -OlderSetup." }
    (Resolve-Path -LiteralPath $Path).Path
}

function Run-Setup([string]$Path, [string[]]$Arguments) {
    $p = Start-Process -FilePath $Path -ArgumentList $Arguments -PassThru -Wait
    $p.ExitCode
}

function Entry([string]$Hive) {
    $key = "${Hive}:\$UninstallKey"
    if (Test-Path -LiteralPath $key) { Get-ItemProperty -LiteralPath $key } else { $null }
}

function Install-Dir($entry) {
    if (-not $entry) { return $null }
    $names = $entry.PSObject.Properties.Name
    if ($names -contains 'InstallLocation' -and $entry.InstallLocation) { return $entry.InstallLocation.Trim('"') }
    Split-Path -Parent ($entry.UninstallString -replace '^"([^"]+)".*$', '$1')
}

function Uninstaller($entry) {
    $entry.UninstallString -replace '^"([^"]+)".*$', '$1'
}

function File-Version([string]$Path) {
    # ProductVersion also names the build ("1.0.0 (build 1a2b3c4d)").
    (Get-Item -LiteralPath $Path).VersionInfo.FileVersion
}

function Running-App { @(Get-Process -Name 'VoltGet' -ErrorAction SilentlyContinue) }

function Stop-App {
    foreach ($p in Running-App) {
        [void]$p.CloseMainWindow()
        if (-not $p.WaitForExit(5000)) { Stop-Process -Id $p.Id -Force }
    }
}

# The installed program, and the native app's promises: no WebView2, starts.
function Verify-Installed([string]$Hive, [string]$Label) {
    $e = Entry $Hive
    Check "$Label uninstall entry" ($null -ne $e)
    if (-not $e) { return }
    $dir = Install-Dir $e
    Check "$Label install folder" ($dir -and (Test-Path -LiteralPath $dir)) "$dir"
    $exe = Join-Path $dir 'VoltGet.exe'
    Check 'VoltGet.exe present' (Test-Path -LiteralPath $exe)
    Check 'uninstall.exe present' (Test-Path -LiteralPath (Join-Path $dir 'uninstall.exe'))
    if (-not (Test-Path -LiteralPath $exe)) { return }
    Check 'version recorded' ($e.DisplayVersion -eq (File-Version $exe)) "entry $($e.DisplayVersion), exe $(File-Version $exe)"
    $menu = if ($Hive -eq 'HKLM') { [Environment]::GetFolderPath('CommonPrograms') } else { [Environment]::GetFolderPath('Programs') }
    Check 'Start Menu shortcut' (Test-Path -LiteralPath (Join-Path $menu 'VoltGet.lnk')) $menu

    Stop-App
    $p = Start-Process -FilePath $exe -PassThru
    Start-Sleep -Seconds $LaunchSeconds
    Check 'app is running after launch' (-not $p.HasExited)
    if (-not $p.HasExited) {
        $mods = @($p.Modules | ForEach-Object { $_.ModuleName })
        Check 'no WebView2 module' (-not ($mods -match 'WebView2')) "$($mods.Count) modules"
        $kids = @(Get-CimInstance Win32_Process -Filter "ParentProcessId=$($p.Id)" | ForEach-Object { $_.Name })
        Check 'no msedgewebview2 child' (-not ($kids -contains 'msedgewebview2.exe')) ($kids -join ',')
    }
    Stop-App
    Check 'data folder made for this user' (Test-Path -LiteralPath $DataDir) $DataDir
}

function Verify-Removed([string]$Hive, [string]$Dir, [bool]$HadData) {
    Check 'uninstall entry gone' ($null -eq (Entry $Hive))
    Check 'program folder gone' (-not (Test-Path -LiteralPath (Join-Path $Dir 'VoltGet.exe'))) $Dir
    $menu = if ($Hive -eq 'HKLM') { [Environment]::GetFolderPath('CommonPrograms') } else { [Environment]::GetFolderPath('Programs') }
    Check 'Start Menu shortcut gone' (-not (Test-Path -LiteralPath (Join-Path $menu 'VoltGet.lnk')))
    if ($HadData) { Check 'user data kept' (Test-Path -LiteralPath $DataDir) $DataDir }
}

function Save-State([string]$Name) {
    if (Test-Path -LiteralPath $DataDir) {
        Get-ChildItem -LiteralPath $DataDir -Recurse -File -ErrorAction SilentlyContinue |
            Select-Object FullName, Length, LastWriteTimeUtc | Export-Csv -NoTypeInformation -Path (Join-Path $Evidence "$Name-data-files.csv")
    }
}

switch ($Scenario) {
    'install-user' {
        $s = Need-Setup $Setup
        Check 'not installed before' (($null -eq (Entry 'HKCU')) -and ($null -eq (Entry 'HKLM')))
        Check 'no data folder before (a clean machine)' (-not (Test-Path -LiteralPath $DataDir)) $DataDir
        $code = Run-Setup $s @('/S', '/CURRENTUSER')
        Check 'setup exit code' ($code -eq $Exit.OK) "$code"
        Verify-Installed 'HKCU' 'Just me'
    }
    'verify-user' { Verify-Installed 'HKCU' 'Just me' }
    'upgrade' {
        $new = Need-Setup $Setup
        if ($OlderSetup) {
            $old = Need-Setup $OlderSetup
            $code = Run-Setup $old @('/S', '/CURRENTUSER')
            Check 'older setup exit code' ($code -eq $Exit.OK) "$code"
            Verify-Installed 'HKCU' 'older'
        }
        $before = Entry 'HKCU'
        if (-not $before) { throw 'Nothing to upgrade: install first, or pass -OlderSetup.' }
        $dir = Install-Dir $before
        Save-State 'before'
        $code = Run-Setup $new @('/S', '/UPDATE')
        Check 'upgrade exit code' ($code -eq $Exit.OK) "$code"
        Save-State 'after'
        $after = Entry 'HKCU'
        Check 'folder kept' ($after -and ((Install-Dir $after) -eq $dir)) "$dir"
        Verify-Installed 'HKCU' 'upgraded'
    }
    'upgrade-running' {
        $s = Need-Setup $Setup
        $e = Entry 'HKCU'
        if (-not $e) { throw 'Nothing installed: run install-user first.' }
        $exe = Join-Path (Install-Dir $e) 'VoltGet.exe'
        $before = (Get-FileHash -LiteralPath $exe).Hash
        $p = Start-Process -FilePath $exe -PassThru
        Start-Sleep -Seconds $LaunchSeconds
        $code = Run-Setup $s @('/S', '/UPDATE')
        Check 'refused while running' ($code -eq $Exit.IN_USE) "$code"
        Check 'program unchanged' ((Get-FileHash -LiteralPath $exe).Hash -eq $before)
        Stop-App
    }
    'uninstall-user' {
        $e = Entry 'HKCU'
        if (-not $e) { throw 'Nothing installed for this user.' }
        $dir = Install-Dir $e
        $hadData = Test-Path -LiteralPath $DataDir
        Stop-App
        $code = Run-Setup (Uninstaller $e) @('/S')
        Check 'uninstall exit code' ($code -eq 0) "$code"
        Start-Sleep -Seconds 3
        Verify-Removed 'HKCU' $dir $hadData
    }
    'install-machine' {
        $s = Need-Setup $Setup
        Write-Host 'Windows will ask for approval. Approve it, or decline to test the declined path.'
        $code = Run-Setup $s @('/S', '/ALLUSERS')
        if ($code -eq $Exit.DECLINED) {
            Check 'declined: exit code' $true "$code"
            Check 'declined: nothing installed' ($null -eq (Entry 'HKLM'))
        } else {
            Check 'setup exit code' ($code -eq $Exit.OK) "$code"
            Verify-Installed 'HKLM' 'All users'
        }
    }
    'verify-machine' { Verify-Installed 'HKLM' 'All users' }
    'uninstall-machine' {
        $e = Entry 'HKLM'
        if (-not $e) { throw 'No all-users install.' }
        $dir = Install-Dir $e
        $hadData = Test-Path -LiteralPath $DataDir
        Stop-App
        $code = Run-Setup (Uninstaller $e) @('/S')
        Check 'uninstall exit code' ($code -eq 0) "$code"
        Start-Sleep -Seconds 3
        Verify-Removed 'HKLM' $dir $hadData
    }
}

$os = Get-CimInstance Win32_OperatingSystem
$setupHash = if ($Setup -and (Test-Path -LiteralPath $Setup)) { (Get-FileHash -LiteralPath $Setup -Algorithm SHA256).Hash } else { $null }
$failed = @($checks | Where-Object { -not $_.pass }).Count
[pscustomobject]@{
    scenario = $Scenario
    when = (Get-Date).ToString('o')
    windows = "$($os.Caption) $($os.Version)"
    setup_sha256 = $setupHash
    passed = $checks.Count - $failed
    failed = $failed
    checks = $checks
} | ConvertTo-Json -Depth 4 | Set-Content -Encoding UTF8 -Path (Join-Path $Evidence 'result.json')
Write-Host ("{0}: {1} passed, {2} failed. Evidence: {3}" -f $Scenario, ($checks.Count - $failed), $failed, $Evidence)
if ($failed -gt 0) { exit 1 }
