# Called by makensis on its temporary uninstaller before compression.
param([Parameter(Mandatory)][ValidateSet('Extract','Embed')][string]$Action,
      [Parameter(Mandatory)][string]$Target)
$ErrorActionPreference = 'Stop'
$artifact = Join-Path $PSScriptRoot '..\target\signing\uninstall.exe'
if ($Action -eq 'Extract') {
    [IO.Directory]::CreateDirectory((Split-Path -Parent $artifact)) | Out-Null
    Copy-Item -LiteralPath $Target -Destination $artifact -ErrorAction Stop
} else {
    $signature = Get-AuthenticodeSignature -LiteralPath $artifact
    if ($signature.Status -ne 'Valid' -or !$signature.TimeStamperCertificate) { throw 'Untrusted uninstaller' }
    Copy-Item -LiteralPath $artifact -Destination $Target -Force
    if ((Get-FileHash -LiteralPath $Target).Hash -ne (Get-FileHash -LiteralPath $artifact).Hash) {
        throw 'Uninstaller changed during embedding'
    }
}
