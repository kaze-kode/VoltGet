# SPDX-License-Identifier: AGPL-3.0-only
# The visible top-level windows of one process, with their titles, as
# Windows itself has them (not what a page believes about itself).
#   powershell -File winlist.ps1 -ProcessId 1234   -> JSON array of titles
param([Parameter(Mandatory)][int]$ProcessId)
if (-not ('WinList' -as [type])) {
Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
public static class WinList {
    delegate bool EnumProc(IntPtr h, IntPtr l);
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc f, IntPtr l);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowTextW(IntPtr h, StringBuilder s, int n);
    public static string[] Visible(int pid) {
        var o = new List<string>();
        EnumWindows((h, l) => {
            uint p; GetWindowThreadProcessId(h, out p);
            if (p == pid && IsWindowVisible(h)) { var sb = new StringBuilder(512); GetWindowTextW(h, sb, 512); o.Add(sb.ToString()); }
            return true;
        }, IntPtr.Zero);
        return o.ToArray();
    }
}
'@
}
ConvertTo-Json -Compress @([WinList]::Visible($ProcessId))
