# Exercise only the policy and ownership predicates with in-memory providers.
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$tokens = $errorsFound = $null
$ast = [Management.Automation.Language.Parser]::ParseFile("$PSScriptRoot\service.ps1", [ref]$tokens, [ref]$errorsFound)
if ($errorsFound.Count) { throw $errorsFound }
$functions = $ast.FindAll({
    param($node)
    $node -is [Management.Automation.Language.FunctionDefinitionAst] -and
        $node.Name -in 'Assert-ServiceStage','Assert-ServiceStageAcl','Open-ServicePayload','Enable-ServicePolicy','Restore-ServicePolicy','Remove-DeskFirewall','Test-LegacyConsent'
}, $false)
if ($functions.Count -ne 7) { throw 'Unexpected policy helpers' }
foreach ($fn in $functions) { . ([scriptblock]::Create($fn.Extent.Text)) }

foreach ($owner in 'BA','SY','BU') {
    $acl = [Security.AccessControl.DirectorySecurity]::new()
    $acl.SetSecurityDescriptorSddlForm("O:$($owner)D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)")
    $allowed = $true
    try { Assert-ServiceStageAcl $acl } catch {
        if ($_.Exception.Message -ne 'Unprotected service staging directory') { throw }
        $allowed = $false
    }
    if ($allowed -ne ($owner -in 'BA','SY')) { throw "Wrong stage owner decision for $owner" }
}
# Exercise the actual digest and file sharing checks without service access.
$fixture = Join-Path $PSScriptRoot 'service.ps1'
$hash = (Get-FileHash -LiteralPath $fixture -Algorithm SHA256).Hash
$locked = Open-ServicePayload $fixture $hash
try {
    $writable = $false
    try { [IO.File]::Open($fixture, 'Open', 'Write', 'ReadWrite').Dispose(); $writable = $true }
    catch [IO.IOException] {}
    if ($writable) { throw 'Verified payload remained writable' }
} finally { $locked.Dispose() }
$accepted = $false
try { (Open-ServicePayload $fixture ('0' * 64)).Dispose(); $accepted = $true }
catch { if ($_.Exception.Message -ne 'Service payload digest mismatch') { throw } }
if ($accepted) { throw 'Invalid digest accepted' }
try { Assert-ServiceStage ([IO.Path]::GetTempPath()); $accepted = $true }
catch { if ($_.Exception.Message -ne 'Unexpected service staging path') { throw } }
if ($accepted) { throw 'User temporary directory accepted' }
Write-Output 'Staging and payload checks passed'

$policy = 'mock-policy'
$marker = 'mock-state'
$value = 'SoftwareSASGeneration'
$key = [pscustomobject]@{}
$key | Add-Member ScriptMethod GetValueNames { @($script:values.Keys) }
$key | Add-Member ScriptMethod GetValueKind { 'DWord' }
$key | Add-Member ScriptMethod GetValue { param($name) $script:values[$name] }
function Get-Item($LiteralPath) { if ($LiteralPath -ne $policy) { throw 'Wrong policy' }; $key }
function Test-Path($LiteralPath) { $null -ne $script:saved }
function New-Item($Path, [switch]$Force) { $script:saved = @{} }
$script:failPolicyWrite = $false
function New-ItemProperty($LiteralPath, $Name, $PropertyType, $Value, [switch]$Force) {
    if ($PropertyType -ne 'DWord') { throw 'Incorrect type' }
    if ($LiteralPath -eq $marker) { $script:saved[$Name] = $Value }
    elseif ($LiteralPath -eq $policy) {
        if ($script:failPolicyWrite) { throw 'Simulated policy write error' }
        $script:values[$Name] = $Value
    }
    else { throw 'Unexpected registry path' }
}
function Get-ItemProperty($LiteralPath) { [pscustomobject]$script:saved }
function Set-ItemProperty($LiteralPath, $Name, $Value) { $script:values[$Name] = $Value }
function Remove-ItemProperty($LiteralPath, $Name) {
    if ($LiteralPath -eq $marker) { $script:saved.Remove($Name) }
    elseif ($LiteralPath -eq $policy) { $script:values.Remove($Name) }
    else { throw 'Unexpected registry path' }
}
function Remove-Item($LiteralPath) { if ($LiteralPath -ne $marker) { throw 'Unknown path' }; $script:saved = $null }
foreach ($prior in $null,0,1,2,3) {
    $script:values = @{}
    $script:saved = $null
    if ($null -ne $prior) { $script:values[$value] = $prior }
    Enable-ServicePolicy
    Enable-ServicePolicy
    if ($script:saved.AllowUacControl -ne 1 -or $script:values[$value] -ne ([int]$prior -bor 1)) { throw 'Opt-in failed' }
    Restore-ServicePolicy
    if ($null -ne $script:saved -or $script:values[$value] -ne $prior) { throw 'Policy restore failed' }
}
$script:values = @{ SoftwareSASGeneration = 1 }
if (Test-LegacyConsent) { throw 'Administrator SAS setting is not application consent' }
$script:saved = @{ Present = 1; Prior = 0; AllowUacControl = 0 }
if (Test-LegacyConsent) { throw 'Explicit opt-out must survive updates' }
$script:saved = @{ Present = 1; Prior = 2 }
if (Test-LegacyConsent) { throw 'Externally changed policy must not trigger migration' }
$script:saved = @{ Present = 1; Prior = 0 }
if (!(Test-LegacyConsent)) { throw 'Lost legacy opt-in' }
Enable-ServicePolicy
if ($script:saved.AllowUacControl -ne 1 -or (Test-LegacyConsent)) { throw 'Migration must be one-shot' }
Restore-ServicePolicy
if ($script:values[$value] -ne 0) { throw 'Legacy restore failed' }

# Existing AllowUacControl-only marker (from app Settings toggle) must not crash -OptIn
# and must preserve the user's explicit UAC preference.
foreach ($explicitUac in 0,1) {
    $script:values = @{ SoftwareSASGeneration = 0 }
    $script:saved = @{ AllowUacControl = $explicitUac }
    Enable-ServicePolicy
    if ($script:values[$value] -ne 1 -or $script:saved.AllowUacControl -ne $explicitUac -or
        $script:saved.Prior -ne 0 -or $script:saved.Present -ne 1) {
        throw "AllowUacControl-only marker upgrade failed for $explicitUac"
    }
    Restore-ServicePolicy
    if ($null -ne $script:saved -or $script:values[$value] -ne 0) {
        throw "AllowUacControl-only marker restore failed for $explicitUac"
    }
}
# Failed SAS policy write against an existing AllowUacControl-only marker must preserve AllowUacControl
# and remove only the newly written Present/Prior baseline values.
$script:values = @{ SoftwareSASGeneration = 0 }
$script:saved = @{ AllowUacControl = 0 }
$script:failPolicyWrite = $true
$threw = $false
try { Enable-ServicePolicy } catch { $threw = $true }
$script:failPolicyWrite = $false
if (!$threw -or $null -eq $script:saved -or $script:saved.AllowUacControl -ne 0 -or
    $script:saved.ContainsKey('Prior') -or $script:saved.ContainsKey('Present')) {
    throw 'Rollback on existing AllowUacControl marker failed'
}
# Real external tampering with an existing Prior/Present marker still throws.
$script:values = @{ SoftwareSASGeneration = 0 }
$script:saved = @{ Present = 1; Prior = 0 }
$tamperBlocked = $false
try { Enable-ServicePolicy } catch {
    if ($_.Exception.Message -eq 'Policy changed externally') { $tamperBlocked = $true }
    else { throw }
}
if (!$tamperBlocked) { throw 'External policy change was not detected' }

$base = Join-Path $PSScriptRoot 'TailnetDesk'
$exe = Join-Path $base 'Service\tailnet-desk-svc.exe'
$ruleFixture = [pscustomobject]@{
    Name = 'TailnetDesk.41730.TCP.v1'; DisplayName = 'TailnetDesk-Remote-In'
    Direction = 'Inbound'; Action = 'Allow'; Description = 'TailnetDesk-v1-' + ('a' * 32)
}
function Get-DeskRules { if (!$script:removed) { $ruleFixture } }
function Get-NetFirewallApplicationFilter { [pscustomobject]@{ Program = $program } }
function Get-NetFirewallPortFilter { [pscustomobject]@{ Protocol = 'TCP'; LocalPort = $port; RemotePort = 'Any' } }
function Get-NetFirewallAddressFilter { [pscustomobject]@{ RemoteAddress = '100.64.0.0/10' } }
function Remove-NetFirewallRule { $script:removed = $true }
foreach ($program in $exe,(Join-Path $base 'tailnet-desk.exe'),(Join-Path $base 'other.exe')) {
    foreach ($port in '41730','41731') {
        $script:removed = $false
        $owned = $port -eq '41730' -and $program -notlike '*other.exe'
        try { Remove-DeskFirewall | Out-Null }
        catch { if ($owned -or $_.Exception.Message -notlike 'Ambiguous*') { throw } }
        if ($script:removed -ne $owned) { throw 'Rule ownership mismatch' }
    }
}
Write-Output 'Policy and firewall mock checks passed'
