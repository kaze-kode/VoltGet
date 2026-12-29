# SPDX-License-Identifier: AGPL-3.0-only
# Photograph one top-level window of a process, title bar and all, as the
# user sees it: PrintWindow with PW_RENDERFULLCONTENT (so the WebView2
# content is included), cropped to the visible frame (DWM's extended frame
# bounds, without the invisible resize border).
#
#   powershell -File winshot.ps1 -ProcessId 1234 -Title "VoltGet" -Out main.png [-Exact]
#   powershell -File winshot.ps1 -ProcessId 1234 -List
#
# -Title matches the window title (substring, or whole with -Exact). Prints
# the window's physical size. Development only.
param(
  [Parameter(Mandatory = $true)][int]$ProcessId,
  [string]$Title = '',
  [string]$Out = '',
  [switch]$Exact,
  [switch]$List
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
public static class VgWin {
  public delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] public static extern bool EnumWindows(EnumProc f, IntPtr l);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, uint flags);
  [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
  [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr h);
  [DllImport("dwmapi.dll")] public static extern int DwmGetWindowAttribute(IntPtr h, int a, out RECT r, int size);
  [StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
  public static List<IntPtr> Of(uint pid) {
    var list = new List<IntPtr>();
    EnumWindows((h, l) => { uint p; GetWindowThreadProcessId(h, out p); if (p == pid && IsWindowVisible(h)) list.Add(h); return true; }, IntPtr.Zero);
    return list;
  }
  public static string TitleOf(IntPtr h) { var s = new StringBuilder(512); GetWindowText(h, s, 512); return s.ToString(); }
}
'@
$wins = [VgWin]::Of([uint32]$ProcessId)
if ($List) {
  foreach ($h in $wins) { $r = New-Object VgWin+RECT; [void][VgWin]::GetWindowRect($h, [ref]$r); "{0}`t{1}x{2}`t{3}" -f $h, ($r.R - $r.L), ($r.B - $r.T), [VgWin]::TitleOf($h) }
  exit 0
}
# The largest window whose title matches: a tooltip can carry the same text
# (a file name shown in full on hover) and must not be taken for the window.
$target = $null
$area = -1
foreach ($h in $wins) {
  $t = [VgWin]::TitleOf($h)
  if (($Exact -and $t -eq $Title) -or (-not $Exact -and $t.Contains($Title))) {
    $r = New-Object VgWin+RECT; [void][VgWin]::GetWindowRect($h, [ref]$r)
    $a = ($r.R - $r.L) * ($r.B - $r.T)
    if ($a -gt $area) { $target = $h; $area = $a }
  }
}
if (-not $target) { Write-Error "no visible window titled '$Title' in process $ProcessId"; exit 2 }
$win = New-Object VgWin+RECT
[void][VgWin]::GetWindowRect($target, [ref]$win)
$frame = New-Object VgWin+RECT
if ([VgWin]::DwmGetWindowAttribute($target, 9, [ref]$frame, 16) -ne 0) { $frame = $win }
$w = $win.R - $win.L; $h = $win.B - $win.T
$bmp = New-Object System.Drawing.Bitmap $w, $h
$g = [System.Drawing.Graphics]::FromImage($bmp)
$dc = $g.GetHdc()
[void][VgWin]::PrintWindow($target, $dc, 2)
$g.ReleaseHdc($dc); $g.Dispose()
$crop = New-Object System.Drawing.Rectangle ($frame.L - $win.L), ($frame.T - $win.T), ($frame.R - $frame.L), ($frame.B - $frame.T)
$shot = $bmp.Clone($crop, $bmp.PixelFormat)
$shot.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png)
$bmp.Dispose(); $shot.Dispose()
"{0}x{1} dpi={2}" -f $crop.Width, $crop.Height, [VgWin]::GetDpiForWindow($target)
