# Standalone Windows PowerShell 5.1 probe. Emit only allowlisted metadata.
param([switch]$DesktopOnly)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$result = [ordered]@{
    status = 'ok'
    windowsVersion = $null
    gpuDrivers = $null
    freeMiB = $null
    screens = $null
    interactive = $null
    foreground = $null
    inputDown = $null
}

function Get-NumericVersion([string]$Value) {
    if ($Value -match '^[0-9]+\.[0-9]+\.[0-9]+(\.[0-9]+)?$') { return $Value }
}

function Get-ServiceSnapshot {
    Get-CimInstance Win32_Service -Filter "Name='TailnetDeskSvc'" -Property State,ProcessId,StartName
}

function Get-ImagePath($Process) {
    if ($Process.ExecutablePath) { return $Process.ExecutablePath }
    # CIM may omit the LocalSystem image even when limited queries are allowed.
    if (-not ('LabProcess' -as [type])) {
        Add-Type -TypeDefinition @'
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;
public static class LabProcess {
    const uint PROCESS_QUERY_LIMITED_INFORMATION = 0x1000;
    [DllImport("kernel32")]
    static extern SafeProcessHandle OpenProcess(uint access, bool inherit, uint id);
    [DllImport("kernel32", CharSet=CharSet.Unicode, ExactSpelling=true)]
    static extern bool QueryFullProcessImageNameW(SafeProcessHandle process, uint flags,
        StringBuilder path, ref int length);

    public static string ImagePath(uint id) {
        using (var handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, id)) {
            if (handle.IsInvalid) return null;
            int length = 32768;
            var path = new StringBuilder(length);
            return QueryFullProcessImageNameW(handle, 0, path, ref length) ? path.ToString() : null;
        }
    }
}
'@
    }
    return [LabProcess]::ImagePath($Process.ProcessId)
}

function Get-RunningBinary($Process, [string]$RelativePath, [switch]$Service) {
    $unknown = @{ state = 'unknown' }
    if (!$Process.ProcessId -or !$Process.CreationDate) { return $unknown }
    $root = [Environment]::GetFolderPath([Environment+SpecialFolder]::ProgramFiles)
    $file = Join-Path $root "TailnetDesk\$RelativePath"
    if ((Get-ImagePath $Process) -ne $file) { return $unknown }
    $info = [Diagnostics.FileVersionInfo]::GetVersionInfo($file)
    $hash = (Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash
    # Bracket the SCM recheck with process snapshots to reject restarts and PID reuse.
    if ($Service) {
        $owner = Get-ServiceSnapshot
        if ($owner.State -ne 'Running' -or $owner.StartName -ne 'LocalSystem' -or
            $owner.ProcessId -ne $Process.ProcessId) { return $unknown }
    }
    $current = Get-CimInstance Win32_Process -Filter "ProcessId=$($Process.ProcessId)" -Property $fields
    if ($current.ProcessId -ne $Process.ProcessId -or $current.CreationDate -ne $Process.CreationDate -or
        (Get-ImagePath $current) -ne $file) { return $unknown }
    return @{
        state = 'running'
        version = Get-NumericVersion $info.ProductVersion
        sha256 = $hash
    }
}

if ($DesktopOnly) {
    $result.elevated = $null
} else {
    $result.app = @{ state = 'unknown' }
    $result.service = @{ state = 'unknown' }
    $result.clipboard = 'unknown'
    $fields = 'ProcessId','SessionId','CreationDate','ExecutablePath'
    try {
        $session = [Diagnostics.Process]::GetCurrentProcess().SessionId
        $apps = @(Get-CimInstance Win32_Process -Filter "Name='tailnet-desk.exe' AND SessionId=$session" -Property $fields)
        if ($apps.Count -eq 0) { $result.app = @{ state = 'absent' } }
        if ($apps.Count -eq 1) { $result.app = Get-RunningBinary $apps[0] 'tailnet-desk.exe' }
    } catch {}

    try {
        $svc = Get-ServiceSnapshot
        $workers = @(Get-CimInstance Win32_Process -Filter "Name='tailnet-desk-svc.exe'" -Property $fields)
        if (!$workers.Count) {
            if (!$svc) { $result.service = @{ state = 'absent' } }
            elseif ($svc.State -eq 'Stopped' -and $svc.ProcessId -eq 0) { $result.service = @{ state = 'stopped' } }
        } elseif ($svc.State -eq 'Running' -and $svc.StartName -eq 'LocalSystem') {
            # Session helpers share the image name. Only the SCM process identifies the service.
            $parent = @($workers | Where-Object { $_.ProcessId -eq $svc.ProcessId -and $_.SessionId -eq 0 })
            if ($parent.Count -eq 1) {
                $result.service = Get-RunningBinary $parent[0] 'Service\tailnet-desk-svc.exe' -Service
            }
        }
    } catch {}
}

try {
    $os = Get-CimInstance Win32_OperatingSystem -Property Version,FreePhysicalMemory
    $result.windowsVersion = Get-NumericVersion $os.Version
    if ($null -ne $os.FreePhysicalMemory) { $result.freeMiB = [Math]::Floor($os.FreePhysicalMemory / 1024) }
} catch {}
try {
    $drivers = @()
    foreach ($gpu in (Get-CimInstance Win32_VideoController -Property DriverVersion)) {
        $drivers += (Get-NumericVersion $gpu.DriverVersion)
    }
    $result.gpuDrivers = $drivers
} catch {}

try {
    if (-not ('LabDesktop' -as [type])) {
        Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
public static class LabDesktop {
    [StructLayout(LayoutKind.Sequential)]
    public struct Rect { public int left, top, right, bottom; }
    [StructLayout(LayoutKind.Sequential)]
    struct MonitorInfo { public int size; public Rect screen, work; public uint flags; }
    [DllImport("user32", ExactSpelling=true)]
    static extern bool GetMonitorInfoW(IntPtr monitor, ref MonitorInfo info);
    delegate bool Callback(IntPtr monitor, IntPtr dc, ref Rect bounds, IntPtr data);
    [DllImport("user32")] static extern bool EnumDisplayMonitors(IntPtr dc, IntPtr clip, Callback visit, IntPtr data);
    [DllImport("user32")] static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
    [DllImport("shcore")] static extern int GetDpiForMonitor(IntPtr monitor, int type, out uint x, out uint y);
    [DllImport("kernel32")] static extern uint GetCurrentThreadId();
    [DllImport("wtsapi32")] static extern bool WTSQuerySessionInformationW(IntPtr server, int session, int info, out IntPtr buffer, out int size);
    [DllImport("wtsapi32")] static extern void WTSFreeMemory(IntPtr buffer);
    [DllImport("user32")] static extern IntPtr GetThreadDesktop(uint thread);
    [DllImport("user32")] static extern bool GetUserObjectInformationW(IntPtr obj, int index, out int value, int size, out int needed);
    [DllImport("user32")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32")] static extern short GetAsyncKeyState(int key);
    [DllImport("kernel32")] static extern void SetLastError(uint error);
    [DllImport("user32", SetLastError=true)] static extern int CountClipboardFormats();

    [DllImport("advapi32")]
    static extern bool GetTokenInformation(IntPtr token, int kind, out int value, int size, out int needed);

    public static bool? Elevated() {
        // TokenElevation reports the effective token, including UAC filtering.
        using (var identity = System.Security.Principal.WindowsIdentity.GetCurrent()) {
            int elevated, needed;
            if (!GetTokenInformation(identity.Token, 20, out elevated, 4, out needed) || needed != 4) return null;
            return elevated != 0;
        }
    }
    public static bool? Interactive() {
        int active, needed;
        IntPtr buffer;
        // WTSConnectState for the current session must be WTSActive.
        if (!WTSQuerySessionInformationW(IntPtr.Zero, -1, 8, out buffer, out needed)) return null;
        try {
            if (needed < 4 || buffer == IntPtr.Zero) return null;
            if (Marshal.ReadInt32(buffer) != 0) return false;
        } finally { WTSFreeMemory(buffer); }
        // UOI_IO reports whether this thread's desktop receives input.
        if (!GetUserObjectInformationW(GetThreadDesktop(GetCurrentThreadId()), 6, out active, 4, out needed)) return null;
        return Environment.UserInteractive && active != 0;
    }
    public static bool InputDown() {
        // Mouse buttons, left/right Windows, Shift, Control and Alt only.
        foreach (int key in new int[]{1,2,4,5,6,91,92,160,161,162,163,164,165})
            if (GetAsyncKeyState(key) < 0) return true;
        return false;
    }
    public static string Clipboard() {
        SetLastError(0);
        int count = CountClipboardFormats();
        if (count > 0) return "present";
        return Marshal.GetLastWin32Error() == 0 ? "empty" : "unknown";
    }
    public static object[] Screens() {
        // Scope per-monitor awareness to this thread and restore it even on failure.
        IntPtr previous = SetThreadDpiAwarenessContext(new IntPtr(-4));
        if (previous == IntPtr.Zero) return null;
        try {
            var screens = new List<object>();
            Callback visit = delegate(IntPtr monitor, IntPtr dc, ref Rect r, IntPtr data) {
                uint x, y;
                if (GetDpiForMonitor(monitor, 0, out x, out y) != 0 || x == 0 || x != y) return false;
                var info = new MonitorInfo { size = Marshal.SizeOf(typeof(MonitorInfo)) };
                if (!GetMonitorInfoW(monitor, ref info)) return false;
                var bounds = info.screen;
                if (r.left != bounds.left || r.top != bounds.top || r.right != bounds.right || r.bottom != bounds.bottom)
                    return false;
                screens.Add(new { x = r.left, y = r.top, primary = (info.flags & 1) != 0,
                    width = r.right-r.left, height = r.bottom-r.top, dpi = x, scale = (x*100+48)/96 });
                return true;
            };
            if (!EnumDisplayMonitors(IntPtr.Zero, IntPtr.Zero, visit, IntPtr.Zero)) return null;
            return screens.ToArray();
        } finally { SetThreadDpiAwarenessContext(previous); }
    }
}
'@
    }
    $result.interactive = [LabDesktop]::Interactive()
    if ($result.interactive -eq $true) {
        $result.foreground = [LabDesktop]::GetForegroundWindow() -ne [IntPtr]::Zero
        $result.inputDown = [LabDesktop]::InputDown()
        if (!$DesktopOnly) { $result.clipboard = [LabDesktop]::Clipboard() }
    }
} catch {}
if ($DesktopOnly) {
    try { $result.elevated = [LabDesktop]::Elevated() } catch {}
}
try { $result.screens = [LabDesktop]::Screens() } catch {}

$result | ConvertTo-Json -Depth 5 -Compress
