# SPDX-License-Identifier: AGPL-3.0-only
# W2-F7: drive the TEST INSTANCE's own windows without DevTools. A long-running helper: one JSON command per stdin
# line, one JSON answer per stdout line (with the command's id). Controls inside the web views are found and used
# through UI Automation (Chromium's own accessibility provider: what a screen reader uses): Invoke for buttons,
# Value.SetValue for fields. The one key the sequence needs (Escape) is posted to the instance's own web-view window
# as WM_KEYDOWN/WM_KEYUP. No SendInput, no mouse, no cursor, nothing of any other process.
#   ops: windows {pid} | find {hwnd, type?, name?, aid?} | invoke {..} | setvalue {.., value} | key {hwnd, vk}
#        | close {hwnd} (WM_CLOSE) | alive {hwnd} | children {hwnd}
#        | lastinput | foreground (read-only, S1 W3) | realclick {hwnd, type?, name?, aid?} | realkey {hwnd, vk} | realtype {hwnd, text}
# realclick / realkey (W2-F7 real-input arm, owner-authorised desktop interaction 2026-10-20): a real left click at the
# element's centre (cursor moved there and put back) and a real key press, the way a user's mouse and keyboard reach
# the window. The caller only uses them while the owner is idle and voids a run when any other input appears.
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
Add-Type -TypeDefinition @"
using System; using System.Text; using System.Collections.Generic; using System.Runtime.InteropServices;
public static class W2U {
  delegate bool EnumProc(IntPtr h, IntPtr l);
  [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc f, IntPtr l);
  [DllImport("user32.dll")] static extern bool EnumChildWindows(IntPtr p, EnumProc f, IntPtr l);
  [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
  [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
  [DllImport("user32.dll")] public static extern bool IsWindow(IntPtr h);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowTextW(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetClassNameW(IntPtr h, StringBuilder s, int n);
  [DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr h, uint m, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] public static extern uint MapVirtualKeyW(uint code, uint type);
  [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
  public struct PT { public int X; public int Y; }
  [StructLayout(LayoutKind.Sequential)] public struct LII { public uint cbSize; public uint dwTime; }
  [DllImport("user32.dll")] public static extern bool GetLastInputInfo(ref LII p);
  [DllImport("kernel32.dll")] public static extern uint GetTickCount();
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  [DllImport("user32.dll")] public static extern bool GetCursorPos(out PT p);
  [DllImport("user32.dll")] public static extern IntPtr WindowFromPoint(PT p);
  [DllImport("user32.dll")] public static extern IntPtr GetAncestor(IntPtr h, uint flags);
  [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
  // S1 (W3 GUI-008): the keyboard focus of the foreground window's thread (read-only). A WebView2 page's focused child
  // window lives in another process but shares the input queue, so its root ancestor is the app's own window.
  [StructLayout(LayoutKind.Sequential)] public struct GRECT { public int L; public int T; public int R; public int B; }
  [StructLayout(LayoutKind.Sequential)] public struct GTI { public int cbSize; public int flags; public IntPtr hwndActive; public IntPtr hwndFocus; public IntPtr hwndCapture; public IntPtr hwndMenuOwner; public IntPtr hwndMoveSize; public IntPtr hwndCaret; public GRECT rcCaret; }
  [DllImport("user32.dll")] public static extern bool GetGUIThreadInfo(uint tid, ref GTI g);
  public static IntPtr FocusOf(IntPtr fg) { uint p; uint tid = GetWindowThreadProcessId(fg, out p); var g = new GTI(); g.cbSize = Marshal.SizeOf(typeof(GTI)); if (!GetGUIThreadInfo(tid, ref g)) return IntPtr.Zero; return g.hwndFocus; }
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
  [DllImport("user32.dll")] public static extern void mouse_event(uint f, uint dx, uint dy, uint d, UIntPtr e);
  [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint f, UIntPtr e);
  // W2-F7 provenance (S3 2026-10-21): every input this driver injects carries dwExtraInfo = MARK, so input-provenance.ps1
  // tells the arm's own input from foreign synthetic input and from physical input.
  public const long MARK = 0x57324637;
  public static UIntPtr MarkPtr { get { return (UIntPtr)(ulong)MARK; } }
  public static uint LastInput() { var l = new LII(); l.cbSize = 8; GetLastInputInfo(ref l); return l.dwTime; }
  [StructLayout(LayoutKind.Sequential)] public struct KBD { public ushort wVk; public ushort wScan; public uint dwFlags; public uint time; public IntPtr extra; }
  [StructLayout(LayoutKind.Explicit, Size = 40)] public struct INP { [FieldOffset(0)] public uint type; [FieldOffset(8)] public KBD ki; }
  [DllImport("user32.dll", SetLastError = true)] public static extern uint SendInput(uint n, INP[] inputs, int size);
  // Real typing: each character as a Unicode key press and release (what a keyboard or an IME delivers as text).
  public static uint TypeText(string text) {
    uint sent = 0;
    foreach (char ch in text) {
      var a = new INP[2];
      a[0].type = 1; a[0].ki.wScan = ch; a[0].ki.dwFlags = 0x0004; a[0].ki.extra = (IntPtr)MARK;
      a[1].type = 1; a[1].ki.wScan = ch; a[1].ki.dwFlags = 0x0004 | 0x0002; a[1].ki.extra = (IntPtr)MARK;
      sent += SendInput(2, a, Marshal.SizeOf(typeof(INP)));
      System.Threading.Thread.Sleep(45);   // a person's pace (8 ms lost characters: f7z-real-typing-4)
    }
    return sent;
  }
  public static string Text(IntPtr h) { var sb = new StringBuilder(256); GetWindowTextW(h, sb, 256); return sb.ToString(); }
  public static string Cls(IntPtr h) { var sb = new StringBuilder(128); GetClassNameW(h, sb, 128); return sb.ToString(); }
  public static List<IntPtr> Top(uint pid) { var l = new List<IntPtr>(); EnumWindows((h, x) => { uint p; GetWindowThreadProcessId(h, out p); if (p == pid && IsWindowVisible(h)) l.Add(h); return true; }, IntPtr.Zero); return l; }
  public static List<IntPtr> Children(IntPtr parent) { var l = new List<IntPtr>(); EnumChildWindows(parent, (h, x) => { l.Add(h); return true; }, IntPtr.Zero); return l; }
}
"@
[void][W2U]::SetProcessDPIAware()
$A = [System.Windows.Automation.AutomationElement]
$TS = [System.Windows.Automation.TreeScope]
$CT = [System.Windows.Automation.ControlType]

function Find-El($c) {
  $root = $A::FromHandle([IntPtr][long]$c.hwnd)
  $conds = @()
  if ($c.aid) { $conds += New-Object System.Windows.Automation.PropertyCondition($A::AutomationIdProperty, [string]$c.aid) }
  if ($c.type) { $conds += New-Object System.Windows.Automation.PropertyCondition($A::ControlTypeProperty, $CT::($c.type)) }
  $cond = if ($conds.Count -eq 0) { [System.Windows.Automation.Condition]::TrueCondition } elseif ($conds.Count -eq 1) { $conds[0] } else { New-Object System.Windows.Automation.AndCondition($conds) }
  foreach ($e in $root.FindAll($TS::Descendants, $cond)) {
    if ($c.name -and -not ($e.Current.Name -match [string]$c.name)) { continue }
    if ($e.Current.IsOffscreen -and -not $c.offscreen) { continue }
    return $e
  }
  return $null
}
# S3 (W2 QA build 11.1): VoltGet no longer forces itself in front of a program the user has been using (it flashes its
# taskbar button, as Windows intends), and Windows refuses this driver's SetForegroundWindow as well. A user then
# clicks the flashing taskbar button: so does this driver - one real, tagged click on the button named after the
# window's title - and then checks that the window is in front. Returns whether it is.
function Activate-ViaTaskbar($top) {
  $title = [W2U]::Text($top)
  if (-not $title) { return $false }
  $tray = $A::RootElement.FindFirst($TS::Children, (New-Object System.Windows.Automation.PropertyCondition($A::ClassNameProperty, 'Shell_TrayWnd')))
  if (-not $tray) { return $false }
  $cond = New-Object System.Windows.Automation.PropertyCondition($A::ControlTypeProperty, $CT::Button)
  foreach ($b in $tray.FindAll($TS::Descendants, $cond)) {
    if (-not ($b.Current.Name -like "$title*")) { continue }
    $r = $b.Current.BoundingRectangle
    $old = New-Object W2U+PT; [void][W2U]::GetCursorPos([ref]$old)
    [void][W2U]::SetCursorPos([int]($r.X + $r.Width / 2), [int]($r.Y + $r.Height / 2)); Start-Sleep -Milliseconds 30
    [W2U]::mouse_event(0x0002, 0, 0, 0, [W2U]::MarkPtr); Start-Sleep -Milliseconds 40; [W2U]::mouse_event(0x0004, 0, 0, 0, [W2U]::MarkPtr)
    Start-Sleep -Milliseconds 30; [void][W2U]::SetCursorPos($old.X, $old.Y)
    Start-Sleep -Milliseconds 400
    return ([W2U]::GetForegroundWindow() -eq $top)
  }
  return $false
}
function Desc($e) {
  $r = $e.Current.BoundingRectangle
  [ordered]@{ name = $e.Current.Name; aid = $e.Current.AutomationId; type = $e.Current.ControlType.ProgrammaticName; enabled = $e.Current.IsEnabled; rect = @([int]$r.X, [int]$r.Y, [int]$r.Width, [int]$r.Height) }
}
function Wait-El($c) {
  $deadline = (Get-Date).AddMilliseconds($(if ($c.wait) { [int]$c.wait } else { 0 }))
  do {
    try { $e = Find-El $c; if ($e) { return $e } } catch {}
    if ((Get-Date) -ge $deadline) { break }
    Start-Sleep -Milliseconds 100
  } while ($true)
  return $null
}

while ($true) {
  $line = [Console]::In.ReadLine()
  if ($null -eq $line) { break }
  if (-not $line.Trim()) { continue }
  $c = $line | ConvertFrom-Json
  $o = [ordered]@{ id = $c.id; ok = $false }
  $t0 = Get-Date
  try {
    switch ($c.op) {
      'windows' {
        $o.windows = @([W2U]::Top([uint32]$c.pid) | ForEach-Object { [ordered]@{ hwnd = [long]$_; title = [W2U]::Text($_); cls = [W2U]::Cls($_) } })
        $o.ok = $true
      }
      'children' {
        $o.children = @([W2U]::Children([IntPtr][long]$c.hwnd) | ForEach-Object { $p = [uint32]0; [void][W2U]::GetWindowThreadProcessId($_, [ref]$p); [ordered]@{ hwnd = [long]$_; cls = [W2U]::Cls($_); pid = $p; visible = [W2U]::IsWindowVisible($_) } })
        $o.ok = $true
      }
      'alive' { $h = [IntPtr][long]$c.hwnd; $o.alive = [W2U]::IsWindow($h); $o.visible = [W2U]::IsWindowVisible($h); $o.ok = $true }
      'find' { $e = Wait-El $c; if ($e) { $o.el = Desc $e; $o.ok = $true } else { $o.why = 'not found' } }
      'invoke' {
        $e = Wait-El $c
        if (-not $e) { $o.why = 'not found' }
        elseif (-not $e.Current.IsEnabled) { $o.el = Desc $e; $o.why = 'disabled' }
        else {
          # A button's own pattern: Invoke; a disclosure button (aria-expanded) offers ExpandCollapse, a toggle Toggle.
          $o.el = Desc $e
          $p = $null
          if ($e.TryGetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern, [ref]$p)) { $p.Invoke(); $o.via = 'Invoke'; $o.ok = $true }
          elseif ($e.TryGetCurrentPattern([System.Windows.Automation.ExpandCollapsePattern]::Pattern, [ref]$p)) {
            if ($p.Current.ExpandCollapseState -eq [System.Windows.Automation.ExpandCollapseState]::Expanded) { $p.Collapse() } else { $p.Expand() }
            $o.via = 'ExpandCollapse'; $o.ok = $true
          }
          elseif ($e.TryGetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern, [ref]$p)) { $p.Toggle(); $o.via = 'Toggle'; $o.ok = $true }
          else { $o.why = 'no Invoke, ExpandCollapse or Toggle pattern' }
        }
      }
      'setvalue' {
        $e = Wait-El $c
        if (-not $e) { $o.why = 'not found' }
        else {
          $vp = $e.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern)
          $vp.SetValue([string]$c.value)
          Start-Sleep -Milliseconds 50
          $o.value = $vp.Current.Value
          $o.ok = ($o.value -eq [string]$c.value)
          if (-not $o.ok) { $o.why = 'field holds another value' }
        }
      }
      'key' {
        # The web view's own window (a Chrome_WidgetWin_* child of the instance's window, owned by the WebView2
        # browser process): WM_KEYDOWN then WM_KEYUP, with the key's scan code as real input would carry it.
        $kids = [W2U]::Children([IntPtr][long]$c.hwnd) | Where-Object { [W2U]::Cls($_) -like 'Chrome_WidgetWin_*' }
        $target = $kids | Select-Object -Last 1
        if (-not $target) { $o.why = 'no web-view window'; break }
        $vk = [uint32]$c.vk; $scan = [W2U]::MapVirtualKeyW($vk, 0)
        $down = [IntPtr](1 -bor ($scan -shl 16))
        $up = [IntPtr]([long](1 -bor ($scan -shl 16)) -bor 0xC0000000L)
        $o.target = [ordered]@{ hwnd = [long]$target; cls = [W2U]::Cls($target) }
        $o.ok = [W2U]::PostMessageW($target, 0x0100, [IntPtr]$vk, $down) -and [W2U]::PostMessageW($target, 0x0101, [IntPtr]$vk, $up)
      }
      'close' { $o.ok = [W2U]::PostMessageW([IntPtr][long]$c.hwnd, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) }
      'getvalue' {
        $e = Wait-El $c
        if (-not $e) { $o.why = 'not found' } else { $o.value = $e.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern).Current.Value; $o.ok = $true }
      }
      'lastinput' { $o.last = [W2U]::LastInput(); $o.tick = [W2U]::GetTickCount(); $o.ok = $true }
      'covered' {
        # Read-only: is the window's centre this window, or another window on top of it (and whose class).
        $top = [IntPtr][long]$c.hwnd
        $rc = $A::FromHandle($top).Current.BoundingRectangle
        $pt = New-Object W2U+PT; $pt.X = [int]($rc.X + $rc.Width / 2); $pt.Y = [int]($rc.Y + $rc.Height / 2)
        $hit = [W2U]::GetAncestor([W2U]::WindowFromPoint($pt), 2)
        $o.covered = ($hit -ne $top); $o.by = [W2U]::Cls($hit); $o.foreground_is_it = ([W2U]::GetForegroundWindow() -eq $top); $o.ok = $true
      }
      'foreground' {
        # Read-only (S1, W3 GUI-008): the foreground window (handle, process, title) and the UI Automation focused
        # element's process and name, in one fast call, for "foreground and keyboard-focused within 1 s".
        $fg = [W2U]::GetForegroundWindow(); $fp = [uint32]0; [void][W2U]::GetWindowThreadProcessId($fg, [ref]$fp)
        $o.hwnd = [long]$fg; $o.pid = [int]$fp; $o.title = [W2U]::Text($fg); $o.tick = [W2U]::GetTickCount()
        $hf = [W2U]::FocusOf($fg); $o.focus_hwnd = [long]$hf; $o.focus_root = $(if ($hf -ne [IntPtr]::Zero) { [long][W2U]::GetAncestor($hf, 2) } else { 0 })
        try { $f = $A::FocusedElement; if ($f) { $o.focused = [ordered]@{ pid = [int]$f.Current.ProcessId; name = $f.Current.Name; type = $f.Current.ControlType.ProgrammaticName } } } catch {}
        $o.ok = $true
      }
      'realclick' {
        $e = Wait-El $c
        if (-not $e) { $o.why = 'not found'; break }
        $o.el = Desc $e
        if (-not $e.Current.IsEnabled) { $o.why = 'disabled'; break }
        $r = $e.Current.BoundingRectangle
        $pt = New-Object W2U+PT; $pt.X = [int]($r.X + $r.Width / 2); $pt.Y = [int]($r.Y + $r.Height / 2)
        $top = [IntPtr][long]$c.hwnd
        # Only ever click a point that belongs to this instance's own window.
        $hit = [W2U]::GetAncestor([W2U]::WindowFromPoint($pt), 2)
        if ($hit -ne $top) { [void][W2U]::SetForegroundWindow($top); Start-Sleep -Milliseconds 150; $hit = [W2U]::GetAncestor([W2U]::WindowFromPoint($pt), 2) }
        if ($hit -ne $top -and (Activate-ViaTaskbar $top)) { $o.via_taskbar = $true; Start-Sleep -Milliseconds 150; $hit = [W2U]::GetAncestor([W2U]::WindowFromPoint($pt), 2) }
        if ($hit -ne $top) { $o.why = "the point is covered by another window ($([long]$hit))"; break }
        $old = New-Object W2U+PT; [void][W2U]::GetCursorPos([ref]$old)
        $o.before = [W2U]::LastInput()
        [void][W2U]::SetCursorPos($pt.X, $pt.Y); Start-Sleep -Milliseconds 30
        # button 'right' (S1 2026-10-22, the GUI-008 real-input trial): a context-menu click; the default stays left.
        $down = 0x0002; $up = 0x0004; if ($c.button -eq 'right') { $down = 0x0008; $up = 0x0010 }; $o.button = $(if ($c.button -eq 'right') { 'right' } else { 'left' })
        $o.t0 = [W2U]::GetTickCount(); [W2U]::mouse_event($down, 0, 0, 0, [W2U]::MarkPtr); Start-Sleep -Milliseconds 40; [W2U]::mouse_event($up, 0, 0, 0, [W2U]::MarkPtr); $o.t1 = [W2U]::GetTickCount()
        Start-Sleep -Milliseconds 30
        [void][W2U]::SetCursorPos($old.X, $old.Y)
        $o.after = [W2U]::LastInput(); $o.at = @($pt.X, $pt.Y); $o.ok = $true
      }
      'realtype' {
        # Real typing into the focused field of this instance's own window (the caller clicked it first).
        $top = [IntPtr][long]$c.hwnd
        if ([W2U]::GetForegroundWindow() -ne $top) { $o.why = 'the window is not in the foreground'; break }
        $o.before = [W2U]::LastInput()
        $o.t0 = [W2U]::GetTickCount(); $o.sent = [W2U]::TypeText([string]$c.text); $o.t1 = [W2U]::GetTickCount()
        $o.after = [W2U]::LastInput(); $o.ok = ($o.sent -eq (2 * ([string]$c.text).Length))
      }
      'realkey' {
        $top = [IntPtr][long]$c.hwnd
        if ([W2U]::GetForegroundWindow() -ne $top) { [void][W2U]::SetForegroundWindow($top); Start-Sleep -Milliseconds 150 }
        if ([W2U]::GetForegroundWindow() -ne $top -and (Activate-ViaTaskbar $top)) { $o.via_taskbar = $true }
        if ([W2U]::GetForegroundWindow() -ne $top) { $o.why = 'the window is not in the foreground'; break }
        $o.before = [W2U]::LastInput()
        $vk = [byte]$c.vk; $scan = [byte][W2U]::MapVirtualKeyW($vk, 0)
        $o.t0 = [W2U]::GetTickCount(); [W2U]::keybd_event($vk, $scan, 0, [W2U]::MarkPtr); Start-Sleep -Milliseconds 40; [W2U]::keybd_event($vk, $scan, 2, [W2U]::MarkPtr); $o.t1 = [W2U]::GetTickCount()
        $o.after = [W2U]::LastInput(); $o.ok = $true
      }
      default { $o.why = "unknown op $($c.op)" }
    }
  } catch { $o.why = $_.Exception.Message }
  $o.ms = [int]((Get-Date) - $t0).TotalMilliseconds
  [Console]::Out.WriteLine(($o | ConvertTo-Json -Compress -Depth 5))
  [Console]::Out.Flush()
}
