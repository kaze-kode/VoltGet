# SPDX-License-Identifier: AGPL-3.0-only
# W2-F7 input provenance (Session 3, 2026-10-21; owner directive: "instrument the test harness to distinguish injected
# keyboard/mouse events from physical user input, using the appropriate Windows input-event flags").
# A long-running helper like uia-drive.ps1: one JSON command per stdin line, one JSON answer per stdout line (with id).
# It installs low-level keyboard and mouse hooks (WH_KEYBOARD_LL / WH_MOUSE_LL) on its own message-loop thread and
# records, for every input event the system delivers, WHERE it came from:
#   own       injected (LLKHF_INJECTED / LLMHF_INJECTED) and tagged dwExtraInfo = 0x57324637 ('W2F7') by uia-drive.ps1
#   foreign   injected, not tagged: synthetic input of another program (e.g. a SendInput/keybd_event at app start)
#   physical  not injected: a real keyboard/mouse (or remote-desktop) event, i.e. a person at the machine
# Privacy: for PHYSICAL events only the kind (key/mouse), the message (down/up/move/wheel) and the time are kept - no
# key code, no scan code, no position. Key codes and flags are kept only for injected events.
# Nothing is blocked or changed: every hook call goes straight to CallNextHookEx. The hook callback only appends to a
# list (low-level hooks that answer slowly are dropped by Windows; liveness is proven by the caller's own tagged input
# appearing, and by 'probe').
#   ops: start | tick | events {since?} | probe | stop
#   probe: two injected, tagged mouse moves, +1 px then -1 px (a 0 px move never reaches low-level hooks) - proves
#   the hook sees input now; the cursor ends where it was.
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @"
using System; using System.Collections.Generic; using System.Runtime.InteropServices; using System.Threading;
public static class W2P {
  public const long MARK = 0x57324637;
  [StructLayout(LayoutKind.Sequential)] struct KB { public uint vk; public uint scan; public uint flags; public uint time; public UIntPtr extra; }
  [StructLayout(LayoutKind.Sequential)] struct MS { public int x; public int y; public uint data; public uint flags; public uint time; public UIntPtr extra; }
  [StructLayout(LayoutKind.Sequential)] struct MSG { public IntPtr h; public uint m; public UIntPtr w; public IntPtr l; public uint t; public int x; public int y; }
  [StructLayout(LayoutKind.Sequential)] public struct MI { public int dx; public int dy; public uint data; public uint flags; public uint time; public UIntPtr extra; }
  [StructLayout(LayoutKind.Explicit, Size = 40)] public struct INP { [FieldOffset(0)] public uint type; [FieldOffset(8)] public MI mi; }
  delegate IntPtr HookProc(int code, IntPtr w, IntPtr l);
  [DllImport("user32.dll", SetLastError = true)] static extern IntPtr SetWindowsHookExW(int id, HookProc p, IntPtr mod, uint tid);
  [DllImport("user32.dll")] static extern IntPtr CallNextHookEx(IntPtr h, int code, IntPtr w, IntPtr l);
  [DllImport("user32.dll")] static extern bool UnhookWindowsHookEx(IntPtr h);
  [DllImport("user32.dll")] static extern int GetMessageW(out MSG m, IntPtr h, uint a, uint b);
  [DllImport("user32.dll")] static extern bool PostThreadMessageW(uint tid, uint m, UIntPtr w, IntPtr l);
  [DllImport("kernel32.dll", CharSet = CharSet.Unicode)] static extern IntPtr GetModuleHandleW(string n);
  [DllImport("kernel32.dll")] static extern uint GetCurrentThreadId();
  [DllImport("kernel32.dll")] public static extern uint GetTickCount();
  [DllImport("user32.dll", SetLastError = true)] public static extern uint SendInput(uint n, INP[] i, int size);
  public class Ev { public long seq; public uint time; public string kind; public uint msg; public string src; public uint vk; public uint scan; public uint flags; }
  static readonly List<Ev> evs = new List<Ev>();
  static long seq = 0;
  static HookProc kp, mp;
  static IntPtr kh = IntPtr.Zero, mh = IntPtr.Zero;
  static uint tid = 0;
  public static int Err = 0;
  public static uint StartTick = 0;
  static void Add(Ev e) { lock (evs) { e.seq = ++seq; evs.Add(e); } }
  static IntPtr OnKey(int code, IntPtr w, IntPtr l) {
    if (code >= 0) {
      try {
        var k = (KB)Marshal.PtrToStructure(l, typeof(KB));
        bool inj = (k.flags & 0x10) != 0;               // LLKHF_INJECTED
        bool own = inj && (long)k.extra.ToUInt64() == MARK;
        var e = new Ev { time = k.time, kind = "key", msg = (uint)w.ToInt64(), src = own ? "own" : inj ? "foreign" : "physical" };
        if (inj) { e.vk = k.vk; e.scan = k.scan; e.flags = k.flags; }
        Add(e);
      } catch { }
    }
    return CallNextHookEx(IntPtr.Zero, code, w, l);
  }
  static IntPtr OnMouse(int code, IntPtr w, IntPtr l) {
    if (code >= 0) {
      try {
        var m = (MS)Marshal.PtrToStructure(l, typeof(MS));
        bool inj = (m.flags & 0x1) != 0;                // LLMHF_INJECTED
        bool own = inj && (long)m.extra.ToUInt64() == MARK;
        var e = new Ev { time = m.time, kind = "mouse", msg = (uint)w.ToInt64(), src = own ? "own" : inj ? "foreign" : "physical" };
        if (inj) e.flags = m.flags;
        Add(e);
      } catch { }
    }
    return CallNextHookEx(IntPtr.Zero, code, w, l);
  }
  public static bool Start() {
    if (tid != 0) return kh != IntPtr.Zero && mh != IntPtr.Zero;
    kp = OnKey; mp = OnMouse;
    var ready = new ManualResetEvent(false);
    var t = new Thread(() => {
      tid = GetCurrentThreadId();
      var mod = GetModuleHandleW(null);
      kh = SetWindowsHookExW(13, kp, mod, 0);
      if (kh == IntPtr.Zero) Err = Marshal.GetLastWin32Error();
      mh = SetWindowsHookExW(14, mp, mod, 0);
      if (mh == IntPtr.Zero && Err == 0) Err = Marshal.GetLastWin32Error();
      StartTick = GetTickCount();
      ready.Set();
      MSG msg;
      while (GetMessageW(out msg, IntPtr.Zero, 0, 0) > 0) { }
      if (kh != IntPtr.Zero) UnhookWindowsHookEx(kh);
      if (mh != IntPtr.Zero) UnhookWindowsHookEx(mh);
    });
    t.IsBackground = true;
    t.Start();
    ready.WaitOne(5000);
    return kh != IntPtr.Zero && mh != IntPtr.Zero;
  }
  public static void Stop() { if (tid != 0) PostThreadMessageW(tid, 0x0012, UIntPtr.Zero, IntPtr.Zero); }
  public static Ev[] Since(long s) { lock (evs) { return evs.FindAll(e => e.seq > s).ToArray(); } }
  public static uint Probe() {
    // A move of 0 px never reaches low-level hooks (tested 2026-10-21): +1 px then -1 px, the cursor ends where it was.
    var a = new INP[2];
    a[0].type = 0; a[0].mi.dx = 1; a[0].mi.flags = 0x0001; a[0].mi.extra = (UIntPtr)(ulong)MARK;   // MOUSEEVENTF_MOVE
    a[1].type = 0; a[1].mi.dx = -1; a[1].mi.flags = 0x0001; a[1].mi.extra = (UIntPtr)(ulong)MARK;
    return SendInput(2, a, Marshal.SizeOf(typeof(INP)));
  }
}
"@
while ($true) {
  $line = [Console]::In.ReadLine()
  if ($null -eq $line) { break }
  if (-not $line.Trim()) { continue }
  $c = $line | ConvertFrom-Json
  $o = [ordered]@{ id = $c.id; ok = $false }
  try {
    switch ($c.op) {
      'start' { $o.ok = [W2P]::Start(); $o.err = [W2P]::Err; $o.start_tick = [W2P]::StartTick; $o.tick = [W2P]::GetTickCount() }
      'tick' { $o.tick = [W2P]::GetTickCount(); $o.ok = $true }
      'probe' { $o.t0 = [W2P]::GetTickCount(); $o.sent = [W2P]::Probe(); Start-Sleep -Milliseconds 100; $o.ok = ($o.sent -eq 2) }
      'events' {
        $since = 0; if ($null -ne $c.since) { $since = [long]$c.since }
        $o.events = @([W2P]::Since($since) | ForEach-Object { [ordered]@{ seq = $_.seq; time = $_.time; kind = $_.kind; msg = $_.msg; src = $_.src; vk = $_.vk; scan = $_.scan; flags = $_.flags } })
        $o.tick = [W2P]::GetTickCount(); $o.ok = $true
      }
      'stop' { [W2P]::Stop(); $o.ok = $true }
      default { $o.why = "unknown op $($c.op)" }
    }
  } catch { $o.why = $_.Exception.Message }
  [Console]::Out.WriteLine(($o | ConvertTo-Json -Compress -Depth 5))
  [Console]::Out.Flush()
}
[W2P]::Stop()
