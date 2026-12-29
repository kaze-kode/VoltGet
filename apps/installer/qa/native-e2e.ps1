# SPDX-License-Identifier: AGPL-3.0-only
<#
  The native (Slint) setup window, end to end, in a sandbox, driven through UI Automation.

    powershell -NoProfile -ExecutionPolicy Bypass -File apps/installer/qa/native-e2e.ps1 [-Target <dir>] [-Shots <dir>]
                [-Only keyboard,languages,folder,cancel,failure,declined,inuse,interrupted,uninstall,silent,update,launch] [-Out <result.json>]

  Replaces the WebView2-era drivers (sandbox-e2e.mjs, real-payload-e2e.mjs, ui-states.mjs, assemble-ui.mjs), which
  drove the old page over its DevTools port. Needs the QA builds (target dir: -Target, CARGO_TARGET_DIR or
  apps/installer/target):
    cargo build -p voltget-setup --features sandbox
    cargo build -p voltget-installer --bins            (voltget-pack, qa-marker)
    cargo build -p voltget-uninstall --features sandbox (for the uninstall scenario)

  Isolation. Every folder the setup writes is under a scratch root (-WorkRoot, default <target>\native-e2e;
  not %TEMP%, see the parameter), both registry hives are under
  HKCU\Software\VoltGet-InstallerTest\setup-qa, and the All users helper starts without UAC (the sandbox build).
  This PC's VoltGet, Start menu, browsers and Windows keys are not touched. Nothing is sent to the desktop:
  controls are driven by UI Automation patterns (Invoke, Toggle, SelectionItem, Value) and keys are posted window
  messages to the setup window only (WM_NCACTIVATE and WM_SETFOCUS, which winit takes as "active and focused", then
  WM_KEYDOWN/WM_KEYUP; never SendInput), so the window never needs the foreground. The setup's own profile and temp
  folders (its log, its leftover cleanup) are redirected into the sandbox too. A sampler notes real keyboard or mouse input during the run (GetLastInputInfo, read only):
  a run with input in it is marked, because a click on the setup window could have changed a step.

  Scenarios: keyboard (every screen without a mouse), languages (Persian and Arabic right to left, the LCID
  recorded, All users through the helper), folder validation, progress and cancel (Close, Keep installing,
  Escape, Stop and undo, everything removed), failure (an upgrade rolled back), UAC declined, VoltGet in use,
  an install cut off and run again, an uninstaller on another drive than the temp folder, silent, the updater's passive run, launch as the user. Exit 0 when every check passes.
#>
[CmdletBinding()]
param(
  [string] $Target = $(if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $PSScriptRoot '..\target' }),
  [string] $Shots = '',
  [string[]] $Only = @(),
  [string] $Out = '',
  [switch] $Keep,
  # where the sandboxes go: not %TEMP%, where Defender's machine-learning check takes a setup writing
  # VoltGet.exe for a dropper (Trojan:Win32/Bearfoos.A!ml, 2026-11-04) and quarantines it mid-install
  [string] $WorkRoot = ''
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2
$Only = @($Only | ForEach-Object { $_ -split ',' } | Where-Object { $_ })   # -File passes 'a,b' as one string

$Installer = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$Setup = Join-Path $Target 'debug\VoltGet-Setup.exe'
$Pack = Join-Path $Target 'debug\voltget-pack.exe'
$Marker = Join-Path $Target 'debug\qa-marker.exe'
foreach ($f in $Setup, $Pack) { if (-not (Test-Path $f)) { throw "$f is missing: build the QA binaries first" } }
$Locales = Join-Path $Installer 'setup\ui\locales'
$RegKey = 'Software\VoltGet-InstallerTest\setup-qa'
$Uninst = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\VoltGet'
if (-not $WorkRoot) { $WorkRoot = Join-Path $Target 'native-e2e' }
$Work = Join-Path $WorkRoot "voltget-native-e2e-$PID"
if ($Shots) { New-Item -ItemType Directory -Force $Shots | Out-Null }

Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, System.Drawing
Add-Type -ReferencedAssemblies System.Drawing @'
using System; using System.Drawing; using System.Runtime.InteropServices;
public static class NE {
  [DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] public static extern uint MapVirtualKeyW(uint c, uint t);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  [StructLayout(LayoutKind.Sequential)] public struct LII { public uint cbSize; public uint dwTime; }
  [DllImport("user32.dll")] static extern bool GetLastInputInfo(ref LII l);
  public static uint LastInput() { var l = new LII(); l.cbSize = 8; GetLastInputInfo(ref l); return l.dwTime; }
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
  [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] static extern bool PrintWindow(IntPtr h, IntPtr dc, uint f);
  public static void Shot(IntPtr h, string path) {
    RECT r; GetWindowRect(h, out r);
    using (var b = new Bitmap(r.R - r.L, r.B - r.T)) {
      using (var g = Graphics.FromImage(b)) { var dc = g.GetHdc(); PrintWindow(h, dc, 2); g.ReleaseHdc(dc); }
      b.Save(path, System.Drawing.Imaging.ImageFormat.Png); } }
}
'@
$AE = [System.Windows.Automation.AutomationElement]
$TS = [System.Windows.Automation.TreeScope]
$CT = [System.Windows.Automation.ControlType]
$P = @{ Invoke = [System.Windows.Automation.InvokePattern]::Pattern; Toggle = [System.Windows.Automation.TogglePattern]::Pattern
        Select = [System.Windows.Automation.SelectionItemPattern]::Pattern; Value = [System.Windows.Automation.ValuePattern]::Pattern
        Range = [System.Windows.Automation.RangeValuePattern]::Pattern }

# ── results ──
$Results = New-Object System.Collections.Generic.List[object]
function Check([string] $name, [bool] $ok, [string] $detail = '') {
  $Results.Add([pscustomobject]@{ name = $name; ok = $ok; detail = $detail })
  Write-Host ("  {0}  {1}{2}" -f $(if ($ok) { 'PASS' } else { 'FAIL' }), $name, $(if ($detail) { " - $detail" } else { '' }))
}
function Want([string] $s) { $Only.Count -eq 0 -or $Only -contains $s }

# ── strings: what the window says, per language ──
function Utf8([string] $p) { [IO.File]::ReadAllText($p, [Text.Encoding]::UTF8) }
$Languages = Utf8 (Join-Path $Locales 'languages.json') | ConvertFrom-Json
$Words = @{}
function L([string] $tag, [string] $key) {
  if (-not $Words.ContainsKey($tag)) {
    $h = @{}; (Utf8 (Join-Path $Locales "$tag.json") | ConvertFrom-Json).PSObject.Properties | ForEach-Object { $h[$_.Name] = $_.Value }
    $Words[$tag] = $h }
  $v = $Words[$tag][$key]; if ($null -eq $v) { $v = $Words['en'][$key] }; if ($null -eq $v) { throw "no string $key" }; $v
}
$null = L 'en' 'window.title'
# A message with {placeholders}: its longest literal piece, to look for in the window.
function Piece([string] $msg) { ($msg -split '\{[a-z]+\}' | Sort-Object Length -Descending | Select-Object -First 1).Trim() }

# ── fixtures ──
function Payload([string] $version, [hashtable] $extra = @{}) {
  $d = Join-Path $Work "src-$version"
  # VoltGet.exe is qa-marker.exe, byte for byte: Defender's machine-learning check quarantines any other
  # VoltGet.exe the setup writes into a temp folder (Trojan:Win32/Bearfoos.A!ml, seen 2026-11-04 on "MZ app v1",
  # on plain text and on qa-marker.exe with bytes appended), and the install then fails (os error 225). The
  # version is told by extension/background.js instead. Launching is off wherever it is not the check.
  $files = @{ 'VoltGet.exe' = $(if ($script:RealApp) { AppBytes } else { 'fixture app' }); 'voltget-cli.exe' = 'fixture cli'; 'voltget-nm-host.exe' = 'fixture host'; 'notification-icon.png' = 'PNG'
              'uninstall.exe' = 'fixture uninstall'; 'extension/manifest.json' = '{"name":"VoltGet"}'; 'extension/background.js' = "// fixture app v$version" }
  foreach ($k in $extra.Keys) { $files[$k] = $extra[$k] }
  foreach ($k in $files.Keys) {
    $f = Join-Path $d ($k -replace '/', '\'); New-Item -ItemType Directory -Force (Split-Path $f) | Out-Null
    if ($files[$k] -is [byte[]]) { [IO.File]::WriteAllBytes($f, $files[$k]) } else { [IO.File]::WriteAllText($f, $files[$k]) } }
  $out = Join-Path $Work "payload-$version.bin"
  & $Pack --input $d --version $version --out $out --level 3 --allow-unversioned *> $null
  if ($LASTEXITCODE -ne 0) { throw "voltget-pack failed for $version" }
  $out
}
function AppBytes { , [IO.File]::ReadAllBytes($Marker) }
# Whether the folder holding `path` (its VoltGet.exe) is the fixture of `version`, every file placed.
function IsApp([string] $path, [string] $version) {
  $d = Split-Path $path; $js = Join-Path $d 'extension\background.js'
  (Test-Path $path) -and (Test-Path $js) -and ((Get-Content -Raw $js).Trim() -eq "// fixture app v$version") -and
    ($script:RealApp -eq $false -or (Get-FileHash $path).Hash -eq (Get-FileHash $Marker).Hash)
}
function Reg([string] $hive, [string] $path, [string] $name) {
  $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("$RegKey\$hive\$path")
  if (-not $k) { return $null }; try { $v = $k.GetValue($name); if ($null -eq $v) { $null } else { "$v" } } finally { $k.Close() }
}
function Clean([string] $root) {
  if (Test-Path $root) { Remove-Item -Recurse -Force $root }
  [Microsoft.Win32.Registry]::CurrentUser.DeleteSubKeyTree($RegKey, $false)
}
function UserDir([string] $root) { Join-Path $root 'Users\me\AppData\Local\Programs\VoltGet' }
function MachineDir([string] $root) { Join-Path $root 'Program Files\VoltGet' }

# ── the process and its window ──
function Start-Setup([string] $root, [string] $payload, [hashtable] $envx = @{}, [string] $argline = '') {
  $psi = New-Object Diagnostics.ProcessStartInfo $Setup
  $psi.UseShellExecute = $false; $psi.Arguments = $argline
  $psi.EnvironmentVariables['VOLTGET_SETUP_SANDBOX'] = $root
  $me = Join-Path $root 'Users\me'; $tmp = Join-Path $me 'AppData\Local\Temp'
  New-Item -ItemType Directory -Force $tmp | Out-Null
  $psi.EnvironmentVariables['USERPROFILE'] = $me
  $psi.EnvironmentVariables['TEMP'] = $tmp
  $psi.EnvironmentVariables['TMP'] = $tmp
  $psi.EnvironmentVariables['VOLTGET_SETUP_PAYLOAD_FILE'] = $payload
  foreach ($k in $envx.Keys) { $psi.EnvironmentVariables[$k] = $envx[$k] }
  [Diagnostics.Process]::Start($psi)
}
function Until([scriptblock] $f, [int] $ms = 15000, [string] $what = 'condition') {
  $sw = [Diagnostics.Stopwatch]::StartNew()
  while ($sw.ElapsedMilliseconds -lt $ms) { $r = & $f; if ($r) { return $r }; Start-Sleep -Milliseconds 100 }
  throw "timed out waiting for $what"
}
function Window($proc) {
  # The window itself, not winit's hidden "Winit Thread Event Target" (a top-level window of the same process).
  $c = New-Object System.Windows.Automation.AndCondition(
    (New-Object System.Windows.Automation.PropertyCondition($AE::ProcessIdProperty, $proc.Id)),
    (New-Object System.Windows.Automation.PropertyCondition($AE::ClassNameProperty, 'Window Class')))
  Until { $AE::RootElement.FindFirst($TS::Children, $c) } 20000 'the setup window'
}
function Cond([string] $name, [string] $type) {
  $c = $null
  if ($name) { $c = New-Object System.Windows.Automation.PropertyCondition($AE::NameProperty, $name) }
  if ($type) {
    $t = New-Object System.Windows.Automation.PropertyCondition($AE::ControlTypeProperty, $CT::$type)
    $c = if ($c) { New-Object System.Windows.Automation.AndCondition($c, $t) } else { $t } }
  $c
}
function Find($win, [string] $name, [string] $type = '') { $win.FindFirst($TS::Descendants, (Cond $name $type)) }
function Need($win, [string] $name, [string] $type = '', [int] $ms = 15000) { Until { Find $win $name $type } $ms "[$name] $type" }
function Texts($win) { @($win.FindAll($TS::Descendants, (Cond '' 'Text')) | ForEach-Object { $_.Current.Name }) }
function Shows($win, [string] $piece) { [bool](Texts $win | Where-Object { $_ -and $_.Contains($piece) }) }
function Pat($el, $p) { $o = $null; if ($el.TryGetCurrentPattern($p, [ref] $o)) { $o } else { $null } }
function Act($el) {
  if (-not $el) { throw 'no element to act on' }
  if ($x = Pat $el $P.Invoke) { $x.Invoke(); return }
  if ($x = Pat $el $P.Toggle) { $x.Toggle(); return }
  if ($x = Pat $el $P.Select) { $x.Select(); return }
  throw "no action on [$($el.Current.Name)]"
}
function On($el) {
  if ($x = Pat $el $P.Toggle) { return $x.Current.ToggleState -eq [System.Windows.Automation.ToggleState]::On }
  if ($x = Pat $el $P.Select) { return $x.Current.IsSelected }
  $null
}
function Value($el) { if ($x = Pat $el $P.Value) { $x.Current.Value } elseif ($x = Pat $el $P.Range) { "$($x.Current.Value)" } else { $null } }
function SetValue($el, [string] $v) { (Pat $el $P.Value).SetValue($v) }
function FocusName($win) { $f = Focused $win; if ($f) { $f.Current.Name } else { '(none reported)' } }
function Focused($win) { $win.FindFirst($TS::Descendants, (New-Object System.Windows.Automation.PropertyCondition($AE::HasKeyboardFocusProperty, $true))) }
function Snap($win, [string] $name) { if ($Shots) { Start-Sleep -Milliseconds 250; [NE]::Shot([IntPtr]$win.Current.NativeWindowHandle, (Join-Path $Shots "$name.png")) } }

# Keys: posted to the setup window only. WM_NCACTIVATE(TRUE) and WM_SETFOCUS first: winit counts a window focused
# only when it is both active and focused, so the window acts as focused without the foreground.
$VK = @{ Tab = 0x09; Enter = 0x0D; Escape = 0x1B; Space = 0x20; Up = 0x26; Down = 0x28; Left = 0x25; Right = 0x27 }
function Keys($win, [string[]] $keys) {
  $h = [IntPtr]$win.Current.NativeWindowHandle
  [void][NE]::PostMessageW($h, 0x0086, [IntPtr]1, [IntPtr]::Zero)
  [void][NE]::PostMessageW($h, 0x0007, [IntPtr]::Zero, [IntPtr]::Zero); Start-Sleep -Milliseconds 120
  foreach ($k in $keys) {
    $vk = $VK[$k]; $sc = [NE]::MapVirtualKeyW($vk, 0)
    [void][NE]::PostMessageW($h, 0x0100, [IntPtr]$vk, [IntPtr](1 -bor ($sc -shl 16))); Start-Sleep -Milliseconds 40
    [void][NE]::PostMessageW($h, 0x0101, [IntPtr]$vk, [IntPtr]([long](1 -bor ($sc -shl 16)) -bor 0xC0000000L)); Start-Sleep -Milliseconds 120 }
}
# Tab until the control named `name` has the keyboard (at most `max` presses): the keyboard can reach it.
function TabTo($win, [string] $name, [int] $max = 30) {
  for ($i = 0; $i -lt $max; $i++) {
    $f = Focused $win; if ($f -and $f.Current.Name -eq $name) { return $true }
    Keys $win 'Tab' }
  $f = Focused $win; [bool]($f -and $f.Current.Name -eq $name)
}
function Exited($proc, [int] $ms = 10000) { if ($proc.WaitForExit($ms)) { $proc.ExitCode } else { 'running' } }
function Stop-Own($proc) { if ($proc -and -not $proc.HasExited) { $proc.Kill(); [void]$proc.WaitForExit(5000) } }

function Screen($win, [string] $tag) {
  if (Find $win 'English' 'RadioButton') { return 'language' }
  if (Find $win (L $tag 'scope.user') 'RadioButton') { return 'advanced' }
  if (Find $win '' 'ProgressBar') { return 'installing' }
  if (Find $win (L $tag 'welcome.advanced') 'Button') { return 'welcome' }
  if (Find $win (L $tag 'complete.title') 'Text') { return 'complete' }
  if (Find $win (L $tag 'action.close_installer') 'Button') { return 'problem' }
  'unknown'
}
function WaitScreen($win, [string] $tag, [string[]] $want, [int] $ms = 30000) {
  Until { $s = Screen $win $tag; if ($want -contains $s) { $s } } $ms ($want -join '|')
}
# The language screen: pick a language, continue.
function Choose($win, [string] $tag) {
  $null = WaitScreen $win 'en' 'language'
  $name = ($Languages | Where-Object { $_.tag -eq $tag }).name
  Act (Need $win $name 'RadioButton')
  Act (Need $win (L $tag 'language.continue') 'Button')
  $null = WaitScreen $win $tag 'welcome'
}
function Lcid([string] $tag) { "$(($Languages | Where-Object { $_.tag -eq $tag }).lcid)" }
# Right to left: the close button left of minimize.
function Rtl($win, [string] $tag) {
  $c = Need $win (L $tag 'window.close') 'Button'; $m = Need $win (L $tag 'window.minimize') 'Button'
  $c.Current.BoundingRectangle.X -lt $m.Current.BoundingRectangle.X
}

# ── run ──
if (Test-Path $Work) { Remove-Item -Recurse -Force $Work }
New-Item -ItemType Directory -Force $Work | Out-Null
$input0 = [NE]::LastInput()
$t0 = Get-Date
Write-Host "native-e2e: $Setup"
$script:RealApp = $false
$p1 = Payload '1.0.0'
$p2 = Payload '2.0.0' @{ 'extension/popup.css' = '/* v2 */' }

function Scenario([string] $name, [scriptblock] $body) {
  if (-not (Want $name)) { return }
  Write-Host "-- $name"
  $script:proc = $null
  try { & $body } catch { Check "${name}: ran to the end" $false $_.Exception.Message }
  finally { Stop-Own $script:proc }
}

# Keyboard: every screen without a mouse. Tab reaches the controls, arrows move a radio choice, Space toggles,
# Enter takes the screen's default button, Escape goes back.
Scenario 'keyboard' {
  $root = Join-Path $Work 'keyboard'; Clean $root
  $script:proc = Start-Setup $root $p1; $w = Window $proc
  $null = WaitScreen $w 'en' 'language'
  Snap $w 'native-00-language-en'
  $en = [array]::IndexOf(@($Languages.tag), 'en'); $next = $Languages[$en + 1]
  Act (Need $w 'English' 'RadioButton')
  Check 'keyboard: Tab reaches a language' (TabTo $w 'English') "focus: $(FocusName $w)"
  Keys $w 'Down'
  Check "keyboard: Down picks the next language ($($next.tag))" ((On (Need $w $next.name 'RadioButton')) -eq $true)
  $fn = try { Until { if ((FocusName $w) -eq $next.name) { $true } } 2000 'focus' } catch { $false }
  Check 'keyboard: the focus follows the choice (a radio group)' ([bool]$fn) "focus: $(FocusName $w)"
  Keys $w 'Up'
  Check 'keyboard: Up picks English again' ((On (Need $w 'English' 'RadioButton')) -eq $true)
  Keys $w 'Enter'
  Check 'keyboard: Enter continues to Welcome' ((WaitScreen $w 'en' 'welcome' 5000) -eq 'welcome')
  $desk = Need $w (L 'en' 'option.desktop') 'CheckBox'
  $was = On $desk
  Check 'keyboard: Tab reaches the desktop shortcut box' (TabTo $w (L 'en' 'option.desktop'))
  Keys $w 'Space'
  Check 'keyboard: Space toggles it' ((On $desk) -eq (-not $was)) "before $was after $(On $desk)"
  Keys $w 'Space'
  $lc = "$(L 'en' 'language.change'): English"
  Check 'keyboard: Tab reaches Change language' (TabTo $w $lc)
  Keys $w 'Enter'
  Check 'keyboard: Enter on it opens the language screen' ((WaitScreen $w 'en' 'language' 5000) -eq 'language')
  Keys $w 'Escape'
  Check 'keyboard: Escape returns to Welcome' ((WaitScreen $w 'en' 'welcome' 5000) -eq 'welcome')
  Check 'keyboard: Tab reaches Advanced Options' (TabTo $w (L 'en' 'welcome.advanced'))
  Keys $w 'Enter'
  Check 'keyboard: Enter opens Advanced Options' ((WaitScreen $w 'en' 'advanced' 5000) -eq 'advanced')
  $user = Need $w (L 'en' 'scope.user') 'RadioButton'; $machine = Need $w (L 'en' 'scope.machine') 'RadioButton'
  $edit = Need $w (L 'en' 'folder.label') 'Edit'
  Check 'keyboard: Tab reaches Just me' (TabTo $w (L 'en' 'scope.user'))
  Keys $w 'Down'
  Check 'keyboard: Down picks All users, the folder follows' ((On $machine) -and (Value $edit) -like '*Program Files\VoltGet') (Value $edit)
  $fn = try { Until { if ((FocusName $w) -eq (L 'en' 'scope.machine')) { $true } } 2000 'focus' } catch { $false }
  Check 'keyboard: the focus follows to All users' ([bool]$fn) "focus: $(FocusName $w)"
  Snap $w 'native-02-advanced-machine-en'
  Keys $w 'Up'
  Check 'keyboard: Up picks Just me again' ((On $user) -and (Value $edit) -like '*AppData\Local\Programs\VoltGet') (Value $edit)
  $launch = Need $w (L 'en' 'option.launch') 'CheckBox'
  Check 'keyboard: Tab reaches Start VoltGet after installation' (TabTo $w (L 'en' 'option.launch'))
  Keys $w 'Space'
  Check 'keyboard: Space turns launching off' ((On $launch) -eq $false)
  Keys $w 'Escape'
  Check 'keyboard: Escape goes back to Welcome' ((WaitScreen $w 'en' 'welcome' 5000) -eq 'welcome')
  Keys $w 'Enter'
  $s = WaitScreen $w 'en' 'complete', 'problem' 30000
  Snap $w 'native-03-complete-en'
  Check 'keyboard: Enter on Welcome installs (Just me)' ($s -eq 'complete') $s
  Check 'keyboard: the files are placed' (IsApp (Join-Path (UserDir $root) 'VoltGet.exe') '1.0.0')
  Check 'keyboard: HKCU entry 1.0.0, the language 1033' ((Reg 'HKCU' $Uninst 'DisplayVersion') -eq '1.0.0' -and (Reg 'HKCU' 'Software\VoltGet' 'InstallerLanguage') -eq '1033')
  Check 'keyboard: launching was off, nothing started' (-not (Get-CimInstance Win32_Process | Where-Object { $_.ExecutablePath -and $_.ExecutablePath.StartsWith($root) }))
  Act (Need $w (L 'en' 'action.close_installer') 'Button')
  Check 'keyboard: Close Installer exits 0' ((Exited $proc) -eq 0)
}

# Languages: Persian (Just me) and Arabic (All users through the helper): right to left, recorded for VoltGet.
Scenario 'languages' {
  foreach ($case in @(@{ tag = 'fa'; machine = $false }, @{ tag = 'ar'; machine = $true }, @{ tag = 'en'; machine = $false })) {
    $tag = $case.tag; $root = Join-Path $Work "lang-$tag"; Clean $root
    $script:proc = Start-Setup $root $p1; $w = Window $proc
    Choose $w $tag
    $rtl = Rtl $w $tag
    Check "${tag}: the window is $(if ($tag -eq 'en') { 'left to right' } else { 'right to left' })" ($rtl -eq ($tag -ne 'en'))
    Check "${tag}: Welcome speaks $tag" ([bool](Find $w (L $tag 'welcome.advanced') 'Button'))
    Snap $w "native-01-welcome-$tag"
    Act (Need $w (L $tag 'welcome.advanced') 'Button'); $null = WaitScreen $w $tag 'advanced'
    if ($case.machine) {
      Act (Need $w (L $tag 'scope.machine') 'RadioButton')
      $null = Until { (Value (Need $w (L $tag 'folder.label') 'Edit')) -like '*Program Files\VoltGet' } 5000 'the folder to follow All users'
    }
    $launch = Need $w (L $tag 'option.launch') 'CheckBox'; if (On $launch) { Act $launch }
    $dir = Value (Need $w (L $tag 'folder.label') 'Edit')
    Snap $w "native-02-advanced-$tag"
    Act (Need $w (L $tag 'action.install') 'Button')
    $s = WaitScreen $w $tag 'complete', 'problem' 60000
    Snap $w "native-03-$s-$tag"
    $hive = if ($case.machine) { 'HKLM' } else { 'HKCU' }; $other = if ($case.machine) { 'HKCU' } else { 'HKLM' }
    Check "${tag}: completes ($hive)" ($s -eq 'complete') "$s $dir"
    Check "${tag}: folder $(if ($case.machine) { 'Program Files' } else { 'LocalAppData\Programs' })" ($dir -eq $(if ($case.machine) { MachineDir $root } else { UserDir $root })) $dir
    Check "${tag}: $hive entry, the language $(Lcid $tag) recorded there only" ((Reg $hive $Uninst 'DisplayVersion') -eq '1.0.0' -and (Reg $hive 'Software\VoltGet' 'InstallerLanguage') -eq (Lcid $tag) -and -not (Reg $other 'Software\VoltGet' 'InstallerLanguage')) "$(Reg $hive 'Software\VoltGet' 'InstallerLanguage')"
    if ($case.machine) {
      Check 'ar: common Start menu and Public desktop' ((Test-Path (Join-Path $root 'ProgramData\Microsoft\Windows\Start Menu\Programs\VoltGet.lnk')) -and (Test-Path (Join-Path $root 'Users\Public\Desktop\VoltGet.lnk')))
      Check 'ar: no per-user entry' (-not (Reg 'HKCU' $Uninst 'DisplayVersion'))
    }
    Act (Need $w (L $tag 'action.close_installer') 'Button'); Check "${tag}: Close Installer exits 0" ((Exited $proc) -eq 0)
  }
}

# Folder validation on Advanced Options: an unusable folder is named and Install waits; a good one is accepted.
Scenario 'folder' {
  $root = Join-Path $Work 'folder'; Clean $root
  $script:proc = Start-Setup $root $p1; $w = Window $proc
  Choose $w 'en'
  Act (Need $w (L 'en' 'welcome.advanced') 'Button'); $null = WaitScreen $w 'en' 'advanced'
  $edit = Need $w (L 'en' 'folder.label') 'Edit'; $install = Need $w (L 'en' 'action.install') 'Button'
  $launch = Need $w (L 'en' 'option.launch') 'CheckBox'; if (On $launch) { Act $launch }
  $full = Join-Path $root 'Users\me\Full'; New-Item -ItemType Directory -Force $full | Out-Null; Set-Content (Join-Path $full 'mine.txt') 'mine'
  foreach ($c in @(
      @{ v = 'relative\VoltGet'; key = 'folder.not_local_path' },
      @{ v = "$root\Users\me\Bad|Name"; key = 'folder.invalid_character' },
      @{ v = "$root\Users\me\CON\VoltGet"; key = 'folder.reserved_name' },
      @{ v = ''; key = 'folder.empty' },
      @{ v = $full; key = 'folder.not_empty' })) {
    SetValue $edit $c.v
    $piece = Piece (L 'en' $c.key)
    $shown = try { Until { Shows $w $piece } 3000 $c.key } catch { $false }
    Check "folder [$($c.v)]: says $($c.key)" ([bool]$shown) $(if (-not $shown) { (Texts $w | Where-Object { $_ -match 'folder|Choose' }) -join ' | ' })
    Check "folder [$($c.v)]: Install waits" (-not $install.Current.IsEnabled)
    if ($c.key -eq 'folder.invalid_character') { Snap $w 'native-04-folder-invalid-en' }
  }
  $good = Join-Path $root 'Users\me\Tools\VoltGet'
  SetValue $edit $good
  $ok = try { Until { $install.Current.IsEnabled } 3000 'Install enabled' } catch { $false }
  Check 'folder: a new folder in the profile is accepted' ([bool]$ok)
  Act $install
  $s = WaitScreen $w 'en' 'complete', 'problem' 30000
  Check 'folder: installs into the chosen folder' ($s -eq 'complete' -and (Test-Path (Join-Path $good 'VoltGet.exe'))) $s
  Check 'folder: the other folder untouched' (@(Get-ChildItem $full).Count -eq 1)
  Act (Need $w (L 'en' 'action.close_installer') 'Button'); [void](Exited $proc)
}

# Progress and cancel: progress rises; Close asks; Keep installing and Escape keep going; Stop and undo removes it all.
Scenario 'cancel' {
  $root = Join-Path $Work 'cancel'; Clean $root
  $script:proc = Start-Setup $root $p1 @{ VOLTGET_SETUP_TEST_STEP_MS = '300' }; $w = Window $proc
  Choose $w 'en'
  Act (Need $w (L 'en' 'welcome.advanced') 'Button'); $null = WaitScreen $w 'en' 'advanced'
  $launch = Need $w (L 'en' 'option.launch') 'CheckBox'; if (On $launch) { Act $launch }
  Act (Need $w (L 'en' 'action.install') 'Button')
  $bar = Need $w '' 'ProgressBar' 10000
  $seen = New-Object System.Collections.Generic.List[string]
  $sw = [Diagnostics.Stopwatch]::StartNew()
  while ($sw.ElapsedMilliseconds -lt 8000 -and $seen.Count -lt 3) { $v = Value $bar; if ($v -and ($seen.Count -eq 0 -or $seen[$seen.Count - 1] -ne $v)) { $seen.Add($v) }; Start-Sleep -Milliseconds 100 }
  Snap $w 'native-05-installing-en'
  $nums = @($seen | ForEach-Object { [double](($_ -replace '[^\d.]', '')) })
  Check 'cancel: progress is reported and rises' ($nums.Count -ge 2 -and $nums[-1] -gt $nums[0] -and $nums[-1] -lt 100) ($seen -join ' ')
  Check 'cancel: the stages are named' ([bool](Find $w (L 'en' 'stage.core_engine') 'Text') -or (Shows $w (L 'en' 'stage.core_engine')))
  Act (Need $w (L 'en' 'window.close') 'Button')
  $yes = Need $w (L 'en' 'stop.yes') 'Button' 3000
  Snap $w 'native-06-stop-question-en'
  Check 'cancel: Close asks before stopping' ([bool]$yes -and (Shows $w (L 'en' 'stop.title')))
  Act (Need $w (L 'en' 'stop.no') 'Button')
  $gone = try { Until { -not (Find $w (L 'en' 'stop.yes') 'Button') } 3000 'question closed' } catch { $false }
  $pct = { [double]((Value (Need $w '' 'ProgressBar')) -replace '[^\d.]', '') }
  $v1 = & $pct; $v2 = $v1
  $sw = [Diagnostics.Stopwatch]::StartNew(); while ($sw.ElapsedMilliseconds -lt 8000 -and $v2 -le $v1) { Start-Sleep -Milliseconds 150; $v2 = & $pct }
  Check 'cancel: Keep installing closes the question, installing goes on' ([bool]$gone -and $v2 -gt $v1) "$v1 -> $v2"
  Act (Need $w (L 'en' 'window.close') 'Button'); $null = Need $w (L 'en' 'stop.yes') 'Button' 3000
  Keys $w 'Escape'
  $gone = try { Until { -not (Find $w (L 'en' 'stop.yes') 'Button') } 3000 'question closed' } catch { $false }
  Check 'cancel: Escape closes the question' ([bool]$gone -and (Screen $w 'en') -eq 'installing')
  Act (Need $w (L 'en' 'window.close') 'Button')
  Act (Need $w (L 'en' 'stop.yes') 'Button' 3000)
  $s = WaitScreen $w 'en' 'problem', 'complete' 30000
  Snap $w 'native-07-stopped-en'
  Check 'cancel: Stop and undo ends on Installation stopped' ($s -eq 'problem' -and (Shows $w (L 'en' 'fail.cancelled.title'))) $s
  $dir = UserDir $root
  $left = @(if (Test-Path $dir) { Get-ChildItem -Recurse -Force $dir })
  Check 'cancel: everything installed is removed' ($left.Count -eq 0 -and -not (Reg 'HKCU' $Uninst 'DisplayVersion') -and -not (Test-Path (Join-Path $root 'Users\me\Desktop\VoltGet.lnk')) -and -not (Test-Path (Join-Path $root 'Users\me\AppData\Roaming\Microsoft\Windows\Start Menu\Programs\VoltGet.lnk'))) "$($left.Count) left"
  Act (Need $w (L 'en' 'action.close_installer') 'Button'); [void](Exited $proc)
}

# Failure: an upgrade that cannot place a new file (a folder of the user's in the way) is rolled back.
Scenario 'failure' {
  $root = Join-Path $Work 'failure'; Clean $root
  $sp = Start-Setup $root $p1 @{} '/S'; [void]$sp.WaitForExit(60000)
  Check 'failure: v1 installed silently' ($sp.ExitCode -eq 0) "$($sp.ExitCode)"
  $dir = UserDir $root; $blocker = Join-Path $dir 'extension\popup.css'
  New-Item -ItemType Directory -Force $blocker | Out-Null; Set-Content (Join-Path $blocker 'keep.txt') 'mine'
  $script:proc = Start-Setup $root $p2; $w = Window $proc
  Choose $w 'en'
  Act (Need $w (L 'en' 'welcome.advanced') 'Button'); $null = WaitScreen $w 'en' 'advanced'
  $launch = Need $w (L 'en' 'option.launch') 'CheckBox'; if (On $launch) { Act $launch }
  Act (Need $w (L 'en' 'action.update') 'Button')
  $s = WaitScreen $w 'en' 'problem', 'complete' 60000
  Snap $w 'native-08-failed-en'
  $titles = (Texts $w | Select-Object -First 12) -join ' | '
  Check 'failure: ends on a problem screen with a reason' ($s -eq 'problem') $titles
  Check 'failure: v1 intact (files, entry)' ((IsApp (Join-Path $dir 'VoltGet.exe') '1.0.0') -and (Reg 'HKCU' $Uninst 'DisplayVersion') -eq '1.0.0')
  Check 'failure: the user''s folder in the way kept' ((Get-Content -Raw (Join-Path $blocker 'keep.txt')).Trim() -eq 'mine')
  Act (Need $w (L 'en' 'action.close_installer') 'Button'); [void](Exited $proc)
}

# UAC declined: back on Advanced Options, the explanation shown, the choices and the language kept, nothing installed.
Scenario 'declined' {
  $root = Join-Path $Work 'declined'; Clean $root
  $script:proc = Start-Setup $root $p1 @{ VOLTGET_SETUP_TEST_UAC = 'decline' }; $w = Window $proc
  Choose $w 'de'
  Act (Need $w (L 'de' 'welcome.advanced') 'Button'); $null = WaitScreen $w 'de' 'advanced'
  Act (Need $w (L 'de' 'scope.machine') 'RadioButton')
  $auto = Need $w (L 'de' 'option.autostart') 'CheckBox'; if (-not (On $auto)) { Act $auto }
  Act (Need $w (L 'de' 'action.install') 'Button')
  $said = try { Until { Shows $w (Piece (L 'de' 'notice.declined')) } 15000 'the notice' } catch { $false }
  Snap $w 'native-09-uac-declined-de'
  Check 'declined: back on Advanced Options with the explanation (German)' ([bool]$said -and (Screen $w 'de') -eq 'advanced')
  Check 'declined: All users and Start with Windows kept' ((On (Need $w (L 'de' 'scope.machine') 'RadioButton')) -and (On (Need $w (L 'de' 'option.autostart') 'CheckBox')))
  Check 'declined: nothing installed anywhere' (-not (Test-Path (MachineDir $root)) -and -not (Reg 'HKLM' $Uninst 'DisplayVersion') -and -not (Reg 'HKCU' 'Software\Microsoft\Windows\CurrentVersion\Run' 'VoltGet'))
}

# VoltGet in use: the running screen; Cancel goes back; once it has quit, the install goes through.
Scenario 'inuse' {
  $root = Join-Path $Work 'inuse'; Clean $root
  $sp = Start-Setup $root $p1 @{} '/S'; [void]$sp.WaitForExit(60000)
  $dir = UserDir $root; $app = Join-Path $dir 'VoltGet.exe'
  # A stand-in for a running VoltGet: Windows' ping, copied over the installed app and left waiting on loopback.
  Copy-Item -Force (Join-Path $env:WINDIR 'System32\PING.EXE') $app
  $runner = Start-Process -FilePath $app -ArgumentList '-n', '120', '127.0.0.1' -WindowStyle Hidden -PassThru
  try {
    $script:proc = Start-Setup $root $p2; $w = Window $proc
    Choose $w 'en'
    Act (Need $w (L 'en' 'welcome.advanced') 'Button'); $null = WaitScreen $w 'en' 'advanced'
    $launch = Need $w (L 'en' 'option.launch') 'CheckBox'; if (On $launch) { Act $launch }
    Act (Need $w (L 'en' 'action.update') 'Button')
    $said = try { Until { Shows $w (L 'en' 'running.title') } 30000 'the running screen' } catch { $false }
    Snap $w 'native-10-in-use-en'
    Check 'in use: says VoltGet is running, offers to close it' ([bool]$said -and [bool](Find $w (L 'en' 'running.close') 'Button'))
    Act (Need $w (L 'en' 'running.cancel') 'Button')
    Check 'in use: Cancel goes back, nothing changed' ((WaitScreen $w 'en' 'welcome', 'advanced' 5000) -and (Reg 'HKCU' $Uninst 'DisplayVersion') -eq '1.0.0')
    Stop-Own $runner
    $btn = if (Find $w (L 'en' 'action.update') 'Button') { Find $w (L 'en' 'action.update') 'Button' } else { Need $w (L 'en' 'action.update') 'Button' }
    Act $btn
    $s = WaitScreen $w 'en' 'complete', 'problem' 60000
    Check 'in use: after it quit, the update goes through' ($s -eq 'complete' -and (Reg 'HKCU' $Uninst 'DisplayVersion') -eq '2.0.0') $s
    Act (Need $w (L 'en' 'action.close_installer') 'Button'); [void](Exited $proc)
  } finally { Stop-Own $runner }
}

# Cut off: the setup is ended part-way. While it runs, a second one leaves it alone; afterwards the next one installs.
Scenario 'interrupted' {
  $root = Join-Path $Work 'interrupted'; Clean $root; $dir = UserDir $root
  $script:proc = Start-Setup $root $p1 @{ VOLTGET_SETUP_TEST_STEP_MS = '400' } '/S'
  $journal = Join-Path $dir '.voltget-setup\journal.json'
  $null = Until { (Test-Path $journal) -and (Test-Path (Join-Path $dir 'VoltGet.exe')) } 30000 'the first file'
  $second = Start-Setup $root $p1 @{} '/S'; $code = Exited $second 60000
  Check 'interrupted: a second setup meanwhile is refused and undoes nothing' ($code -ne 0 -and $code -ne 'running' -and -not $proc.HasExited -and (Test-Path (Join-Path $dir 'VoltGet.exe'))) "exit $code"
  Stop-Own $script:proc
  Check 'interrupted: ended part-way (journal there, no entry of a finished install)' (Test-Path $journal)
  $again = Start-Setup $root $p1 @{} '/S'; $code = Exited $again 60000
  Check 'interrupted: the next setup installs into the same folder' ($code -eq 0 -and (IsApp (Join-Path $dir 'VoltGet.exe') '1.0.0') -and (Reg 'HKCU' $Uninst 'DisplayVersion') -eq '1.0.0') "exit $code"
  Check 'interrupted: no work folder left' (-not (Test-Path (Join-Path $dir '.voltget-setup')))
}

# The real uninstaller, on another drive than the temp folder: it cannot move itself there, and still nothing stays.
Scenario 'uninstall' {
  $exe = Join-Path $Target 'debug\uninstall.exe'
  if (-not (Test-Path $exe)) { Check 'uninstall: the sandbox uninstaller is built' $false $exe; return }
  $away = Join-Path ([IO.Path]::GetTempPath()) "voltget-e2e-away-$PID"; New-Item -ItemType Directory -Force $away | Out-Null
  try {
    if ([IO.Path]::GetPathRoot($away) -eq [IO.Path]::GetPathRoot($Work)) { Check 'uninstall: -WorkRoot on another drive than TEMP' $false "$Work, $away"; return }
    $pu = Payload '1.5.0' @{ 'uninstall.exe' = [IO.File]::ReadAllBytes($exe) }
    foreach ($c in @(@{ n = 'another drive'; env = @{ VOLTGET_SETUP_TEST_AWAY = $away } }, @{ n = 'same drive'; env = @{} })) {
      $root = Join-Path $Work 'uninstall'; Clean $root; $dir = UserDir $root
      $sp = Start-Setup $root $pu @{} '/S'; [void]$sp.WaitForExit(60000)
      $un = Join-Path $dir 'uninstall.exe'
      $psi = New-Object Diagnostics.ProcessStartInfo $un; $psi.UseShellExecute = $false; $psi.Arguments = '/S'; $psi.WorkingDirectory = $dir
      $psi.EnvironmentVariables['VOLTGET_SETUP_SANDBOX'] = $root
      $tmp = Join-Path $root 'Users\me\AppData\Local\Temp'; $psi.EnvironmentVariables['TEMP'] = $tmp; $psi.EnvironmentVariables['TMP'] = $tmp
      foreach ($k in $c.env.Keys) { $psi.EnvironmentVariables[$k] = $c.env[$k] }
      $script:proc = [Diagnostics.Process]::Start($psi); $code = Exited $script:proc 60000
      $gone = try { Until { -not (Test-Path $dir) } 15000 'the folder to go' } catch { $false }
      Check "uninstall ($($c.n)): exit 0, the folder is gone" ($code -eq 0 -and [bool]$gone) "exit $code, left: $(@(if (Test-Path $dir) { Get-ChildItem -Recurse -Force -Name $dir }) -join ', ')"
      Check "uninstall ($($c.n)): the entry is gone" (-not (Reg 'HKCU' $Uninst 'DisplayVersion'))
    }
  } finally { Remove-Item -Recurse -Force $away -ErrorAction SilentlyContinue }
}

# Silent: an exit code, /LANG= recorded, nothing invented.
Scenario 'silent' {
  $root = Join-Path $Work 'silent'
  foreach ($c in @(@{ a = '/S /LANG=fa'; code = 0; lang = '1065' }, @{ a = '/S'; code = 0; lang = $null }, @{ a = '/S /LANG=pl'; code = 2; lang = $null })) {
    Clean $root
    $sp = Start-Setup $root $p1 @{} $c.a; $code = if ($sp.WaitForExit(60000)) { $sp.ExitCode } else { 'timeout' }
    Check "silent $($c.a): exit $($c.code), language $(if ($c.lang) { $c.lang } else { 'none' })" ($code -eq $c.code -and (Reg 'HKCU' 'Software\VoltGet' 'InstallerLanguage') -eq $c.lang) "exit $code lang $(Reg 'HKCU' 'Software\VoltGet' 'InstallerLanguage')"
  }
}

# The updater: /P /UPDATE over v1 (Persian), no language screen, the recorded language, exits by itself.
Scenario 'update' {
  $root = Join-Path $Work 'update'; Clean $root
  $sp = Start-Setup $root $p1 @{} '/S /LANG=fa'; [void]$sp.WaitForExit(60000)
  $script:proc = Start-Setup $root $p2 @{} '/P /UPDATE'; $w = Window $proc
  $title = try { Until { Find $w (L 'fa' 'installing.title_update') 'Text' } 15000 'Persian update title' } catch { $null }
  Check 'update: passive, no language screen, Persian (recorded)' ([bool]$title -and -not (Find $w 'English' 'RadioButton'))
  $code = Exited $proc 60000
  Check 'update: exits by itself, 0' ($code -eq 0) "$code"
  Check 'update: v2 in place, still Just me, Persian kept' ((IsApp (Join-Path (UserDir $root) 'VoltGet.exe') '2.0.0') -and (Reg 'HKCU' $Uninst 'VoltGetScope') -eq 'user' -and (Reg 'HKCU' 'Software\VoltGet' 'InstallerLanguage') -eq '1065')
}

# Launch after installing: the process that starts is the user's, unelevated.
Scenario 'launch' {
  if (-not (Test-Path $Marker)) { Check 'launch: qa-marker built' $false $Marker; return }
  $root = Join-Path $Work 'launch'; Clean $root
  $script:RealApp = $true; $p3 = Payload '3.0.0'; $script:RealApp = $false
  $script:proc = Start-Setup $root $p3; $w = Window $proc
  Choose $w 'en'
  Act (Need $w (L 'en' 'action.install') 'Button')
  $s = WaitScreen $w 'en' 'complete', 'problem' 60000
  $m = Join-Path (UserDir $root) 'launched.txt'
  $said = try { Until { if (Test-Path $m) { (Get-Content -Raw $m).Trim() } } 10000 'launched.txt' } catch { 'not launched' }
  Check 'launch: VoltGet started after installation, unelevated' ($s -eq 'complete' -and $said -eq 'elevated=false') "$s $said"
  Act (Need $w (L 'en' 'action.close_installer') 'Button'); [void](Exited $proc)
}

# ── end ──
$realInput = [NE]::LastInput() -ne $input0
if ($Keep) { Write-Host "  kept: $Work (and $RegKey)" } else {
  Clean (Join-Path $Work 'x')
  Remove-Item -Recurse -Force $Work -ErrorAction SilentlyContinue
}
$failed = @($Results | Where-Object { -not $_.ok })
$summary = [pscustomobject]@{ setup = $Setup; started = $t0.ToString('s'); seconds = [int]((Get-Date) - $t0).TotalSeconds
  passed = $Results.Count - $failed.Count; total = $Results.Count; real_input_during_run = $realInput; checks = $Results }
if ($Out) { $summary | ConvertTo-Json -Depth 4 | Set-Content -Encoding UTF8 $Out }
Write-Host ''
Write-Host ("  native-e2e: {0}/{1} passed{2}" -f $summary.passed, $summary.total, $(if ($realInput) { ' (real input arrived during the run: a click on the setup window could have changed a step)' } else { '' }))
exit $(if ($failed.Count) { 1 } else { 0 })
