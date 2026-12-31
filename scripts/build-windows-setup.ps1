[CmdletBinding()]
param([switch]$VerifyOnly, [string]$CandidateScope)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$OutputEncoding = [System.Text.UTF8Encoding]::new($false)
try { [Console]::OutputEncoding = $OutputEncoding } catch {}

$Latin1 = [System.Text.Encoding]::GetEncoding(28591)
$Ordinal = [System.StringComparison]::Ordinal
$NsisMarker = $Latin1.GetString([byte[]]@(0xEF, 0xBE, 0xAD, 0xDE)) + 'NullsoftInst'
$WrapperMarker = '--elevated-install'
# Korean localized suffix ("seolchi mabeopsa") via code points to keep this script pure ASCII.
$LocalizedSuffix = -join [char[]]@(0xC124, 0xCE58, 0x0020, 0xB9C8, 0xBC95, 0xC0AC)

function Resolve-Tool([string]$Name, [string]$Preferred = '') {
    if ($Preferred -and (Test-Path -LiteralPath $Preferred -PathType Leaf)) { return $Preferred }
    $cmd = Get-Command -Name $Name -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $cmd) { throw "Required tool not found on PATH: $Name" }
    return $cmd.Source
}

function Invoke-Native([string]$FilePath, [string[]]$Arguments, [switch]$CaptureOutput) {
    $prevEap = $ErrorActionPreference
    $nativeVar = Get-Variable -Name PSNativeCommandUseErrorActionPreference -ErrorAction SilentlyContinue
    $prevNative = if ($null -ne $nativeVar) { $nativeVar.Value } else { $null }
    $output = $null
    $global:LASTEXITCODE = -1
    try {
        $ErrorActionPreference = 'Continue'
        if ($null -ne $nativeVar) { $PSNativeCommandUseErrorActionPreference = $false }
        if ($CaptureOutput) { $output = & $FilePath @Arguments } else { & $FilePath @Arguments }
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $prevEap
        if ($null -ne $nativeVar) { $PSNativeCommandUseErrorActionPreference = $prevNative }
    }
    if ($code -ne 0) { throw "Command failed (exit $code): $FilePath $($Arguments -join ' ')" }
    if ($CaptureOutput) { if ($null -eq $output) { return '' }; return (@($output) -join "`n") }
}

function Get-Sha256Hex([byte[]]$Bytes) {
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try { return ([System.BitConverter]::ToString($sha.ComputeHash($Bytes)) -replace '-', '').ToLowerInvariant() }
    finally { $sha.Dispose() }
}

function Get-BuildMetadata([string]$RepoRoot, [string]$CargoExe) {
    $meta = (Invoke-Native $CargoExe @('metadata', '--no-deps', '--format-version', '1', '--offline', '--locked') -CaptureOutput) | ConvertFrom-Json
    $appPkgs = @($meta.packages | Where-Object { $_.name -ceq 'tailnet-desk' })
    $instPkgs = @($meta.packages | Where-Object { $_.name -ceq 'tailnet-desk-installer' })
    $svcPkgs = @($meta.packages | Where-Object { $_.name -ceq 'tailnet-desk-service' })
    if ($appPkgs.Count -ne 1 -or $instPkgs.Count -ne 1 -or $svcPkgs.Count -ne 1) { throw 'Failed to resolve the app, service and installer from cargo metadata.' }
    $instBins = @($instPkgs[0].targets | Where-Object { @($_.kind) -contains 'bin' })
    if ($instBins.Count -ne 1 -or [string]::IsNullOrWhiteSpace([string]$instBins[0].name)) { throw 'Failed to resolve installer binary target from cargo metadata.' }

    $pkgJson = [System.IO.File]::ReadAllText((Join-Path $RepoRoot 'package.json'), [System.Text.Encoding]::UTF8) | ConvertFrom-Json
    $tauriJson = [System.IO.File]::ReadAllText((Join-Path $RepoRoot 'src-tauri\tauri.conf.json'), [System.Text.Encoding]::UTF8) | ConvertFrom-Json
    $appVer, $instVer, $pkgVer, $tauriVer = [string]$appPkgs[0].version, [string]$instPkgs[0].version, [string]$pkgJson.version, [string]$tauriJson.version
    $product, $targetDir = [string]$tauriJson.productName, [string]$meta.target_directory
    if ([string]::IsNullOrWhiteSpace($appVer) -or [string]::IsNullOrWhiteSpace($product) -or [string]::IsNullOrWhiteSpace($targetDir)) { throw 'Missing version, productName, or target_directory metadata.' }
    if ($product -match '[\\/:*?"<>|]') { throw "Invalid productName in tauri.conf.json: $product" }
    $svcVer = [string]$svcPkgs[0].version
    if ($instVer -cne $appVer -or $svcVer -cne $appVer -or $pkgVer -cne $appVer -or $tauriVer -cne $appVer) { throw "Version mismatch: app=$appVer service=$svcVer installer=$instVer package.json=$pkgVer tauri.conf.json=$tauriVer" }

    return [pscustomobject]@{
        Version = $appVer; Product = $product; TargetDir = [System.IO.Path]::GetFullPath($targetDir)
        InstallerExe = "$($instBins[0].name).exe"; ModernDesc = "$product $LocalizedSuffix"
    }
}

function Test-RawNsis([string]$Path, [pscustomobject]$Meta) {
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { throw "Raw NSIS installer not found: $Path" }
    $bytes = [System.IO.File]::ReadAllBytes($Path)
    if ($bytes.Length -eq 0) { throw "Raw NSIS installer is empty: $Path" }
    $vi = [System.Diagnostics.FileVersionInfo]::GetVersionInfo($Path)
    if ($vi.ProductName -cne $Meta.Product -or $vi.ProductVersion -cne $Meta.Version -or $vi.FileVersion -cne $Meta.Version -or $vi.FileDescription -cne $Meta.Product) { throw "Raw NSIS metadata mismatch ($Path): Product='$($vi.ProductName)' ProductVer='$($vi.ProductVersion)' FileVer='$($vi.FileVersion)' Desc='$($vi.FileDescription)'" }
    if ($vi.OriginalFilename -ceq $Meta.InstallerExe -or $vi.FileDescription -ceq $Meta.ModernDesc) { throw "Double-wrapping blocked: raw NSIS carries modern wrapper metadata ($Path)." }
    $text = $Latin1.GetString($bytes)
    if ($text.IndexOf($NsisMarker, $Ordinal) -lt 0) { throw "Raw NSIS missing NullsoftInst marker: $Path" }
    $exeUtf16 = $Latin1.GetString([System.Text.Encoding]::Unicode.GetBytes($Meta.InstallerExe))
    if ($text.IndexOf($WrapperMarker, $Ordinal) -ge 0 -or $text.IndexOf($Meta.InstallerExe, $Ordinal) -ge 0 -or $text.IndexOf($exeUtf16, $Ordinal) -ge 0) { throw "Double-wrapping blocked: raw NSIS contains modern wrapper markers ($Path)." }
    return [pscustomobject]@{ Path = $Path; Bytes = $bytes; Text = $text; Sha256 = (Get-Sha256Hex $bytes) }
}

function Test-ModernSetup([string]$Path, [pscustomobject]$Raw, [pscustomobject]$Meta) {
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { throw "Modern setup not found: $Path" }
    $bytes = [System.IO.File]::ReadAllBytes($Path)
    if ($bytes.Length -le $Raw.Bytes.Length) { throw "Modern setup ($($bytes.Length) B) must be larger than raw NSIS ($($Raw.Bytes.Length) B): $Path" }
    $vi = [System.Diagnostics.FileVersionInfo]::GetVersionInfo($Path)
    if ($vi.ProductName -cne $Meta.Product -or $vi.ProductVersion -cne $Meta.Version -or $vi.FileVersion -cne $Meta.Version -or $vi.FileDescription -cne $Meta.ModernDesc -or $vi.OriginalFilename -cne $Meta.InstallerExe) { throw "Modern setup metadata mismatch ($Path): Product='$($vi.ProductName)' ProductVer='$($vi.ProductVersion)' FileVer='$($vi.FileVersion)' Desc='$($vi.FileDescription)' OrigName='$($vi.OriginalFilename)'" }
    $text = $Latin1.GetString($bytes)
    if ($text.IndexOf($WrapperMarker, $Ordinal) -lt 0) { throw "Modern setup missing wrapper marker: $Path" }
    $hashPos = $text.IndexOf($Raw.Sha256, $Ordinal)
    if ($hashPos -lt 0) { throw "Modern setup missing embedded lowercase SHA-256 ($($Raw.Sha256)): $Path" }
    $payloadPos = $text.IndexOf($Raw.Text, $Ordinal)
    if ($payloadPos -le 0) { throw "Modern setup does not embed exact raw NSIS payload: $Path" }
    return [pscustomobject]@{ Path = $Path; Size = $bytes.Length; Sha256 = (Get-Sha256Hex $bytes); PayloadOffset = $payloadPos; HashOffset = $hashPos }
}

function Publish-ModernSetup([string]$Source, [string]$Destination) {
    if (-not [System.IO.File]::Exists($Destination)) {
        [System.IO.File]::Move($Source, $Destination)
        return
    }

    # Allow a short read lock on the previous installer, but never delete it
    # first or fall back to a non-atomic copy. 1175 leaves both names intact.
    for ($attempt = 0; ; $attempt++) {
        try {
            # Windows PowerShell binds $null to an empty backup path.
            [System.IO.File]::Replace($Source, $Destination, [System.Management.Automation.Language.NullString]::Value)
            return
        } catch [System.IO.IOException] {
            $code = $_.Exception.GetBaseException().HResult -band 0xffff
            if ($code -notin @(32, 33, 1175) -or $attempt -ge 5 -or
                -not [System.IO.File]::Exists($Source) -or -not [System.IO.File]::Exists($Destination)) {
                throw
            }
            Start-Sleep -Milliseconds (50 -shl $attempt)
        }
    }
}

$repoRoot = [System.IO.Path]::GetFullPath((Split-Path -Parent $PSScriptRoot))
$hadPayloadEnv = Test-Path -LiteralPath 'Env:TND_NSIS_PAYLOAD'; $prevPayloadEnv = if ($hadPayloadEnv) { $env:TND_NSIS_PAYLOAD } else { $null }
$stagingPath = $null; $receipt = $null; $pushed = $false; $exitCode = 0

try {
    Push-Location -LiteralPath $repoRoot; $pushed = $true
    $cargoExe = Resolve-Tool 'cargo'
    $meta = Get-BuildMetadata $repoRoot $cargoExe
    $outputRoot = $meta.TargetDir
    $targetArgs = @()
    # Cargo places explicit targets under <target-dir>/<triple>, including native builds.
    if ($env:CARGO_BUILD_TARGET) {
        if ($env:CARGO_BUILD_TARGET -cnotin 'x86_64-pc-windows-msvc', 'x86_64-pc-windows-gnu', 'x86_64-pc-windows-gnullvm') {
            throw "This setup requires a Windows x64 target. Unexpected CARGO_BUILD_TARGET: $env:CARGO_BUILD_TARGET"
        }
        $outputRoot = Join-Path $outputRoot $env:CARGO_BUILD_TARGET
        $targetArgs = @('--target', $env:CARGO_BUILD_TARGET)
    }
    $releaseDir = Join-Path $outputRoot 'release'
    $setupName = '{0}_{1}_x64-setup.exe' -f $meta.Product, $meta.Version
    $rawPath = Join-Path $releaseDir "bundle\nsis\$setupName"
    $modernDir = Join-Path $releaseDir 'bundle\modern'
    $modernPath = Join-Path $modernDir $setupName
    $cargoModernExe = Join-Path $releaseDir $meta.InstallerExe

    if ($VerifyOnly) {
        if ($CandidateScope) { throw 'Candidate evidence requires a fresh build.' }
        $raw = Test-RawNsis $rawPath $meta
        $mod = Test-ModernSetup $modernPath $raw $meta
        Write-Host ("[verify] Raw NSIS OK:     {0} (sha256={1}, bytes={2})" -f $raw.Path, $raw.Sha256, $raw.Bytes.Length)
        Write-Host ("[verify] Modern setup OK: {0} (sha256={1}, bytes={2}, payload={3}, hash={4})" -f $mod.Path, $mod.Sha256, $mod.Size, $mod.PayloadOffset, $mod.HashOffset)
    } else {
        $nodeExe = Resolve-Tool 'node' $env:npm_node_execpath
        $tauriJs = Join-Path $repoRoot 'node_modules\@tauri-apps\cli\tauri.js'
        if (-not (Test-Path -LiteralPath $tauriJs -PathType Leaf)) { throw "Local Tauri CLI not found: $tauriJs (run 'npm ci --ignore-scripts')." }
        if (Test-Path -LiteralPath 'Env:TND_NSIS_PAYLOAD') { Remove-Item -LiteralPath 'Env:TND_NSIS_PAYLOAD' }
        $record = Join-Path $PSScriptRoot 'verify\release.cjs'
        $buildId = if ($CandidateScope) {
            (Invoke-Native $nodeExe @($record, 'begin', $CandidateScope) -CaptureOutput).Trim()
        } else {
            [guid]::NewGuid().ToString('D')
        }
        [IO.Directory]::CreateDirectory($releaseDir) | Out-Null
        $reserved = Join-Path $releaseDir "tailnet-desk.exe.$buildId.sha256"
        [IO.File]::Open($reserved, [IO.FileMode]::CreateNew).Dispose()
        $receipt = $reserved
        $previousWrite = [System.IO.File]::GetLastWriteTimeUtc($rawPath)
        $previousBuildId = $env:TND_NSIS_BUILD_ID
        try {
            $env:TND_NSIS_BUILD_ID = $buildId
            Invoke-Native $nodeExe (@($tauriJs, 'build', '--bundles', 'nsis', '--ci') + $targetArgs)
        } finally {
            $env:TND_NSIS_BUILD_ID = $previousBuildId
        }
        if ([System.IO.File]::GetLastWriteTimeUtc($rawPath) -eq $previousWrite) {
            throw "Tauri did not produce a fresh NSIS installer at the expected path: $rawPath"
        }
        $raw = Test-RawNsis $rawPath $meta
        $service = Join-Path $releaseDir 'tailnet-desk-svc.exe'
        $evidence = @($buildId, $receipt, $service, $raw.Sha256)
        $bundled = Invoke-Native $nodeExe (@($record, 'payload') + $evidence) -CaptureOutput
        Write-Host "[setup] NSIS binaries: $bundled"
 
        $env:TND_NSIS_PAYLOAD = $rawPath
        Invoke-Native $cargoExe @('build', '--locked', '--release', '-p', 'tailnet-desk-installer')
        if (-not (Test-Path -LiteralPath $cargoModernExe -PathType Leaf)) { throw "Expected cargo output not found: $cargoModernExe" }
        if ((Get-Sha256Hex ([System.IO.File]::ReadAllBytes($rawPath))) -cne $raw.Sha256) { throw "Raw NSIS changed during wrapper build: $rawPath" }

        [System.IO.Directory]::CreateDirectory($modernDir) | Out-Null
        $stagingPath = Join-Path $modernDir ('.{0}.{1}.tmp' -f $setupName, $PID)
        [System.IO.File]::Copy($cargoModernExe, $stagingPath, $true)
        $mod = Test-ModernSetup $stagingPath $raw $meta
        Publish-ModernSetup $stagingPath $modernPath
        $stagingPath = $null
        if ($CandidateScope) {
            $manifest = Invoke-Native $nodeExe (@($record, 'seal', $modernPath, $mod.Sha256) + $evidence) -CaptureOutput
            Write-Host "[setup] Verification candidate: $manifest"
        }

        Write-Host ("[setup] Raw NSIS preserved: {0} (sha256={1}, bytes={2})" -f $raw.Path, $raw.Sha256, $raw.Bytes.Length)
        Write-Host ("[setup] Modern setup ready: {0} (sha256={1}, bytes={2}, payload={3}, hash={4})" -f $modernPath, $mod.Sha256, $mod.Size, $mod.PayloadOffset, $mod.HashOffset)
    }
} catch {
    [Console]::Error.WriteLine("ERROR: $($_.Exception.Message)")
    $exitCode = 1
} finally {
    if ($stagingPath -and (Test-Path -LiteralPath $stagingPath -PathType Leaf)) { Remove-Item -LiteralPath $stagingPath -Force -ErrorAction SilentlyContinue }
    if ($hadPayloadEnv) { $env:TND_NSIS_PAYLOAD = $prevPayloadEnv } elseif (Test-Path -LiteralPath 'Env:TND_NSIS_PAYLOAD') { Remove-Item -LiteralPath 'Env:TND_NSIS_PAYLOAD' }
    if ($pushed) { Pop-Location }
    if ($receipt) {
        try { [IO.File]::Delete($receipt) }
        catch { Write-Warning "Could not remove build receipt: $receipt" }
    }
}
exit $exitCode
