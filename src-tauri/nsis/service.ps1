# Embedded by NSIS. No paths, service names or shell commands come from the installer UI.
[CmdletBinding()]
param([Parameter(Mandatory)][ValidateSet('Install','Remove')][string]$Action, [switch]$OptIn,
    [Parameter(Mandatory)][ValidatePattern('^[a-fA-F0-9]{64}\z')][string]$ExpectedHash)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if (![Environment]::Is64BitProcess) { throw 'Use native 64-bit Windows PowerShell' }
# Resolve only inbox modules and compile native helpers exclusively inside
# the protected stage created by the NSIS transaction.
$env:PSModulePath = [IO.Path]::Combine($PSHOME, 'Modules')
function Assert-ServiceStage([string]$Path) {
    $dir = [IO.DirectoryInfo]::new($Path)
    if (!$dir.Exists -or $dir.Parent.FullName -ne [Environment]::GetFolderPath('ProgramFiles') -or
        $dir.Name -notmatch '\.tmp\.tnd\z' -or ($dir.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw 'Unexpected service staging path'
    }
    Assert-ServiceStageAcl $dir.GetAccessControl()
}

function Assert-ServiceStageAcl([Security.AccessControl.DirectorySecurity]$acl) {
    $admin = 'S-1-5-32-544'
    $system = 'S-1-5-18'
    if (!$acl.AreAccessRulesProtected -or $acl.GetOwner([Security.Principal.SecurityIdentifier]).Value -notin $admin,$system) {
        throw 'Unprotected service staging directory'
    }
    $rules = $acl.GetAccessRules($true,$true,[Security.Principal.SecurityIdentifier])
    if ($rules.Count -ne 2) { throw 'Unexpected staging permissions' }
    foreach ($rule in $rules) {
        if ($rule.IdentityReference.Value -notin $admin,$system -or $rule.AccessControlType -ne 'Allow' -or
            $rule.InheritanceFlags -ne 'ContainerInherit, ObjectInherit' -or $rule.FileSystemRights -ne 'FullControl') {
            throw 'Invalid service staging permissions'
        }
    }
}

function Open-ServicePayload([string]$Path,[string]$Digest) {
    if ([IO.File]::GetAttributes($Path) -band ([IO.FileAttributes]::ReparsePoint -bor [IO.FileAttributes]::Directory)) {
        throw 'Refusing a redirected service payload'
    }
    $file = [IO.File]::Open($Path,'Open','Read','Read')
    $sha = [Security.Cryptography.SHA256]::Create()
    try {
        $actual = [BitConverter]::ToString($sha.ComputeHash($file)).Replace('-','')
        if (!$file.Length -or $actual -ne $Digest) { throw 'Service payload digest mismatch' }
        return $file
    } catch {
        $file.Dispose()
        throw
    } finally { $sha.Dispose() }
}

Assert-ServiceStage $PSScriptRoot
$env:TEMP = $env:TMP = $PSScriptRoot
$name = 'TailnetDeskSvc'
$sc = Join-Path ([Environment]::SystemDirectory) 'sc.exe'
$base = Join-Path ([Environment]::GetFolderPath('ProgramFiles')) 'TailnetDesk'
$directory = Join-Path $base 'Service'
$exe = Join-Path $directory 'tailnet-desk-svc.exe'
$backup = "$exe.previous"
$payload = Join-Path $PSScriptRoot 'tailnet-desk-svc.exe'
$image = '"' + $exe + '" --service'
$policy = 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System'
$marker = 'HKLM:\SOFTWARE\TailnetDesk\InstallState'
$value = 'SoftwareSASGeneration'

function Invoke-ServiceControl([string[]]$Arguments, [int[]]$Allowed = @(0)) {
    & $sc @Arguments | Out-Host
    $code = $LASTEXITCODE
    if ($code -eq 1072) { throw 'SCM 1072: pending deletion' }
    if ($code -notin $Allowed) { throw "SCM $($Arguments[0]) failed ($code)" }
}

function Get-ServiceRecord {
    $timer = [Diagnostics.Stopwatch]::StartNew()
    do {
        & $sc query $name | Out-Null
        $code = $LASTEXITCODE
        if ($code -eq 1060) { return $null }
        if ($code -eq 0) {
            $record = Get-CimInstance Win32_Service -Filter "Name='TailnetDeskSvc'"
            if (!$record -or $record.PathName -ne $image -or $record.StartName -ne 'LocalSystem') {
                throw 'Unexpected service owner or path'
            }
            return $record
        }
        if ($code -ne 1072) { throw "SCM query failed ($code)" }
        Start-Sleep -Milliseconds 200
    } while ($timer.Elapsed.TotalSeconds -lt 10)
    throw 'SCM 1072: pending deletion'
}

function Wait-ServiceState([string]$State) {
    $timer = [Diagnostics.Stopwatch]::StartNew()
    do {
        $controller = Get-Service -Name $name
        try { if ($controller.Status.ToString() -eq $State) { return } }
        finally { $controller.Dispose() }
        Start-Sleep -Milliseconds 200
    } while ($timer.Elapsed.TotalSeconds -lt 10)
    throw "Timed out waiting for $State"
}

function Stop-DeskService {
    Invoke-ServiceControl -Arguments @('stop',$name) -Allowed @(0,1061,1062)
    Wait-ServiceState 'Stopped'
}

function Start-DeskService {
    Invoke-ServiceControl -Arguments @('start',$name) -Allowed @(0,1056)
    Wait-ServiceState 'Running'
}

function Remove-DeskService {
    Invoke-ServiceControl -Arguments @('delete',$name) -Allowed @(0,1060)
    if ($null -ne (Get-ServiceRecord)) { throw 'Service still present' }
}

function Test-LegacyConsent {
    # Only a previous TailnetDesk opt-in owns a restore baseline. An administrator's
    # system-wide SAS policy alone does not grant this application UAC control.
    if (!(Test-Path -LiteralPath $marker)) { return $false }
    $saved = Get-ItemProperty -LiteralPath $marker
    if ($saved.PSObject.Properties['AllowUacControl'] -or
        !$saved.PSObject.Properties['Prior'] -or !$saved.PSObject.Properties['Present'] -or
        $saved.Prior -notin 0,2 -or $saved.Present -notin 0,1) { return $false }
    $key = Get-Item -LiteralPath $policy
    return ($key.GetValueNames() -contains $value -and $key.GetValueKind($value) -eq 'DWord' -and
        $key.GetValue($value) -eq ($saved.Prior -bor 1))
}

function Enable-ServicePolicy {
    $key = Get-Item -LiteralPath $policy
    $present = $key.GetValueNames() -contains $value
    $prior = 0
    if ($present) {
        if ($key.GetValueKind($value) -ne 'DWord') { throw 'Unknown policy type' }
        $prior = $key.GetValue($value)
        if ($prior -notin 0,1,2,3) { throw 'Unknown policy value' }
    }
    $hasMarker = Test-Path -LiteralPath $marker
    $saved = if ($hasMarker) { Get-ItemProperty -LiteralPath $marker } else { $null }
    $hasPriorMarker = $hasMarker -and ($saved.PSObject.Properties['Prior'] -or $saved.PSObject.Properties['Present'])
    $hasExplicitUac = $hasMarker -and [bool]$saved.PSObject.Properties['AllowUacControl']
    if ($prior -band 1) {
        # SAS may already be enabled by an administrator or a prior installation.
        if (!$hasMarker) { New-Item -Path $marker -Force | Out-Null }
        try {
            if (!$hasExplicitUac) {
                New-ItemProperty -LiteralPath $marker -Name AllowUacControl -PropertyType DWord -Value 1 -Force | Out-Null
            }
        } catch {
            if (!$hasMarker) { Remove-Item -LiteralPath $marker }
            throw
        }
        return
    }
    if ($hasPriorMarker) { throw 'Policy changed externally' }
    if (!$hasMarker) { New-Item -Path $marker -Force | Out-Null }
    $wrotePresent = $false
    $wrotePrior = $false
    $wroteUac = $false
    try {
        New-ItemProperty -LiteralPath $marker -Name Present -PropertyType DWord -Value ([int]$present) | Out-Null
        $wrotePresent = $true
        New-ItemProperty -LiteralPath $marker -Name Prior -PropertyType DWord -Value $prior | Out-Null
        $wrotePrior = $true
        if (!$hasExplicitUac) {
            New-ItemProperty -LiteralPath $marker -Name AllowUacControl -PropertyType DWord -Value 1 -Force | Out-Null
            $wroteUac = $true
        }
        New-ItemProperty -LiteralPath $policy -Name $value -PropertyType DWord -Value ($prior -bor 1) -Force | Out-Null
    } catch {
        if (!$hasMarker) {
            Remove-Item -LiteralPath $marker
        } else {
            if ($wrotePresent) { Remove-ItemProperty -LiteralPath $marker -Name Present }
            if ($wrotePrior) { Remove-ItemProperty -LiteralPath $marker -Name Prior }
            if ($wroteUac) { Remove-ItemProperty -LiteralPath $marker -Name AllowUacControl }
        }
        throw
    }
}

function Restore-ServicePolicy {
    if (!(Test-Path -LiteralPath $marker)) { return }
    $saved = Get-ItemProperty -LiteralPath $marker
    if (!$saved.PSObject.Properties['Prior'] -and !$saved.PSObject.Properties['Present']) {
        # Only the application policy was written. SAS belongs to the administrator.
        Remove-Item -LiteralPath $marker
        return
    }
    $key = Get-Item -LiteralPath $policy
    if (($key.GetValue($value) -eq ($saved.Prior -bor 1)) -and ($key.GetValueKind($value) -eq 'DWord')) {
        if ($saved.Present) { Set-ItemProperty -LiteralPath $policy -Name $value -Value $saved.Prior }
        else { Remove-ItemProperty -LiteralPath $policy -Name $value }
    } else { Write-Output 'Policy changed externally. Preserving administrator setting.' }
    Remove-Item -LiteralPath $marker
}

function Get-DeskRules {
    Get-NetFirewallRule -PolicyStore PersistentStore | Where-Object {
        $_.Name -eq 'TailnetDesk.41730.TCP.v1' -or $_.DisplayName -eq 'TailnetDesk-Remote-In'
    }
}

function Remove-DeskFirewall {
    $rules = @(Get-DeskRules)
    if (!$rules.Count) { Write-Output 'TailnetDesk-Remote-In absent'; return }
    $rule = $rules[0]
    # COM rules receive a GUID as their internal name. The GUID alone proves no ownership.
    $guidName = '^\{[0-9A-Fa-f]{8}-([0-9A-Fa-f]{4}-){3}[0-9A-Fa-f]{12}\}\z'
    if ($rules.Count -ne 1 -or
        ($rule.Name -cne 'TailnetDesk.41730.TCP.v1' -and $rule.Name -cnotmatch $guidName) -or
        $rule.DisplayName -cne 'TailnetDesk-Remote-In' -or
        $rule.Direction -ne 'Inbound' -or $rule.Action -ne 'Allow' -or
        $rule.Description -cnotmatch '^TailnetDesk-v1-[a-f0-9]{32}\z') {
        throw 'Ambiguous or foreign firewall rule. Preserved.'
    }
    $app = @($rule | Get-NetFirewallApplicationFilter)
    $pf = @($rule | Get-NetFirewallPortFilter)
    $af = @($rule | Get-NetFirewallAddressFilter)
    if ($app.Count -ne 1 -or $pf.Count -ne 1 -or $af.Count -ne 1 -or
        $app[0].Program -notin @($exe, (Join-Path $base 'tailnet-desk.exe')) -or
        $pf[0].Protocol -ne 'TCP' -or ($pf[0].LocalPort -join ',') -ne '41730' -or
        ($pf[0].RemotePort -join ',') -ne 'Any' -or
        ($af[0].RemoteAddress -join ',') -notin @('100.64.0.0/10', '100.64.0.0/255.192.0.0')) {
        throw 'Ambiguous or foreign firewall rule. Preserved.'
    }
    $rule | Remove-NetFirewallRule
    if (@(Get-DeskRules).Count) { throw 'Firewall rule still present' }
    Write-Output 'TailnetDesk-Remote-In removed'
}

# Keep SCM's pointer-bearing snapshots in their original buffers until commit.
# No localized sc.exe output or service command strings are parsed or executed.
function Initialize-ServiceSettings {
    if ('TailnetDesk.UpgradeSettings' -as [type]) { return }
    Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;

using System.IO;
using System.Security.AccessControl;
using System.Security.Principal;
using Microsoft.Win32.SafeHandles;

namespace TailnetDesk {
    public static class HostDirectory {
        const string Sddl = "O:SYG:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
        const uint ReadControl = 0x20000, WriteDac = 0x40000, WriteOwner = 0x80000;
        const uint BackupSemantics = 0x02000000, OpenReparsePoint = 0x00200000;
        const uint Owner = 1, Group = 2, Dacl = 4, ProtectedDacl = 0x80000000;
        [StructLayout(LayoutKind.Sequential, Pack=4)]
        struct Privilege { public uint count; public long luid; public uint attributes; }
        [StructLayout(LayoutKind.Sequential)]
        struct Tag { public FileAttributes attributes; public uint tag; }

        [DllImport("kernel32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
        static extern SafeFileHandle CreateFile(string path, uint access, uint share, IntPtr sa,
            uint mode, uint flags, IntPtr template);
        [DllImport("kernel32.dll", SetLastError=true)]
        static extern bool GetFileInformationByHandleEx(SafeFileHandle file, int kind, out Tag data, int size);
        [DllImport("advapi32.dll")]
        static extern int GetSecurityInfo(SafeFileHandle file, int type, uint fields, out IntPtr owner,
            IntPtr group, IntPtr dacl, IntPtr sacl, out IntPtr sd);
        [DllImport("advapi32.dll")]
        static extern int SetSecurityInfo(SafeFileHandle file, int type, uint fields,
            byte[] owner, byte[] group, byte[] dacl, IntPtr sacl);
        [DllImport("kernel32.dll")]
        static extern IntPtr LocalFree(IntPtr address);
        [DllImport("advapi32.dll", CharSet=CharSet.Unicode, SetLastError=true)]
        static extern bool LookupPrivilegeValue(string host, string name, out long luid);
        [DllImport("advapi32.dll", SetLastError=true)]
        static extern bool AdjustTokenPrivileges(IntPtr token, bool disable, ref Privilege state,
            int length, out Privilege old, out int needed);

        public static void Secure(string path) {
            // Create with a private ACL even before enabling SeRestorePrivilege.
            var initial = new DirectorySecurity();
            initial.SetSecurityDescriptorSddlForm("O:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
            Directory.CreateDirectory(path, initial);
            using (var file = CreateFile(path, ReadControl | WriteDac | WriteOwner | 0x81, 3,
                    IntPtr.Zero, 3, BackupSemantics | OpenReparsePoint, IntPtr.Zero)) {
                Tag info;
                if (file.IsInvalid || !GetFileInformationByHandleEx(file, 9, out info, Marshal.SizeOf(typeof(Tag))))
                    throw new Win32Exception(Marshal.GetLastWin32Error());
                if ((info.attributes & (FileAttributes.Directory | FileAttributes.ReparsePoint)) != FileAttributes.Directory)
                    throw new UnauthorizedAccessException("Redirected host storage");
                int needed;
                const int FileObject = 1;
                IntPtr current, sid;
                int error = GetSecurityInfo(file, FileObject, Owner, out sid,
                    IntPtr.Zero, IntPtr.Zero, IntPtr.Zero, out current);
                if (error != 0) throw new Win32Exception(error);
                try {
                    var owner = new SecurityIdentifier(sid);
                    if (!owner.IsWellKnown(WellKnownSidType.LocalSystemSid) &&
                        !owner.IsWellKnown(WellKnownSidType.BuiltinAdministratorsSid))
                        throw new UnauthorizedAccessException("Untrusted host storage owner");
                } finally { LocalFree(current); }

                var target = new RawSecurityDescriptor(Sddl);
                byte[] system = new byte[target.Owner.BinaryLength];
                byte[] dacl = new byte[target.DiscretionaryAcl.BinaryLength];
                target.Owner.GetBinaryForm(system, 0);
                target.DiscretionaryAcl.GetBinaryForm(dacl, 0);
                using (var identity = WindowsIdentity.GetCurrent(TokenAccessLevels.AdjustPrivileges | TokenAccessLevels.Query)) {
                    var privilege = new Privilege { count = 1, attributes = 2 };
                    Privilege old, ignored;
                    int size = Marshal.SizeOf(typeof(Privilege));
                    if (!LookupPrivilegeValue(null, "SeRestorePrivilege", out privilege.luid) ||
                        !AdjustTokenPrivileges(identity.Token, false, ref privilege, size, out old, out needed) ||
                        Marshal.GetLastWin32Error() != 0)
                        throw new Win32Exception(Marshal.GetLastWin32Error());
                    try {
                        error = SetSecurityInfo(file, FileObject, Owner | Group | Dacl | ProtectedDacl,
                            system, system, dacl, IntPtr.Zero);
                        if (error != 0) throw new Win32Exception(error);
                    } finally {
                        if (!AdjustTokenPrivileges(identity.Token, false, ref old, size, out ignored, out needed))
                            throw new Win32Exception(Marshal.GetLastWin32Error());
                    }
                }
            }
        }
    }

    public sealed class UpgradeSettings : IDisposable {
        const int FailureActions = 2, RequiredPrivileges = 6;
        const int MaxBytes = 8192;
        IntPtr privileges, failure;

        [StructLayout(LayoutKind.Sequential)]
        struct Actions {
            public uint reset;
            public IntPtr message, command;
            public uint count;
            public IntPtr entries;
        }

        [DllImport("advapi32.dll", ExactSpelling=true, SetLastError=true)]
        static extern bool QueryServiceConfig2W(SafeHandle service, int level, IntPtr data, int capacity, out int needed);
        [DllImport("advapi32.dll", ExactSpelling=true, SetLastError=true)]
        static extern bool ChangeServiceConfig2W(SafeHandle service, int level, IntPtr data);

        public UpgradeSettings(SafeHandle service) {
            try {
                privileges = Marshal.AllocHGlobal(MaxBytes);
                failure = Marshal.AllocHGlobal(MaxBytes);
                int needed;
                if (!QueryServiceConfig2W(service, RequiredPrivileges, privileges, MaxBytes, out needed) ||
                    !QueryServiceConfig2W(service, FailureActions, failure, MaxBytes, out needed))
                    throw new Win32Exception(Marshal.GetLastWin32Error());

                // Represent a missing MULTI_SZ as an explicit empty privilege list.
                if (Marshal.ReadIntPtr(privileges) == IntPtr.Zero) {
                    IntPtr empty = IntPtr.Add(privileges, IntPtr.Size);
                    Marshal.WriteInt32(empty, 0);
                    Marshal.WriteIntPtr(privileges, empty);
                }

                // A null action pointer means "leave unchanged". A non-null
                // pointer with zero count restores an originally empty action list.
                Actions prior = (Actions)Marshal.PtrToStructure(failure, typeof(Actions));
                if (prior.count == 0) {
                    prior.entries = failure;
                    Marshal.StructureToPtr(prior, failure, false);
                }
            } catch { Dispose(); throw; }
        }

        public void Restore(SafeHandle service, bool restorePrivileges, bool restoreActions) {
            if (privileges == IntPtr.Zero) throw new ObjectDisposedException("UpgradeSettings");
            int error = 0;
            if (restorePrivileges && !ChangeServiceConfig2W(service, RequiredPrivileges, privileges))
                error = Marshal.GetLastWin32Error();
            if (restoreActions && !ChangeServiceConfig2W(service, FailureActions, failure))
                error = Marshal.GetLastWin32Error();
            if (error != 0) throw new Win32Exception(error);
        }

        public void Dispose() {
            Marshal.FreeHGlobal(privileges);
            Marshal.FreeHGlobal(failure);
            privileges = failure = IntPtr.Zero;
        }
    }
}
'@
}

function Save-ServiceSettings {
    Initialize-ServiceSettings
    $controller = Get-Service -Name $name
    $handle = $null
    try {
        $handle = $controller.ServiceHandle
        return [TailnetDesk.UpgradeSettings]::new($handle)
    } finally {
        if ($null -ne $handle) { $handle.Dispose() }
        $controller.Dispose()
    }
}

function Restore-ServiceSettings($Snapshot, [bool]$Privileges, [bool]$Actions) {
    $controller = Get-Service -Name $name
    $handle = $null
    try {
        $handle = $controller.ServiceHandle
        $Snapshot.Restore($handle, $Privileges, $Actions)
    } finally {
        if ($null -ne $handle) { $handle.Dispose() }
        $controller.Dispose()
    }
}

function Install-DeskService($Previous) {
    $created = $false
    $replaced = $false
    $hadFile = Test-Path -LiteralPath $exe -PathType Leaf
    if ($Previous -and !$hadFile) { throw 'Missing previous service binary' }
    if (Test-Path -LiteralPath $backup) { throw 'Resolve the previous recovery backup first' }
    [IO.Directory]::CreateDirectory($directory) | Out-Null
    $settings = $null
    $privilegesChanged = $false
    $actionsChanged = $false
    # A failed snapshot must leave the running service and its image untouched.
    if ($Previous) { $settings = Save-ServiceSettings }
    try {
        if ($Previous) { Stop-DeskService }
        if ($hadFile) { [IO.File]::Move($exe,$backup) }
        $replaced = $true
        [IO.File]::Copy($payload,$exe)
        if (!$Previous) {
            $controller = New-Service -Name $name -BinaryPathName $image -DisplayName 'TailnetDesk Remote Desktop Service' -StartupType Automatic
            $created = $true
            $controller.Dispose()
        } else { Set-Service -Name $name -StartupType Automatic }
        $privilegesChanged = $true
        Invoke-ServiceControl -Arguments @('privs',$name,'SeTcbPrivilege/SeAssignPrimaryTokenPrivilege/SeIncreaseQuotaPrivilege/SeChangeNotifyPrivilege/SeImpersonatePrivilege')
        $actionsChanged = $true
        Invoke-ServiceControl -Arguments @('failure',$name,'reset=','86400','actions=','restart/5000/restart/10000/restart/30000')
        Start-DeskService
        if ($OptIn) { Enable-ServicePolicy }
    } catch {
        $failure = $_
        Write-Output "Install failed. Rolling back. $failure"
        if ($replaced) {
            # Never restore configuration or restart against an unverified image.
            try {
                if ($Previous -or $created) { Stop-DeskService }
                if ($created) { Remove-DeskService }
                [IO.File]::Delete($exe)
                if ($hadFile) { [IO.File]::Move($backup,$exe) }
            } catch {
                throw "$($failure.Exception.Message). Rollback failed during image recovery: $($_.Exception.Message)"
            }
        }
        if ($Previous) {
            $rollbackErrors = @()
            try {
                $mode = @{Auto='Automatic';Manual='Manual';Disabled='Disabled'}[$Previous.StartMode]
                Set-Service -Name $name -StartupType $mode
            } catch {
                $rollbackErrors += "startup type: $($_.Exception.Message)"
            }
            $canRestart = $true
            if ($privilegesChanged -or $actionsChanged) {
                try {
                    Restore-ServiceSettings $settings $privilegesChanged $actionsChanged
                } catch {
                    $canRestart = $false
                    $rollbackErrors += "service settings: $($_.Exception.Message). Automatic restart withheld"
                }
            }
            if ($canRestart -and $Previous.State -eq 'Running') {
                try { Start-DeskService }
                catch { $rollbackErrors += "restart: $($_.Exception.Message)" }
            }
            if ($rollbackErrors.Count) {
                throw "$($failure.Exception.Message). Rollback incomplete. $($rollbackErrors -join ' | ')"
            }
        }
        throw $failure
    } finally {
        if ($null -ne $settings) { $settings.Dispose() }
    }
    if ($hadFile) { [IO.File]::Delete($backup) }
    Write-Output 'TailnetDeskSvc RUNNING'
}

try {
    foreach ($entry in $base,$directory,$exe,$backup) {
        if ((Test-Path -LiteralPath $entry) -and ((Get-Item -LiteralPath $entry -Force).Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw 'Refusing a redirected service path'
        }
    }
    $priorService = Get-ServiceRecord
    if ($Action -eq 'Install') {
        if ($priorService -and !$OptIn -and (Test-LegacyConsent)) { $OptIn = $true }
        $source = Open-ServicePayload $payload $ExpectedHash
        try {
            Initialize-ServiceSettings
            $data = [Environment]::GetFolderPath('CommonApplicationData')
            if (!$data -or ([IO.File]::GetAttributes($data) -band [IO.FileAttributes]::ReparsePoint)) {
                throw 'Invalid ProgramData root'
            }
            [TailnetDesk.HostDirectory]::Secure([IO.Path]::Combine($data,'TailnetDesk'))
            Install-DeskService $priorService
        } finally { $source.Dispose() }
    }
    else {
        if ($priorService) { Stop-DeskService; Remove-DeskService; Write-Output 'TailnetDeskSvc removed' }
        else { Write-Output 'TailnetDeskSvc absent (1060)' }
        Restore-ServicePolicy
        Remove-DeskFirewall
        [IO.File]::Delete($exe)
        [IO.File]::Delete($backup)
        foreach ($folder in $directory,$base) {
            if ([IO.Directory]::Exists($folder) -and ![IO.Directory]::GetFileSystemEntries($folder).Length) {
                [IO.Directory]::Delete($folder)
            }
        }
    }
    exit 0
} catch {
    Write-Output "TailnetDeskSvc $Action failed: $($_.Exception.Message)"
    if ($_.Exception.Message -match 'SCM 1072') { exit 3010 }
    exit 1
}
