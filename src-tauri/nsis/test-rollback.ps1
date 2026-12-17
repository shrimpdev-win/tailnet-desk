# Load the upgrade transaction only. No administrative operations or real executables.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$tokens = $null
$parseErrors = $null
$tree = [Management.Automation.Language.Parser]::ParseFile("$PSScriptRoot\service.ps1",[ref]$tokens,[ref]$parseErrors)
if ($parseErrors.Count) { throw $parseErrors }
$transaction = $tree.Find({param($node)
    $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'Install-DeskService'
},$false)
. ([scriptblock]::Create($transaction.Extent.Text))
# Compile the native helper without connecting to the SCM.
$initializer = $tree.Find({param($node)
    $node -is [Management.Automation.Language.FunctionDefinitionAst] -and $node.Name -eq 'Initialize-ServiceSettings'
},$false)
. ([scriptblock]::Create($initializer.Extent.Text))
Initialize-ServiceSettings
# Exercise the native ownership check on a private, non-admin fixture only.
$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
if (![Security.Principal.WindowsPrincipal]::new($identity).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    $fixture = Join-Path $PSScriptRoot ([guid]::NewGuid().ToString('N'))
    $private = [Security.AccessControl.DirectorySecurity]::new()
    $private.SetSecurityDescriptorSddlForm("D:P(A;OICI;FA;;;$($identity.User.Value))")
    [IO.Directory]::CreateDirectory($fixture,$private) | Out-Null
    try {
        try {
            [TailnetDesk.HostDirectory]::Secure($fixture)
            throw 'Untrusted directory accepted'
        } catch {
            if ($_.Exception.GetBaseException().Message -ne 'Untrusted host storage owner') { throw }
        }
        Write-Output 'Untrusted host storage owner rejected'
    } finally { [IO.Directory]::Delete($fixture) }
}
function Save-ServiceSettings {
    $script:calls += 'snapshot'
    if ($script:scenario -eq 'snapshot') { throw 'Simulated snapshot failure' }
    $saved = [pscustomobject]@{ RequiredPrivileges=$script:privs; FailureActions=$script:actions }
    $saved | Add-Member ScriptMethod Dispose { $script:disposed = $true }
    return $saved
}
function Restore-ServiceSettings($Snapshot, $Privileges, $Actions) {
    $script:calls += 'restore'
    if ($script:scenario -in 'settings','both') { throw 'Simulated settings failure' }
    if ($Privileges) { $script:privs = $Snapshot.RequiredPrivileges }
    if ($Actions) { $script:actions = $Snapshot.FailureActions }
}
function Invoke-ServiceControl($Arguments) {
    $script:calls += $Arguments[0]
    if ($Arguments[0] -eq 'privs') { $script:privs = 'new-privileges' }
    if ($Arguments[0] -eq 'failure') { $script:actions = 'new-actions' }
    if ($script:scenario -eq $Arguments[0]) { throw 'Simulated configuration failure' }
}
function Set-Service($Name,$StartupType) {
    $script:calls += $StartupType
    if ($StartupType -eq 'Manual' -and $script:scenario -in 'mode','both') {
        throw 'Simulated startup type failure'
    }
}
function Stop-DeskService { $script:calls += 'stop' }
function Start-DeskService {
    $script:calls += 'start'
    if ([IO.File]::ReadAllText($exe) -eq 'old' -and
        ($script:privs -ne 'old-privileges' -or $script:actions -ne $script:originalActions)) {
        throw 'Restarted before configuration restore'
    }
    if ($script:scenario -eq 'start' -and [IO.File]::ReadAllText($exe) -eq 'new') { throw 'Simulated start failure' }
    if ($script:scenario -eq 'restart' -and [IO.File]::ReadAllText($exe) -eq 'old') { throw 'Simulated restart failure' }
}
function Enable-ServicePolicy { throw 'Simulated policy failure' }
function New-Service { throw 'Unexpected registration' }
function Remove-DeskService { throw 'Unexpected deletion' }
$name = 'Fixture'
$OptIn = $false
$previous = [pscustomobject]@{ StartMode='Manual'; State='Running' }
$rollbackCases = @('mode','settings','both','restart')
foreach ($script:scenario in @('snapshot','copy','privs','failure','start','empty','stopped','success') + $rollbackCases) {
    $script:calls = @()
    $script:disposed = $false
    $script:privs = 'old-privileges'
    $script:originalActions = if ($scenario -eq 'empty') { '' } else { 'old-actions' }
    $script:actions = $script:originalActions
    $previous.State = if ($scenario -eq 'stopped') { 'Stopped' } else { 'Running' }
    $OptIn = $scenario -in 'empty','stopped' -or $scenario -in $rollbackCases
    $directory = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot ([guid]::NewGuid().ToString('N'))))
    [IO.Directory]::CreateDirectory($directory) | Out-Null
    $exe = Join-Path $directory 'current.txt'
    $payload = Join-Path $directory 'incoming.txt'
    $backup = "$exe.previous"
    try {
        [IO.File]::WriteAllText($exe,'old')
        if ($scenario -ne 'copy') { [IO.File]::WriteAllText($payload,'new') }
        $failed = $false
        $message = ''
        try { Install-DeskService $previous } catch { $failed = $true; $message = $_.Exception.Message }
        $expected = if ($scenario -eq 'success') { 'new' } else { 'old' }
        if ($failed -ne ($expected -eq 'old') -or [IO.File]::ReadAllText($exe) -ne $expected -or
            (Test-Path -LiteralPath $backup) -or $script:calls[0] -ne 'snapshot' -or
            $script:disposed -ne ($scenario -ne 'snapshot')) { throw "Transaction failed: $scenario" }
        if ($scenario -eq 'snapshot') {
            if ($script:calls.Count -ne 1) { throw 'Snapshot failure changed service' }
        } elseif ($scenario -in $rollbackCases) {
            $expectedCalls = 'snapshot,stop,Automatic,privs,failure,start,stop,Manual,restore'
            if ($scenario -in 'settings','both') {
                if ($message -notmatch 'Simulated settings failure.*Automatic restart withheld') {
                    throw "Missing settings error or restart warning: $scenario"
                }
            } else {
                $expectedCalls += ',start'
                if ($script:privs -ne 'old-privileges' -or $script:actions -ne $script:originalActions) {
                    throw "Service settings not restored: $scenario"
                }
            }
            if (($script:calls -join ',') -ne $expectedCalls -or
                $message -notmatch 'Simulated policy failure.*Rollback incomplete' -or
                ($scenario -in 'mode','both' -and $message -notmatch 'Simulated startup type failure') -or
                ($scenario -eq 'restart' -and $message -notmatch 'Simulated restart failure')) {
                throw "Rollback sequence or errors lost: $scenario ($message)"
            }
        } elseif ($failed) {
            $last = if ($previous.State -eq 'Running') { 'start' } else { 'restore' }
            if ($script:calls[-1] -ne $last -or $script:calls -notcontains 'Manual' -or
                $script:privs -ne 'old-privileges' -or $script:actions -ne $script:originalActions) {
                throw "Incomplete rollback: $scenario"
            }
        } elseif ($script:privs -ne 'new-privileges' -or $script:actions -ne 'new-actions' -or
            $script:calls[-1] -ne 'start') { throw 'Unexpected success state' }
        Write-Output "$scenario passed"
    } finally {
        foreach ($item in $exe,$payload,$backup) { [IO.File]::Delete($item) }
        [IO.Directory]::Delete($directory)
    }
}
