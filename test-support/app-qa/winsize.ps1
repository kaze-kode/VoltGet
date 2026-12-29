# SPDX-License-Identifier: AGPL-3.0-only
# Resize one top-level window of a process, as a user dragging its border
# would (the window's own minimum still applies). Physical pixels.
#
#   powershell -File winsize.ps1 -ProcessId 1234 -Title "VoltGet" -Width 960 -Height 560 [-Exact]
#
# Prints the size the window ended up at. Development only.
param(
  [Parameter(Mandatory = $true)][int]$ProcessId,
  [Parameter(Mandatory = $true)][string]$Title,
  [Parameter(Mandatory = $true)][int]$Width,
  [Parameter(Mandatory = $true)][int]$Height,
  [switch]$Exact
)
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
public static class VgSize {
  public delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc f, IntPtr l);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int w, int hh, uint flags);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int cmd);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
  public static List<IntPtr> Of(uint pid) {
    var list = new List<IntPtr>();
    EnumWindows((h, l) => { uint p; GetWindowThreadProcessId(h, out p); if (p == pid && IsWindowVisible(h)) list.Add(h); return true; }, IntPtr.Zero);
    return list;
  }
  public static string TitleOf(IntPtr h) { var s = new StringBuilder(512); GetWindowText(h, s, 512); return s.ToString(); }
}
'@
# The largest window whose title matches: a tooltip can carry the same text.
$target = $null
$area = -1
foreach ($h in [VgSize]::Of([uint32]$ProcessId)) {
  $t = [VgSize]::TitleOf($h)
  if (($Exact -and $t -eq $Title) -or (-not $Exact -and $t.Contains($Title))) {
    $r = New-Object VgSize+RECT; [void][VgSize]::GetWindowRect($h, [ref]$r)
    $a = ($r.R - $r.L) * ($r.B - $r.T)
    if ($a -gt $area) { $target = $h; $area = $a }
  }
}
if (-not $target) { Write-Error "no visible window titled '$Title' in process $ProcessId"; exit 2 }
[void][VgSize]::ShowWindow($target, 9)  # restore if maximised
# SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE
[void][VgSize]::SetWindowPos($target, [IntPtr]::Zero, 0, 0, $Width, $Height, 0x0002 -bor 0x0004 -bor 0x0010)
Start-Sleep -Milliseconds 300
$r = New-Object VgSize+RECT
[void][VgSize]::GetWindowRect($target, [ref]$r)
"{0}x{1}" -f ($r.R - $r.L), ($r.B - $r.T)
