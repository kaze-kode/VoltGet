# SPDX-License-Identifier: AGPL-3.0-only
# W2 (GUI-049.2, GUI-064.1): choose an item of the TEST INSTANCE's own tray menu without the taskbar, the mouse or
# the keyboard (replaces uia-tray.ps1, whose right-click on the real taskbar icon and global keystrokes did not work).
#
# How the tray menu works (tray-icon 0.24.2 + muda 0.19.3, the versions in apps/desktop/src-tauri/Cargo.lock): the icon
# belongs to a hidden window of class `tray_icon_app` in the app's process. Its callback message (WM_USER_TRAYICON =
# 6002) with WM_RBUTTONUP opens the menu (show_tray_menu: TrackPopupMenu without TPM_RETURNCMD), so a click on an item
# arrives as WM_COMMAND(item id) at that window, whose muda subclass runs the item's handler (menu_selected ->
# on_menu_event). This script: sends the callback (the menu opens where the cursor is), reads each item's command id
# from the popup's HMENU (MN_GETHMENU), cancels the popup (WM_CANCELMODE), and posts WM_COMMAND(id) to the hidden window:
# the same message, to the same window, a click delivers. Only windows of -ProcessId are touched.
#   powershell -File tray-cmd.ps1 -ProcessId 1234 -Item 'Exit'
param([Parameter(Mandatory)][uint32]$ProcessId, [Parameter(Mandatory)][string]$Item, [int]$TimeoutS = 10)
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @"
using System; using System.Text; using System.Collections.Generic; using System.Runtime.InteropServices;
public static class W2Tray {
  delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc f, IntPtr l);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassNameW(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] public static extern bool IsWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] public static extern IntPtr SendMessageW(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] public static extern int GetMenuItemCount(IntPtr m);
  [DllImport("user32.dll")] public static extern uint GetMenuItemID(IntPtr m, int pos);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetMenuStringW(IntPtr m, uint item, StringBuilder s, int n, uint flags);
  public static List<IntPtr> Of(uint pid, string cls, bool visibleOnly) {
    var found = new List<IntPtr>();
    EnumWindows((h, l) => {
      uint p; GetWindowThreadProcessId(h, out p);
      if (p != pid) return true;
      var sb = new StringBuilder(64); GetClassNameW(h, sb, 64);
      if (sb.ToString() == cls && (!visibleOnly || IsWindowVisible(h))) found.Add(h);
      return true;
    }, IntPtr.Zero);
    return found;
  }
}
"@
$out = [ordered]@{ ok = $false; process = $ProcessId; item = $Item }
$unix = { [int64]((Get-Date).ToUniversalTime() - [datetime]'1970-01-01').TotalMilliseconds }
try {
  $trays = [W2Tray]::Of($ProcessId, 'tray_icon_app', $false)
  if ($trays.Count -lt 1) { $out.why = 'no tray_icon_app window in this process'; $out | ConvertTo-Json -Compress; exit 2 }
  $tray = $trays[0]
  $out.tray_hwnd = $tray.ToInt64()
  # The icon's right-click callback: tray-icon opens the menu.
  [void][W2Tray]::PostMessageW($tray, 6002, [IntPtr]::Zero, [IntPtr]0x0205)
  $deadline = (Get-Date).AddSeconds($TimeoutS)
  $popup = [IntPtr]::Zero
  while ((Get-Date) -lt $deadline -and $popup -eq [IntPtr]::Zero) {
    $p = [W2Tray]::Of($ProcessId, '#32768', $true)
    if ($p.Count -gt 0) { $popup = $p[0] } else { Start-Sleep -Milliseconds 50 }
  }
  if ($popup -eq [IntPtr]::Zero) { $out.why = 'the menu did not open'; $out | ConvertTo-Json -Compress; exit 3 }
  $out.popup = $popup.ToInt64()
  $hmenu = [W2Tray]::SendMessageW($popup, 0x01E1, [IntPtr]::Zero, [IntPtr]::Zero)   # MN_GETHMENU
  $items = @()
  for ($i = 0; $i -lt [W2Tray]::GetMenuItemCount($hmenu); $i++) {
    $sb = New-Object Text.StringBuilder 256
    [void][W2Tray]::GetMenuStringW($hmenu, [uint32]$i, $sb, 256, 0x400)              # MF_BYPOSITION
    $items += [ordered]@{ text = $sb.ToString().Replace('&', ''); id = [W2Tray]::GetMenuItemID($hmenu, $i) }
  }
  $out.items = $items
  $chosen = $items | Where-Object { $_.text -match [regex]::Escape($Item) -and $_.id -ne 0 -and $_.id -ne [uint32]::MaxValue } | Select-Object -First 1
  # Close the menu without choosing (WM_CANCELMODE to its owner), and wait until it is gone.
  [void][W2Tray]::PostMessageW($tray, 0x001F, [IntPtr]::Zero, [IntPtr]::Zero)
  $gone = (Get-Date).AddSeconds(3)
  while ((Get-Date) -lt $gone -and [W2Tray]::IsWindowVisible($popup)) { Start-Sleep -Milliseconds 30 }
  $out.menu_closed = -not [W2Tray]::IsWindowVisible($popup)
  if (-not $chosen) { $out.why = "no item matching '$Item'"; $out | ConvertTo-Json -Compress -Depth 4; exit 4 }
  $out.id = $chosen.id
  $out.chosen = $chosen.text
  Start-Sleep -Milliseconds 150
  # The click's own delivery: WM_COMMAND(id) to the window the menu belongs to.
  $out.invoked_at_unix_ms = & $unix
  $out.posted = [W2Tray]::PostMessageW($tray, 0x0111, [IntPtr][int64]$chosen.id, [IntPtr]::Zero)
  $out.ok = [bool]$out.posted
} catch { $out.why = $_.Exception.Message }
$out | ConvertTo-Json -Compress -Depth 4
