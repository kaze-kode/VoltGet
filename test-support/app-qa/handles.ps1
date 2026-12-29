# SPDX-License-Identifier: AGPL-3.0-only
# Handle census for one process: counts by object type (Event, File, Section,
# Thread, ALPC Port, ...), plus GDI/USER objects. Usage:
#   powershell -File handles.ps1 -ProcessId 1234   -> one JSON line
param([Parameter(Mandatory)][int]$ProcessId, [string]$Detail)

if (-not ('HandleCensus' -as [type])) {
Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;

public static class HandleCensus {
    [DllImport("ntdll.dll")] static extern int NtQuerySystemInformation(int cls, IntPtr buf, int len, out int ret);
    [DllImport("ntdll.dll")] static extern int NtQueryObject(IntPtr h, int cls, IntPtr buf, int len, out int ret);
    [DllImport("user32.dll")] static extern int GetGuiResources(IntPtr h, int flags);
    [DllImport("kernel32.dll")] static extern IntPtr OpenProcess(int access, bool inherit, int pid);
    [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr h);

    static Dictionary<int, string> TypeNames() {
        var names = new Dictionary<int, string>();
        int len = 1 << 16, ret;
        IntPtr buf = Marshal.AllocHGlobal(len);
        try {
            int st;
            while ((st = NtQueryObject(IntPtr.Zero, 3, buf, len, out ret)) == unchecked((int)0xC0000004)) {
                Marshal.FreeHGlobal(buf); len *= 2; buf = Marshal.AllocHGlobal(len);
            }
            if (st != 0) return names;
            int count = Marshal.ReadInt32(buf);
            IntPtr p = buf + IntPtr.Size; // OBJECT_TYPES_INFORMATION header, aligned
            for (int i = 0; i < count; i++) {
                // OBJECT_TYPE_INFORMATION starts with UNICODE_STRING TypeName.
                short nameLen = Marshal.ReadInt16(p);
                short maxLen = Marshal.ReadInt16(p, 2);
                IntPtr namePtr = Marshal.ReadIntPtr(p, IntPtr.Size);
                string name = Marshal.PtrToStringUni(namePtr, nameLen / 2);
                // TypeIndex is a UCHAR at offset 0x5A (x64) in OBJECT_TYPE_INFORMATION.
                int typeIndex = Marshal.ReadByte(p, 0x5A);
                names[typeIndex] = name;
                int structLen = 0x68; // sizeof(OBJECT_TYPE_INFORMATION) on x64
                long next = (long)p + structLen + ((maxLen + 7) & ~7);
                p = new IntPtr(next);
            }
        } finally { Marshal.FreeHGlobal(buf); }
        return names;
    }

    [DllImport("kernel32.dll")] static extern bool DuplicateHandle(IntPtr srcProc, IntPtr src, IntPtr dstProc, out IntPtr dst, int access, bool inherit, int opts);
    [DllImport("kernel32.dll")] static extern IntPtr GetCurrentProcess();
    [DllImport("kernel32.dll")] static extern int GetProcessId(IntPtr h);
    [DllImport("kernel32.dll")] static extern bool GetExitCodeProcess(IntPtr h, out int code);
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)] static extern bool QueryFullProcessImageNameW(IntPtr h, int flags, System.Text.StringBuilder buf, ref int size);

    // The objects behind one type's handles: for Process handles, which
    // process (and whether it has exited); for others, the object's name.
    public static string Detail(int pid, string wanted) {
        var names = TypeNames();
        int len = 1 << 20, ret, st;
        IntPtr buf = Marshal.AllocHGlobal(len);
        var counts = new SortedDictionary<string, int>();
        IntPtr target = OpenProcess(0x0040 | 0x1000, false, pid); // PROCESS_DUP_HANDLE | QUERY_LIMITED
        try {
            while ((st = NtQuerySystemInformation(64, buf, len, out ret)) == unchecked((int)0xC0000004)) {
                Marshal.FreeHGlobal(buf); len = Math.Max(len * 2, ret + 65536); buf = Marshal.AllocHGlobal(len);
            }
            long n = Marshal.ReadInt64(buf);
            IntPtr e = buf + 16;
            for (long i = 0; i < n; i++, e += 40) {
                if (Marshal.ReadInt64(e, 8) != pid) continue;
                int ti = Marshal.ReadInt16(e, 30) & 0xFFFF;
                string tn; if (!names.TryGetValue(ti, out tn) || tn != wanted) continue;
                IntPtr hv = Marshal.ReadIntPtr(e, 16);
                IntPtr dup;
                string key = "?";
                if (DuplicateHandle(target, hv, GetCurrentProcess(), out dup, 0, false, 2)) { // DUPLICATE_SAME_ACCESS
                    if (wanted == "Process") {
                        int code; GetExitCodeProcess(dup, out code);
                        var sb = new System.Text.StringBuilder(1024); int sz = 1024;
                        string img = QueryFullProcessImageNameW(dup, 0, sb, ref sz) ? System.IO.Path.GetFileName(sb.ToString()) : "?";
                        key = img + (code == 259 ? "" : " (exited)") + (GetProcessId(dup) == pid ? " [self]" : "");
                    } else {
                        int r2; IntPtr nb = Marshal.AllocHGlobal(2048);
                        if (NtQueryObject(dup, 1, nb, 2048, out r2) == 0) {
                            short l = Marshal.ReadInt16(nb);
                            key = l > 0 ? Marshal.PtrToStringUni(Marshal.ReadIntPtr(nb, IntPtr.Size), l / 2) : "(unnamed)";
                        }
                        Marshal.FreeHGlobal(nb);
                    }
                    CloseHandle(dup);
                }
                int c; counts.TryGetValue(key, out c); counts[key] = c + 1;
            }
        } finally { Marshal.FreeHGlobal(buf); CloseHandle(target); }
        var parts = new List<string>();
        foreach (var kv in counts) parts.Add("\"" + kv.Key.Replace("\\", "/").Replace("\"", "") + "\":" + kv.Value);
        return "{" + string.Join(",", parts) + "}";
    }

    public static string Census(int pid) {
        int len = 1 << 20, ret, st;
        IntPtr buf = Marshal.AllocHGlobal(len);
        var byType = new SortedDictionary<string, int>();
        int total = 0;
        try {
            while ((st = NtQuerySystemInformation(64, buf, len, out ret)) == unchecked((int)0xC0000004)) {
                Marshal.FreeHGlobal(buf); len = Math.Max(len * 2, ret + 65536); buf = Marshal.AllocHGlobal(len);
            }
            if (st != 0) return "{\"error\":" + st + "}";
            var names = TypeNames();
            long n = Marshal.ReadInt64(buf);
            // SYSTEM_HANDLE_INFORMATION_EX: NumberOfHandles, Reserved, then entries of 40 bytes on x64.
            IntPtr e = buf + 16;
            for (long i = 0; i < n; i++, e += 40) {
                long owner = Marshal.ReadInt64(e, 8);
                if (owner != pid) continue;
                int ti = Marshal.ReadInt16(e, 30) & 0xFFFF; // ObjectTypeIndex (USHORT at +30)
                string tn;
                if (!names.TryGetValue(ti, out tn)) tn = "type" + ti;
                int c; byType.TryGetValue(tn, out c); byType[tn] = c + 1;
                total++;
            }
        } finally { Marshal.FreeHGlobal(buf); }
        IntPtr ph = OpenProcess(0x1000, false, pid); // PROCESS_QUERY_LIMITED_INFORMATION
        int gdi = GetGuiResources(ph, 0), user = GetGuiResources(ph, 1);
        CloseHandle(ph);
        var parts = new List<string>();
        foreach (var kv in byType) parts.Add("\"" + kv.Key.Replace("\"", "") + "\":" + kv.Value);
        return "{\"total\":" + total + ",\"gdi\":" + gdi + ",\"user\":" + user + ",\"types\":{" + string.Join(",", parts) + "}}";
    }
}
'@
}
if ($Detail) { [HandleCensus]::Detail($ProcessId, $Detail) } else { [HandleCensus]::Census($ProcessId) }

