param(
    [string]$Compiler = "$env:LOCALAPPDATA\tauri\NSIS-3.13\Bin\makensis.exe",
    [string]$Plugins = "$env:LOCALAPPDATA\tauri\NSIS-plugins\nsis_tauri_utils-0.6.1\Plugins\x86-unicode"
)
$ErrorActionPreference = 'Stop'

$tauri = Split-Path -Parent $PSScriptRoot
$repo = Split-Path -Parent $tauri
$config = Get-Content -LiteralPath "$tauri\tauri.conf.json" -Raw -Encoding UTF8 | ConvertFrom-Json
$version = $config.version
if ($version -notmatch '^\d+\.\d+\.\d+$') { throw 'Invalid installer version' }
$languages = @('Korean', 'English', 'SimpChinese', 'Japanese')
$expected = @(
    'addOrReinstall', 'alreadyInstalled', 'alreadyInstalledLong', 'appRunning',
    'noPermissionToCloseApp', 'appRunningOkKill', 'chooseMaintenanceOption',
    'chooseHowToInstall', 'choowHowToInstall', 'createDesktop', 'dontUninstall',
    'dontUninstallDowngrade', 'failedToKillApp', 'installingWebview2',
    'newerVersionInstalled', 'older', 'olderOrUnknownVersionInstalled',
    'silentDowngrades', 'unableToUninstall', 'uninstallApp', 'uninstallBeforeInstalling',
    'unknown', 'webview2AbortError', 'webview2DownloadError', 'webview2DownloadSuccess',
    'webview2Downloading', 'webview2InstallError', 'webview2InstallSuccess', 'deleteAppData',
    'tndWelcome', 'tndConsentTitle', 'tndConsentCaption', 'tndConsentInfo', 'tndConsentCheck',
    'tndServiceRestart', 'tndServiceInstallError', 'tndServiceRemoveError'
)
$nsis = $config.bundle.windows.nsis
if ($nsis.installMode -cne 'perMachine' -or $nsis.installerHooks -cne 'nsis/hooks.nsh') {
    throw 'The fixed service and firewall paths require per-machine installation with hooks.nsh'
}
foreach ($asset in @(
    @{ Path = $nsis.headerImage; Width = 150; Height = 57 },
    @{ Path = $nsis.sidebarImage; Width = 164; Height = 314 }
)) {
    $bmp = [IO.File]::ReadAllBytes((Join-Path $tauri $asset.Path))
    if ($bmp.Length -lt 54 -or [BitConverter]::ToUInt16($bmp, 0) -ne 0x4D42 -or
        [BitConverter]::ToInt32($bmp, 18) -ne $asset.Width -or
        [BitConverter]::ToInt32($bmp, 22) -ne $asset.Height -or
        [BitConverter]::ToUInt16($bmp, 28) -ne 24 -or [BitConverter]::ToUInt32($bmp, 30) -ne 0) {
        throw "Invalid installer bitmap: $($asset.Path)"
    }
}
$languageMacros = foreach ($language in $languages) {
    if ($nsis.languages -cnotcontains $language -or
        $nsis.customLanguageFiles.$language -cne "nsis/$language.nsh") {
        throw "Missing installer language mapping for $language"
    }
    $file = Join-Path $PSScriptRoot "$language.nsh"
    $lines = Get-Content -LiteralPath $file -Encoding UTF8
    $pattern = '^LangString\s+(\w+)\s+\$\{LANG_' + $language.ToUpperInvariant() + '\}\s+"[^"]+"$'
    $keys = foreach ($line in $lines) {
        if ($line -cmatch $pattern) { $Matches[1] }
    }
    if (Compare-Object -CaseSensitive -ReferenceObject $expected -DifferenceObject $keys) {
        throw "Missing, empty, duplicate or invalid LangString in $file"
    }
    # Mirror Tauri's empty fallback before loading the custom translations.
    '!insertmacro MUI_LANGUAGE "' + $language + '"'
    'LangString choowHowToInstall 0 ""'
}
$languageFiles = foreach ($language in $languages) {
    '!include /CHARSET=UTF8 "' + $PSScriptRoot + '\' + $language + '.nsh"'
}
$hooks = Get-Content -LiteralPath "$PSScriptRoot\hooks.nsh" -Encoding UTF8 -Raw
if (!$hooks.Contains('${NSD_Uncheck} $TndCheckbox') -or $hooks.Contains('${NSD_Check} $TndCheckbox')) {
    throw 'Service consent must be unchecked by default'
}
$consentLeave = [regex]::Match($hooks, '(?ms)^Function TndConsentLeave\s+(.*?)^FunctionEnd').Groups[1].Value
if (!$consentLeave.Contains('StrCpy $TndOptIn "--opt-in"') -or $hooks.Contains('"-OptIn"')) {
    throw 'Service consent must pass --opt-in to native service manager'
}
$manage = [regex]::Match($hooks, '(?ms)^!macro TND_MANAGE\s+(.*?)^!macroend').Groups[1].Value
if ($manage -imatch 'powershell|cmd\.exe|\$TndShell|nsExec::|System::|\$PLUGINSDIR|\$TEMP|InitPluginsDir|service\.ps1' -or
    !$manage.Contains('GetTempFileName $TndStage "$PROGRAMFILES64"') -or
    !$manage.Contains('${If} ${FileExists} "$TndStage.tnd"') -or
    !$manage.Contains('CreateDirectory "$TndStage.tnd"') -or
    !$manage.Contains('SetOutPath "$TndStage.tnd"') -or
    !$manage.Contains('File /oname=tailnet-desk-svc.exe "${TND_SERVICE_SOURCE}"') -or
    !$manage.Contains('ExecWait ''"$TndStage.tnd\tailnet-desk-svc.exe" --manage-service ${ACTION} --expected-hash ${TND_SERVICE_SHA256} ${OPTIONS}'' $0') -or
    !$manage.Contains('Delete "$TndStage.tnd\tailnet-desk-svc.exe"') -or
    !$manage.Contains('RMDir "$TndStage.tnd"') -or
    !$manage.Contains('Delete "$TndStage"') -or
    !$manage.Contains('SetRebootFlag true') -or
    !$manage.Contains('SetErrorLevel 3010')) {
    throw 'Service staging must use native GUI executable directly without PowerShell or user TEMP plugins'
}
$runtimeBlocks = [regex]::Matches($hooks, '(?ms)^(?:!macro|Function)\s+.*?^(?:!macroend|FunctionEnd)')
if ($runtimeBlocks.Count -eq 0) { throw 'No runtime NSIS hook blocks found' }
foreach ($block in $runtimeBlocks) {
    if ($block.Value -imatch 'powershell|cmd\.exe|nsExec::') {
        throw 'Runtime NSIS hooks must not invoke PowerShell, cmd.exe, or nsExec'
    }
}
$svcMain = [IO.File]::ReadAllText((Join-Path $repo 'crates\service\src\main.rs'))
$hostDirRs = [IO.File]::ReadAllText((Join-Path $repo 'crates\service\src\manage\host_dir.rs'))
if (!$svcMain.Contains('windows_subsystem = "windows"') -or
    !$hostDirRs.Contains('SYSTEM_DIR_SDDL') -or
    !$hostDirRs.Contains('FILE_FLAG_OPEN_REPARSE_POINT') -or
    !$hostDirRs.Contains('PROTECTED_DACL_SECURITY_INFORMATION')) {
    throw 'Missing GUI subsystem or protected native host storage ACL invariants'
}
# The stock template sets OUTDIR before PREINSTALL. Changing INSTDIR alone
# would still extract the executable under the old directory.
$preInstall = [regex]::Match($hooks, '(?ms)^!macro NSIS_HOOK_PREINSTALL\s+(.*?)^!macroend').Groups[1].Value
$steps = $preInstall -split '\r?\n' | ForEach-Object { $_.Trim() } |
    Where-Object { $_ -and !$_.StartsWith(';') }
$required = @(
    'SetRegView 64'
    'StrCpy $INSTDIR "$PROGRAMFILES64\TailnetDesk"'
    'ClearErrors'
    'SetOutPath "$INSTDIR"'
    '${If} ${Errors}'
    'SetErrorLevel 1'
    'Abort "$(^ErrorCreating)$INSTDIR"'
    '${EndIf}'
    '!insertmacro TND_OPTIONS'
)
if (($steps -join '|') -cne ($required -join '|')) {
    throw 'PREINSTALL must pin INSTDIR and OUTDIR to 64-bit Program Files and abort on failure'
}
$options = [regex]::Match($hooks, '(?ms)^!macro TND_OPTIONS\s+(.*?)^!macroend').Groups[1].Value
foreach ($flag in @('TND_OPTIN','TND_DESKTOP')) {
    $assignment = if ($flag -eq 'TND_OPTIN') { 'StrCpy $TndOptIn "--opt-in"' } else { 'StrCpy $TndDesktop 1' }
    $match = [regex]::Escape('${GetOptions} $0 "/' + $flag + '=" $1') +
        '\s+' + [regex]::Escape('${If} $1 == "1"') + '\s+' + [regex]::Escape($assignment)
    if ($options -cnotmatch $match) { throw "Missing explicit /$flag=1 check" }
}
if (!$options.TrimStart().StartsWith('${If} ${Silent}') -or
    !$options.Contains('StrCpy $NoShortcutMode 1') -or
    !$hooks.Contains('CreateShortcut "$DESKTOP\TailnetDesk.lnk" "$INSTDIR\tailnet-desk.exe"') -or
    !$hooks.Contains('!insertmacro IsShortcutTarget "$DESKTOP\TailnetDesk.lnk" "$INSTDIR\tailnet-desk.exe"') -or
    !$hooks.Contains('Delete "$DESKTOP\TailnetDesk.lnk"')) {
    throw 'Invalid silent mode or desktop shortcut hooks'
}

$postInstall = [regex]::Match($hooks, '(?ms)^!macro NSIS_HOOK_POSTINSTALL\s+(.*?)^!macroend').Groups[1].Value
$postRemove = [regex]::Match($hooks, '(?ms)^!macro NSIS_HOOK_POSTUNINSTALL\s+(.*?)^!macroend').Groups[1].Value
$notify = "System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'"
function Assert-HookOrder([string]$Body, [string[]]$Expected) {
    $cursor = 0
    foreach ($line in $Expected) {
        $index = $Body.IndexOf($line, $cursor, [StringComparison]::Ordinal)
        if ($index -lt 0) { throw "Missing or misordered shortcut step: $line" }
        $cursor = $index + $line.Length
    }
}
Assert-HookOrder $manage @(
    'GetTempFileName $TndStage "$PROGRAMFILES64"'
    'CreateDirectory "$TndStage.tnd"'
    'SetOutPath "$TndStage.tnd"'
    'File /oname=tailnet-desk-svc.exe "${TND_SERVICE_SOURCE}"'
    'ExecWait'
    'SetOutPath "$PROGRAMFILES64"'
    'Delete "$TndStage.tnd\tailnet-desk-svc.exe"'
    'RMDir "$TndStage.tnd"'
    'Delete "$TndStage"'
    'SetRebootFlag true'
)
if (!$postInstall.Contains('!insertmacro TND_MANAGE install "$TndOptIn"') -or
    !$postRemove.Contains('!insertmacro TND_MANAGE remove ""')) {
    throw 'POSTINSTALL / POSTUNINSTALL must invoke native TND_MANAGE install/remove'
}
# Check adjacent instructions so another command cannot clobber the error flag.
$shortcutUpdate = @(
    'ClearErrors'
    'CreateShortcut "$DESKTOP\TailnetDesk.lnk" "$INSTDIR\tailnet-desk.exe" "" "$INSTDIR\tailnet-desk.exe" 0'
    '${IfNot} ${Errors}'
    '!insertmacro SetLnkAppUserModelId "$DESKTOP\TailnetDesk.lnk"'
    '${Else}'
    'DetailPrint "TailnetDesk desktop shortcut update failed."'
    '${EndIf}'
) -join "`n"
$postSteps = $postInstall -split '\r?\n' | ForEach-Object { $_.Trim() } |
    Where-Object { $_ -and !$_.StartsWith(';') }
Assert-HookOrder ($postSteps -join "`n") @(
    'Call CreateOrUpdateStartMenuShortcut'
    '${EndIf}'
    'SetShellVarContext all'
    'StrCpy $0 0'
    '${If} ${FileExists} "$DESKTOP\TailnetDesk.lnk"'
    '!insertmacro IsShortcutTarget "$DESKTOP\TailnetDesk.lnk" "$INSTDIR\tailnet-desk.exe"'
    'Pop $0'
    '${ElseIf} ${Silent}'
    '${If} $TndDesktop == 1'
    'StrCpy $0 1'
    '${EndIf}'
    '${EndIf}'
    '${If} $0 == 1'
    $shortcutUpdate
    '${EndIf}'
    'Pop $0'
    $notify
)
Assert-HookOrder $postRemove @(
    '${If} $UpdateMode != 1'
    '!insertmacro IsShortcutTarget "$DESKTOP\TailnetDesk.lnk" "$INSTDIR\tailnet-desk.exe"'
    '${If} $0 == 1'
    'Delete "$DESKTOP\TailnetDesk.lnk"'
    '${EndIf}'
    $notify
    '${EndIf}'
)

$OutputEncoding = [Text.UTF8Encoding]::new($false)
$source = @'
Unicode true
Name "Syntax check"
OutFile "NUL"
RequestExecutionLevel admin
!include "MUI2.nsh"
!addplugindir "@PLUGINS@"
!define TAURIDIR "@TAURI@"
!define TND_SERVICE_SOURCE "@TAURI@\tauri.conf.json"
!include "@TAURI@\nsis\hooks.nsh"
!define MUI_ICON "@TAURI@\icons\icon.ico"
!define MUI_UNICON "@TAURI@\icons\icon.ico"
!define MUI_HEADERIMAGE
!define MUI_HEADERIMAGE_BITMAP "@TAURI@\installer\header.bmp"
!define MUI_WELCOMEFINISHPAGE_BITMAP "@TAURI@\installer\sidebar.bmp"
Var UpdateMode
Var PassiveMode
Var NoShortcutMode
; Match the shortcut helper signatures supplied by the Tauri template.
Function CreateOrUpdateStartMenuShortcut
FunctionEnd
!macro SetLnkAppUserModelId shortcut
!macroend
!macro IsShortcutTarget shortcut target
  Push 0
!macroend
!define VERSION "@VERSION@"
!define UNINSTKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\TailnetDesk"
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro NSIS_HOOK_PREFINISHPAGE
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_INSTFILES
@LANGUAGES@
@LANGUAGEFILES@
Var Webview2DownloadResult
Var Webview2InstallExitCode
Function .onInit
  StrCpy $PassiveMode 0
  StrCpy $UpdateMode 0
  StrCpy $Webview2DownloadResult ""
  StrCpy $Webview2InstallExitCode ""
FunctionEnd
Section "Main"
SetOutPath $INSTDIR
!insertmacro NSIS_HOOK_PREINSTALL
File /oname=tailnet-desk.exe "@TAURI@\tauri.conf.json"
!insertmacro NSIS_HOOK_POSTINSTALL
WriteUninstaller "$INSTDIR\uninstall.exe"
SectionEnd
Section "Uninstall"
StrCpy $UpdateMode 0
!insertmacro NSIS_HOOK_PREUNINSTALL
!insertmacro NSIS_HOOK_POSTUNINSTALL
SectionEnd
'@
$source = $source.Replace('@LANGUAGES@',($languageMacros -join [Environment]::NewLine))
$source = $source.Replace('@LANGUAGEFILES@',($languageFiles -join [Environment]::NewLine))
$source.Replace('@TAURI@',$tauri).Replace('@PLUGINS@',$Plugins).Replace('@VERSION@',$version) |
    & $Compiler /WX /V3 /NOCD /INPUTCHARSET UTF8 -
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
Write-Output "NSIS $version /WX passed for $($languages -join ', ') ($($expected.Count) strings per language)"
