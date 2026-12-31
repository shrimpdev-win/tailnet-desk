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
    'tndMsiMigration', 'tndMsiManual',
    'silentDowngrades', 'unableToUninstall', 'uninstallApp', 'uninstallBeforeInstalling',
    'unknown', 'webview2AbortError', 'webview2DownloadError', 'webview2DownloadSuccess',
    'webview2Downloading', 'webview2InstallError', 'webview2InstallSuccess', 'deleteAppData',
    'tndWelcome', 'tndConsentTitle', 'tndConsentCaption', 'tndConsentInfo', 'tndConsentCheck',
    'tndServiceRestart', 'tndServiceInstallError', 'tndServiceRemoveError',
    'tndPrepLockedError', 'tndPrepOtherSessionError', 'tndPrepStopTimeoutError',
    'tndServiceBackupError', 'tndGuiHashError', 'tndServiceAccessError',
    'tndDeleteDataInfo', 'tndDataRemainsError'
)
$nsis = $config.bundle.windows.nsis
if ($nsis.installMode -cne 'perMachine' -or
    $nsis.installerHooks -cne 'nsis/hooks.nsh' -or
    $nsis.template -cne 'nsis/template.nsi') {
    throw 'The fixed service/firewall paths and safe pre-flight require perMachine with nsis/template.nsi and nsis/hooks.nsh'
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
    $rawLang = Get-Content -LiteralPath $file -Encoding UTF8 -Raw
    foreach ($errKey in @('tndServiceInstallError', 'tndServiceRemoveError')) {
        $m = [regex]::Match($rawLang, '(?m)^LangString\s+' + $errKey + '\s+\$\{LANG_[A-Z]+\}\s+"([^"]+)"\r?$')
        if (!$m.Success -or !$m.Groups[1].Value.Contains('$TndManageExit') -or $m.Groups[1].Value.Contains('$0')) {
            throw "$errKey in $file must reference `$TndManageExit instead of clobbered `$0"
        }
    }
    # Mirror Tauri's empty fallback before loading the custom translations.
    '!insertmacro MUI_LANGUAGE "' + $language + '"'
    'LangString choowHowToInstall 0 ""'
}
$languageFiles = foreach ($language in $languages) {
    '!include /CHARSET=UTF8 "' + $PSScriptRoot + '\' + $language + '.nsh"'
}

function Assert-HookOrder([string]$Body, [string[]]$Expected, [string]$Label = 'step') {
    $cursor = 0
    foreach ($line in $Expected) {
        $index = $Body.IndexOf($line, $cursor, [StringComparison]::Ordinal)
        if ($index -lt 0) { throw "Missing or misordered $Label`: $line" }
        $cursor = $index + $line.Length
    }
}

$hooks = Get-Content -LiteralPath "$PSScriptRoot\hooks.nsh" -Encoding UTF8 -Raw
$template = Get-Content -LiteralPath "$PSScriptRoot\template.nsi" -Encoding UTF8 -Raw
$reinstall = Get-Content -LiteralPath "$PSScriptRoot\reinstall.nsh" -Encoding UTF8 -Raw

if (!$hooks.Contains('${NSD_Uncheck} $TndCheckbox') -or $hooks.Contains('${NSD_Check} $TndCheckbox')) {
    throw 'Service consent must be unchecked by default'
}
$consentFn = [regex]::Match($hooks, '(?ms)^Function TndConsent\b(.*?)^FunctionEnd').Groups[1].Value
if ($consentFn.Contains('StrCpy $UpdateMode 1') -or $consentFn.Contains('ReadRegStr')) {
    throw 'TndConsent must use the maintenance decision without rereading ARP or clobbering $UpdateMode'
}
Assert-HookOrder $consentFn @(
    'StrCpy $TndOptIn ""'
    '${If} ${Silent}'
    '${OrIf} $PassiveMode == 1'
    '${OrIf} $UpdateMode == 1'
    '${OrIf} $TndAutoUpgrade == 1'
    'Abort'
    '${NSD_Uncheck} $TndCheckbox'
    '$(tndMsiMigration)'
    'STR:$(^InstallBtn)'
) 'consent'
$consentLeave = [regex]::Match($hooks, '(?ms)^Function TndConsentLeave\s+(.*?)^FunctionEnd').Groups[1].Value
if (!$consentLeave.Contains('StrCpy $TndOptIn "--opt-in"') -or $hooks.Contains('"-OptIn"')) {
    throw 'Service consent must pass --opt-in to native service manager'
}
Assert-HookOrder $template @(
    '!insertmacro MUI_PAGE_WELCOME'
    '!insertmacro MUI_PAGE_LICENSE'
    'Page custom PageReinstall PageLeaveReinstall'
    'Page custom TndConsent TndConsentLeave'
    '!insertmacro MUI_PAGE_INSTFILES'
) 'page order'
if ($hooks -cmatch '(?m)^Page ') { throw 'A page in hooks.nsh would come before the welcome page' }
if (!$hooks.Contains('!define /file TND_SERVICE_SHA256') -or !$hooks.Contains('!define /file TND_GUI_SHA256')) {
    throw 'Compile-time TND_SERVICE_SHA256 and TND_GUI_SHA256 defines are required in hooks.nsh'
}

$txIdInit = [regex]::Match($hooks, '(?ms)^!macro TND_TX_ID_INIT\b(.*?)^!macroend').Groups[1].Value
$txLock = [regex]::Match($hooks, '(?ms)^!macro TND_TX_LOCK\b(.*?)^!macroend').Groups[1].Value
$txUnlock = [regex]::Match($hooks, '(?ms)^!macro TND_TX_UNLOCK\b(.*?)^!macroend').Groups[1].Value
$resumeMacro = [regex]::Match($hooks, '(?ms)^!macro TND_RESUME_SERVICE\b(.*?)^!macroend').Groups[1].Value
if (!$txIdInit.Contains('GetCurrentProcessId') -or
    !$txIdInit.Contains('IntFmt $0 "%08X" $0') -or
    !$txIdInit.Contains('IntFmt $1 "%08X" $1') -or
    !$txIdInit.Contains('StrCpy $TndTxId "tx$0$1"')) {
    throw 'TND_TX_ID_INIT must synthesize a per-attempt alphanumeric $TndTxId'
}
if ($txLock.Contains('Global\TailnetDeskSetupTx') -or
    $txLock.Contains('CreateMutexW(p 0,') -or
    !$txLock.Contains('ConvertStringSidToSidW') -or
    !$txLock.Contains('S-1-5-32-544') -or
    !$txLock.Contains('CreateBoundaryDescriptorW') -or
    !$txLock.Contains('TailnetDeskSetupBoundary') -or
    !$txLock.Contains('AddSIDToBoundaryDescriptor') -or
    !$txLock.Contains('D:P(A;;GA;;;SY)(A;;GA;;;BA)') -or
    !$txLock.Contains('CreatePrivateNamespaceW') -or
    !$txLock.Contains('OpenPrivateNamespaceW') -or
    !$txLock.Contains('TailnetDeskSetupNs\TailnetDeskSetupTx') -or
    !$txLock.Contains('DeleteBoundaryDescriptor') -or
    !$txLock.Contains('WaitForSingleObject') -or
    !$txLock.Contains('SetErrorLevel 42') -or
    !$txLock.Contains('Quit')) {
    throw 'TND_TX_LOCK must acquire an Admin-bound private-namespace mutex (TailnetDeskSetupBoundary / TailnetDeskSetupNs\TailnetDeskSetupTx) with protected DACL and Quit with exit 42 on contention'
}
if (!$txUnlock.Contains('ReleaseMutex') -or
    !$txUnlock.Contains('CloseHandle') -or
    !$txUnlock.Contains('ClosePrivateNamespace') -or
    !$txUnlock.Contains('$TndTxNamespace')) {
    throw 'TND_TX_UNLOCK must release and close $TndTxMutex and close $TndTxNamespace'
}
if ($resumeMacro -imatch 'powershell|cmd\.exe|nsExec::|System::|\bAbort\b|\bSetErrorLevel\b' -or
    !$resumeMacro.Contains('GetTempFileName $TndStage "$PROGRAMFILES64"') -or
    !$resumeMacro.Contains('--manage-service resume-service --expected-hash ${TND_SERVICE_SHA256} --tx-id $TndTxId')) {
    throw 'TND_RESUME_SERVICE must use native staging with --tx-id $TndTxId and without Abort/SetErrorLevel'
}

$manage = [regex]::Match($hooks, '(?ms)^!macro TND_MANAGE\s+(.*?)^!macroend').Groups[1].Value
if ($manage -imatch 'powershell|cmd\.exe|\$TndShell|nsExec::|System::|\$PLUGINSDIR|\$TEMP|InitPluginsDir|service\.ps1' -or
    !$manage.Contains('GetTempFileName $TndStage "$PROGRAMFILES64"') -or
    !$manage.Contains('${If} ${FileExists} "$TndStage.tnd"') -or
    !$manage.Contains('CreateDirectory "$TndStage.tnd"') -or
    !$manage.Contains('SetOutPath "$TndStage.tnd"') -or
    !$manage.Contains('File /oname=tailnet-desk-svc.exe "${TND_SERVICE_SOURCE}"') -or
    !$manage.Contains('ExecWait ''"$TndStage.tnd\tailnet-desk-svc.exe" --manage-service ${ACTION} --expected-hash ${TND_SERVICE_SHA256} ${OPTIONS}'' $0') -or
    !$manage.Contains('StrCpy $TndManageExit $0') -or
    !$manage.Contains('Delete "$TndStage.tnd\tailnet-desk-svc.exe"') -or
    !$manage.Contains('RMDir "$TndStage.tnd"') -or
    !$manage.Contains('Delete "$TndStage"') -or
    !$manage.Contains('SetRebootFlag true') -or
    !$manage.Contains('SetErrorLevel 3010')) {
    throw 'Service staging must use native GUI executable directly and preserve exit code in $TndManageExit'
}
foreach ($code in @(40, 41, 42, 43, 44, 45, 47, 3010)) {
    if (!$manage.Contains("SetErrorLevel $code")) {
        throw "TND_MANAGE must propagate contract exit code $code via SetErrorLevel"
    }
}

$prepMacro = [regex]::Match($hooks, '(?ms)^!macro TND_PREPARE\s+(.*?)^!macroend').Groups[1].Value
$installMacro = [regex]::Match($hooks, '(?ms)^!macro TND_INSTALL\s+(.*?)^!macroend').Groups[1].Value
if (!$prepMacro.Contains('!insertmacro TND_MANAGE prepare-${ACTION} "--tx-id $TndTxId"') -or
    !$installMacro.Contains('!insertmacro TND_MANAGE install "--tx-id $TndTxId --gui-hash ${TND_GUI_SHA256} $TndOptIn"')) {
    throw 'Native preparation and publication must share a transaction id and the installer must supply the GUI hash'
}
$resources = $config.bundle.resources
if (@($resources.PSObject.Properties).Count -ne 2 -or
    $resources.'../LICENSE' -cne 'LICENSE' -or
    $resources.'../THIRD_PARTY_NOTICES.md' -cne 'THIRD_PARTY_NOTICES.md' -or
    $config.bundle.externalBin) {
    throw 'Update the native application transaction when the NSIS file set changes'
}
$appStage = [regex]::Match($hooks, '(?ms)^!macro TND_STAGE_APPLICATION\s+(.*?)^!macroend').Groups[1].Value
Assert-HookOrder $appStage @(
    'SetOutPath "$TndStage.tnd\app"'
    '${If} ${Errors}'
    'SetErrors'
    '${Else}'
    'File /oname=tailnet-desk.exe "${TND_GUI_SOURCE}"'
    'File /oname=LICENSE "${TAURIDIR}\..\LICENSE"'
    'File /oname=THIRD_PARTY_NOTICES.md "${TAURIDIR}\..\THIRD_PARTY_NOTICES.md"'
    'WriteUninstaller "$TndStage.tnd\app\uninstall.exe"'
    '${If} ${Errors}'
    '${OrIfNot} ${FileExists} "$TndStage.tnd\app\uninstall.exe"'
    'SetErrors'
    'SetOutPath "$TndStage.tnd"'
) 'staged application'

# Zero runtime PowerShell/cmd/nsExec across hooks.nsh, template.nsi, and reinstall.nsh
foreach ($srcPair in @(
    @{ Name = 'hooks.nsh'; Text = $hooks },
    @{ Name = 'template.nsi'; Text = $template },
    @{ Name = 'reinstall.nsh'; Text = $reinstall }
)) {
    $runtimeBlocks = [regex]::Matches($srcPair.Text, '(?ms)^(?:!macro|Function|Section)\s+.*?^(?:!macroend|FunctionEnd|SectionEnd)')
    if ($srcPair.Name -eq 'hooks.nsh' -and $runtimeBlocks.Count -eq 0) {
        throw 'No runtime NSIS hook blocks found'
    }
    foreach ($block in $runtimeBlocks) {
        if ($block.Value -imatch 'powershell|cmd\.exe|nsExec::') {
            throw "Runtime NSIS block in $($srcPair.Name) must not invoke PowerShell, cmd.exe, or nsExec"
        }
    }
}

# Custom NSIS template invariants (P0-3, P0-4, P1-1)
if ($template -imatch 'CheckIfAppIsRunning|process\.nsh|RestartManager\.nsh|RmShutdown|RmForceShutdown') {
    throw 'template.nsi must never include stock Restart Manager / process.nsh / RmShutdown force termination'
}
if ($template.Contains('pages\reinstall.nsh') -or !$template.Contains('!include "${TAURIDIR}\nsis\reinstall.nsh"')) {
    throw 'template.nsi must include custom ${TAURIDIR}\nsis\reinstall.nsh'
}
Assert-HookOrder $template @(
    '!define TND_GUI_SOURCE "{{main_binary_path}}"'
    '!include "{{installer_hooks}}"'
) 'template header'

$detect = [regex]::Match($reinstall, '(?ms)^Function DetectPreviousInstall\b(.*?)^FunctionEnd').Groups[1].Value
Assert-HookOrder $detect @(
    'StrCpy $TndAutoUpgrade 0'
    'ReadRegStr $ExistingVersion SHCTX "${UNINSTKEY}" "DisplayVersion"'
    '${If} $ExistingVersion != ""'
    'nsis_tauri_utils::SemverCompare "${VERSION}" $ExistingVersion'
    'Call FindWixInstall'
    '${If} $WixUninstallKey != ""'
    '${If} $VersionCompareResult <> -1'
    '${VersionCompare} "${VERSION}" "$ExistingVersion" $VersionCompareResult'
    '${ElseIf} $VersionCompareResult = 1'
    '${AndIf} $ExistingVersion != ""'
    '${AndIf} "$ExistingUninstallKeyValue$ExistingUninstallString" != ""'
    'StrCpy $TndAutoUpgrade 1'
) 'only a known older NSIS installation bypasses interactive consent'
Assert-HookOrder ([regex]::Match($template, '(?ms)^Function \.onInit\b(.*?)^FunctionEnd').Groups[1].Value) @(
    'Call DetectPreviousInstall'
    '${If} $VersionCompareResult = -1'
    'SetErrorLevel 46'
    'Quit'
    '${If} $WixUninstallKey != ""'
    '${If} ${Silent}'
    '${OrIf} $PassiveMode = 1'
    '${OrIf} $UpdateMode = 1'
    'SetErrorLevel 1638'
    'Quit'
    '!insertmacro TND_TX_LOCK'
) 'downgrade and unattended MSI migration checks'
foreach ($initName in @('.onInit', 'un.onInit')) {
    $initFn = [regex]::Match($template, '(?ms)^Function ' + [regex]::Escape($initName) + '\b(.*?)^FunctionEnd').Groups[1].Value
    Assert-HookOrder $initFn @(
        '!insertmacro TND_TX_ID_INIT'
        '!insertmacro TND_TX_LOCK'
    ) $initName
}

$secInstall = [regex]::Match($template, '(?ms)^Section Install\b(.*?)^SectionEnd').Groups[1].Value
if ($secInstall.Contains('TND_TX_LOCK')) {
    throw 'Section Install runs on a worker thread and must not acquire TND_TX_LOCK (must stay on UI thread in .onInit)'
}
Assert-HookOrder $secInstall @(
    '!insertmacro NSIS_HOOK_PREINSTALL'
    '!insertmacro TND_PREPARE install'
    '!insertmacro TND_INSTALL'
    'Call CreateOrUpdateStartMenuShortcut'
    '!insertmacro NSIS_HOOK_POSTINSTALL'
    'ClearErrors'
    'WriteRegStr SHCTX "${UNINSTKEY}" "UninstallString"'
    '${If} ${Errors}'
    'SetErrorLevel 45'
    'WriteRegStr SHCTX "${UNINSTKEY}" "DisplayVersion" "${VERSION}"'
    '${If} ${Errors}'
    'SetErrorLevel 45'
) 'Section Install'
if ($secInstall -imatch '(?m)^\s*(?:File|WriteUninstaller|Delete)\s') {
    throw 'Only the native transaction may replace installed application files'
}

$secUninstall = [regex]::Match($template, '(?ms)^Section Uninstall\b(.*?)^SectionEnd').Groups[1].Value
if ($secUninstall.Contains('TND_TX_LOCK')) {
    throw 'Section Uninstall runs on a worker thread and must not acquire TND_TX_LOCK (must stay on UI thread in un.onInit)'
}
Assert-HookOrder $secUninstall @(
    '!insertmacro NSIS_HOOK_PREUNINSTALL'
    '${If} $UpdateMode <> 1'
    '!insertmacro TND_PREPARE remove'
    '!insertmacro TND_MANAGE remove ""'
    'ClearErrors'
    'Delete "$INSTDIR\${MAINBINARYNAME}.exe"'
    '${If} ${Errors}'
    'SetErrorLevel 40'
    '${If} $UpdateMode <> 1'
    'Delete "$INSTDIR\uninstall.exe"'
    '${If} $EXEPATH != "$INSTDIR\uninstall.exe"'
    '${If} $UpdateMode <> 1'
    'DeleteRegKey HKLM "${UNINSTKEY}"'
    '!insertmacro NSIS_HOOK_POSTUNINSTALL'
) 'Section Uninstall'
# `RMDir /r` enters links, and this process is elevated: only the native code deletes trees.
if (($template + $hooks + $reinstall) -imatch 'RMDir\s+/r\b' -or
    [regex]::Matches($template + $hooks, 'TND_MANAGE delete-data').Count -ne 1 -or
    [regex]::Matches($template + $hooks, '--pc-settings').Count -ne 1) {
    throw 'App data must be deleted only by TND_MANAGE delete-data, and only on the choice of the user'
}
# The box on the page is the only way to the settings of the PC, `/DELETEAPPDATA` is not.
Assert-HookOrder ([regex]::Match($template, '(?ms)^Function un\.TndConfirmLeave\b(.*?)^FunctionEnd').Groups[1].Value) @(
    'Call un.ConfirmLeave'
    'StrCpy $TndDeleteData ""'
    '${If} $DeleteAppDataCheckboxState = 1'
    'StrCpy $TndDeleteData "--pc-settings"'
) 'un.TndConfirmLeave'
# `/DELETEAPPDATA=0` or anything else behind the switch deletes nothing.
$uninstInit = [regex]::Match($template, '(?ms)^Function un\.onInit\b(.*?)^FunctionEnd').Groups[1].Value
if (!(($uninstInit -replace '\s+', ' ').Contains(('${GetOptions} $InstallerArgs "/DELETEAPPDATA" $DeleteAppDataCheckboxState ' +
    '${IfNot} ${Errors} ${AndIf} $DeleteAppDataCheckboxState == "" StrCpy $DeleteAppDataCheckboxState 1 ' +
    '${Else} StrCpy $DeleteAppDataCheckboxState 0 ${EndIf}')))) {
    throw '/DELETEAPPDATA must count only without a value'
}
# The setup wizard installs with /S, which stores no language: without the guard the
# uninstaller asks for one first, although the selector is off.
# NSIS shows its first language when it has none for the language of Windows.
if ($nsis.languages[0] -cne 'English') { throw 'English must be the first NSIS language' }
if ($nsis.displayLanguageSelector -ne $false -or
    [regex]::Matches($template, 'MUI_UNGETLANGUAGE|MUI_LANGDLL_DISPLAY').Count -ne 2 -or
    !($uninstInit -replace '\s+', ' ').Contains(('!if "${DISPLAYLANGUAGESELECTOR}" == "true" ' +
    '!insertmacro MUI_UNGETLANGUAGE !endif'))) {
    throw 'The uninstaller must use the language of Windows and not ask for one'
}
# The data goes last: after the service and the app, before the uninstaller and the entry.
Assert-HookOrder $secUninstall @(
    '!insertmacro TND_MANAGE remove ""'
    'Delete "$INSTDIR\${MAINBINARYNAME}.exe"'
    '${If} $UpdateMode <> 1'
    '${If} $DeleteAppDataCheckboxState = 1'
    '!insertmacro TND_MANAGE delete-data "$TndDeleteData"'
    'Delete "$INSTDIR\uninstall.exe"'
    'DeleteRegKey HKLM "${UNINSTKEY}"'
) 'data deletion'

foreach ($cbName in @('.onInstFailed', 'un.onUninstFailed')) {
    $cb = [regex]::Match($template, '(?ms)^Function ' + [regex]::Escape($cbName) + '\b(.*?)^FunctionEnd').Groups[1].Value
    Assert-HookOrder $cb @(
        '${If} $TndTxMutex != ""'
        '${AndIf} $TndTxMutex != 0'
        '!insertmacro TND_RESUME_SERVICE'
        '!insertmacro TND_TX_UNLOCK'
    ) $cbName
}
foreach ($cbName in @('.onInstSuccess', '.onGUIEnd', 'un.onUninstSuccess', 'un.onGUIEnd')) {
    $cb = [regex]::Match($template, '(?ms)^Function ' + [regex]::Escape($cbName) + '\b(.*?)^FunctionEnd').Groups[1].Value
    if (!$cb.Contains('!insertmacro TND_TX_UNLOCK')) {
        throw "$cbName must release the transaction mutex via TND_TX_UNLOCK"
    }
}

# All NSIS upgrades run in place. Only real removals release the UI mutex to a child.
$pageReinst = [regex]::Match($reinstall, '(?ms)^Function PageReinstall\b(.*?)^FunctionEnd').Groups[1].Value
$leaveReinst = [regex]::Match($reinstall, '(?ms)^Function PageLeaveReinstall\b(.*?)^FunctionEnd').Groups[1].Value
Assert-HookOrder $pageReinst @(
    'StrCpy $ReinstallMessage "$(tndMsiMigration)"'
    'StrCpy $ReinstallMessage "$(olderOrUnknownVersionInstalled)"'
    'GetDlgItem $0 $HWNDPARENT 1'
    '${If} $TndAutoUpgrade == 1'
    '${OrIf} $UpdateMode == 1'
    'STR:$(^InstallBtn)'
    '${Else}'
    'STR:$(^NextBtn)'
    '${If} $VersionCompareResult = 1'
    '${OrIf} $WixUninstallKey != ""'
    '${OrIf} $UpdateMode = 1'
    'nsDialogs::Show'
    'Return'
    '${NSD_CreateRadioButton}'
) 'maintenance navigation including Back from consent'
Assert-HookOrder $leaveReinst @(
    '${If} $WixUninstallKey != ""'
    '${OrIf} $UpdateMode = 1'
    '${OrIf} $PassiveMode = 1'
    '${OrIf} $VersionCompareResult <> 0'
    'Return'
    '${NSD_GetState} $ReinstallSecondOption $ReinstallSelection'
    '${If} $ReinstallSelection = ${BST_CHECKED}'
    'Call RunMaintenanceUninstaller'
    '!insertmacro TND_TX_UNLOCK'
    'SetErrorLevel 0'
    'Quit'
) 'explicit same-version removal'
Assert-HookOrder $consentLeave @(
    '${If} $WixUninstallKey != ""'
    'Call RunMaintenanceUninstaller'
    '${NSD_GetState} $TndCheckbox $0'
) 'only Install, not Next or Back, may remove an MSI'
$maintenance = [regex]::Match($reinstall, '(?ms)^Function RunMaintenanceUninstaller\b(.*?)^FunctionEnd').Groups[1].Value
if ($reinstall.Contains('/UPDATE') -or $reinstall.Contains('Delete "$PreviousInstallDir\uninstall.exe"')) {
    throw 'Only the child may remove live files, never an in-place upgrade or its parent'
}
Assert-HookOrder $maintenance @(
    'SetOutPath "$PROGRAMFILES64"'
    '${If} $PreviousInstallDir != "$PROGRAMFILES64\${PRODUCTNAME}"'
    'GetTempFileName $TndStage "$PROGRAMFILES64"'
    'WriteUninstaller "$TndStage.exe"'
    '${OrIfNot} ${FileExists} "$TndStage.exe"'
    'StrCpy $UninstallCommand ''"$TndStage.exe" _?=$PreviousInstallDir'''
    '!insertmacro TND_TX_UNLOCK'
    'ExecWait ''$UninstallCommand'' $UninstallExitCode'
    'Delete "$TndStage.exe"'
    'Delete "$TndStage"'
    '!insertmacro TND_TX_LOCK'
    '${If} $UninstallExitCode = 1'
    '${If} $UninstallExitCode <> 0'
) 'journal recovery must be able to replace the live uninstaller'

$svcMain = [IO.File]::ReadAllText((Join-Path $repo 'crates\service\src\main.rs'))
$hostDirRs = [IO.File]::ReadAllText((Join-Path $repo 'crates\service\src\manage\host_dir.rs'))
if (!$svcMain.Contains('windows_subsystem = "windows"') -or
    !$hostDirRs.Contains('SYSTEM_DIR_SDDL') -or
    !$hostDirRs.Contains('FILE_FLAG_OPEN_REPARSE_POINT') -or
    !$hostDirRs.Contains('PROTECTED_DACL_SECURITY_INFORMATION')) {
    throw 'Missing GUI subsystem or protected native host storage ACL invariants'
}

if ($template.Contains('MUI_PAGE_DIRECTORY') -or
    $secInstall.IndexOf('SetOutPath') -ge 0) {
    throw 'The folder is fixed: no directory page, and nothing may create another folder before PREINSTALL'
}
# Keep OUTDIR outside the live directory until the new service and application commit.
$preInstall = [regex]::Match($hooks, '(?ms)^!macro NSIS_HOOK_PREINSTALL\s+(.*?)^!macroend').Groups[1].Value
$steps = $preInstall -split '\r?\n' | ForEach-Object { $_.Trim() } |
    Where-Object { $_ -and !$_.StartsWith(';') }
$required = @(
    'SetRegView 64'
    'StrCpy $INSTDIR "$PROGRAMFILES64\TailnetDesk"'
    'ClearErrors'
    'SetOutPath "$PROGRAMFILES64"'
    '${If} ${Errors}'
    'SetErrorLevel 45'
    'Abort "$(tndServiceAccessError)"'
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

Assert-HookOrder $manage @(
    'GetTempFileName $TndStage "$PROGRAMFILES64"'
    'CreateDirectory "$TndStage.tnd"'
    'SetOutPath "$TndStage.tnd"'
    'File /oname=tailnet-desk-svc.exe "${TND_SERVICE_SOURCE}"'
    '!if "${ACTION}" == "install"'
    '!insertmacro TND_STAGE_APPLICATION'
    '${IfNot} ${Errors}'
    'ExecWait'
    'StrCpy $TndManageExit $0'
    'SetOutPath "$PROGRAMFILES64"'
    'Delete "$TndStage.tnd\service.new"'
    'Delete "$TndStage.tnd\app\application.json"'
    'Delete "$TndStage.tnd\app\rollback.json"'
    'Delete "$TndStage.tnd\app\tailnet-desk.exe"'
    'Delete "$TndStage.tnd\app\uninstall.exe"'
    'RMDir "$TndStage.tnd\app"'
    'Delete "$TndStage.tnd\tailnet-desk-svc.exe"'
    'RMDir "$TndStage.tnd"'
    'Delete "$TndStage"'
    'Pop $0'
    'SetRebootFlag true'
) 'TND_MANAGE'

if ($postInstall.Contains('TND_MANAGE install')) {
    throw 'POSTINSTALL must not run a second service transaction'
}
$postRemoveCode = ($postRemove -split '\r?\n' | ForEach-Object { $_.Trim() } | Where-Object { $_ -and !$_.StartsWith(';') }) -join "`n"
if ($postRemoveCode.Contains('TND_MANAGE remove')) {
    throw 'POSTUNINSTALL must not duplicate TND_MANAGE remove (moved earlier in Section Uninstall)'
}

# Windows keeps a folder that is the current directory of a process, and TND_MANAGE goes back
# to $INSTDIR: leave it after the last step that can still stop the removal, and for good.
$leave = 'SetOutPath "$PROGRAMFILES64"'
Assert-HookOrder $secUninstall @(
    '!insertmacro TND_MANAGE delete-data "$TndDeleteData"'
    'Delete "$INSTDIR\uninstall.exe"'
    'Abort "$(tndServiceAccessError)"'
    $leave
    'RMDir "$INSTDIR"'
    '!insertmacro NSIS_HOOK_POSTUNINSTALL'
) 'leaving the program folder'
$afterLeave = $secUninstall.Substring($secUninstall.IndexOf($leave) + $leave.Length) + $postRemoveCode
if ($afterLeave -imatch 'SetOutPath|\$OUTDIR|TND_MANAGE|TND_RESUME_SERVICE|\bAbort\b') {
    throw 'Section Uninstall must not return to the program folder, or stop, after it left it'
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
) 'POSTINSTALL shortcut'

Assert-HookOrder $postRemove @(
    '${If} $UpdateMode != 1'
    '!insertmacro IsShortcutTarget "$DESKTOP\TailnetDesk.lnk" "$INSTDIR\tailnet-desk.exe"'
    '${If} $0 == 1'
    'Delete "$DESKTOP\TailnetDesk.lnk"'
    '${EndIf}'
    $notify
    '${EndIf}'
) 'POSTUNINSTALL'

$OutputEncoding = [Text.UTF8Encoding]::new($false)
$source = @'
Unicode true
Name "Syntax check"
OutFile "@RELEASE@\compile probe.exe"
RequestExecutionLevel admin
!include "MUI2.nsh"
!include "WordFunc.nsh"
!include "StrFunc.nsh"
${StrCase}
${StrLoc}
!addplugindir "@PLUGINS@"
!define TAURIDIR "@TAURI@"
!define TND_GUI_SOURCE "@RELEASE@\tailnet-desk.exe"
!include "@TAURI@\nsis\hooks.nsh"
!if "${TND_SERVICE_SHA256}" != "@SERVICE_HASH@"
  !error "The service must come from the GUI output directory"
!endif
!define MUI_ICON "@TAURI@\icons\icon.ico"
!define MUI_UNICON "@TAURI@\icons\icon.ico"
!define MUI_HEADERIMAGE
!define MUI_HEADERIMAGE_BITMAP "@TAURI@\installer\header.bmp"
!define MUI_WELCOMEFINISHPAGE_BITMAP "@TAURI@\installer\sidebar.bmp"
!define PRODUCTNAME "TailnetDesk"
!define MANUFACTURER "shrimpdev-win"
!define MAINBINARYNAME "tailnet-desk"
!define ALLOWDOWNGRADES "false"
!define WINDOWSUNINSTKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall"
Var UpdateMode
Var PassiveMode
Var NoShortcutMode
Var WixUninstallKey
Var PreviousInstallDir
Var ExistingVersion
Var VersionCompareResult
; Match helper signatures supplied by template.nsi.
Function CreateOrUpdateStartMenuShortcut
FunctionEnd
Function GetPreviousInstallLocation
  StrCpy $PreviousInstallDir "$PROGRAMFILES64\TailnetDesk"
FunctionEnd
!macro SetLnkAppUserModelId shortcut
!macroend
!macro IsShortcutTarget shortcut target
  Push 0
!macroend
!define VERSION "@VERSION@"
!define UNINSTKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\TailnetDesk"
!insertmacro MUI_PAGE_WELCOME
!include "@TAURI@\nsis\reinstall.nsh"
Page custom PageReinstall PageLeaveReinstall
Page custom TndConsent TndConsentLeave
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
  StrCpy $NoShortcutMode 0
  StrCpy $WixUninstallKey ""
  StrCpy $PreviousInstallDir ""
  StrCpy $ExistingVersion ""
  Call DetectPreviousInstall
  StrCpy $Webview2DownloadResult ""
  StrCpy $Webview2InstallExitCode ""
  !insertmacro TND_TX_ID_INIT
  !insertmacro TND_TX_LOCK
FunctionEnd
Function un.onInit
  !insertmacro TND_TX_ID_INIT
  !insertmacro TND_TX_LOCK
FunctionEnd
Section "Main"
!insertmacro NSIS_HOOK_PREINSTALL
!insertmacro TND_PREPARE install
!insertmacro TND_INSTALL
!insertmacro NSIS_HOOK_POSTINSTALL
SectionEnd
Function .onInstSuccess
  !insertmacro TND_TX_UNLOCK
FunctionEnd
Function .onInstFailed
  ${If} $TndTxMutex != ""
  ${AndIf} $TndTxMutex != 0
    !insertmacro TND_RESUME_SERVICE
    !insertmacro TND_TX_UNLOCK
  ${EndIf}
FunctionEnd
Function .onGUIEnd
  !insertmacro TND_TX_UNLOCK
FunctionEnd
Section "Uninstall"
StrCpy $UpdateMode 0
!insertmacro NSIS_HOOK_PREUNINSTALL
${If} $UpdateMode <> 1
  !insertmacro TND_PREPARE remove
  !insertmacro TND_MANAGE remove ""
  StrCpy $TndDeleteData ""
  !insertmacro TND_MANAGE delete-data "$TndDeleteData"
${EndIf}
!insertmacro NSIS_HOOK_POSTUNINSTALL
SectionEnd
Function un.onUninstSuccess
  !insertmacro TND_TX_UNLOCK
FunctionEnd
Function un.onUninstFailed
  ${If} $TndTxMutex != ""
  ${AndIf} $TndTxMutex != 0
    !insertmacro TND_RESUME_SERVICE
    !insertmacro TND_TX_UNLOCK
  ${EndIf}
FunctionEnd
Function un.onGUIEnd
  !insertmacro TND_TX_UNLOCK
FunctionEnd
'@
$source = $source.Replace('@LANGUAGES@',($languageMacros -join [Environment]::NewLine))
$source = $source.Replace('@LANGUAGEFILES@',($languageFiles -join [Environment]::NewLine))
$source = $source.Replace('@TAURI@',$tauri).Replace('@PLUGINS@',$Plugins).Replace('@VERSION@',$version)
# Exercise a non-default target with spaces and Korean characters, without running any installer.
$target = Join-Path ([IO.Path]::GetTempPath()) ("tnd $([char]0xD55C)$([char]0xAE00) " + [guid]::NewGuid().ToString('N'))
$release = Join-Path $target 'release'
$service = Join-Path $release 'tailnet-desk-svc.exe'
$app = Join-Path $release 'tailnet-desk.exe'
$previousBuildId = $env:TND_NSIS_BUILD_ID
New-Item -Path $release -ItemType Directory | Out-Null
try {
    Set-Content -LiteralPath $app -Value 'GUI in NSIS' -Encoding ASCII
    Set-Content -LiteralPath $service -Value 'service' -Encoding ASCII
    $serviceHash = (Get-FileHash -LiteralPath $service).Hash
    $appHash = (Get-FileHash -LiteralPath $app).Hash
    $source = $source.Replace('@RELEASE@',$release).Replace('@SERVICE_HASH@',$serviceHash)
    $env:TND_NSIS_BUILD_ID = [guid]::NewGuid().ToString('D')
    $receipt = "$app.$env:TND_NSIS_BUILD_ID.sha256"
    [IO.File]::Open($receipt, [IO.FileMode]::CreateNew).Dispose()
    $source | & $Compiler /WX /V3 /NOCD /INPUTCHARSET UTF8 -
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    Set-Content -LiteralPath $app -Value 'Restored GUI' -Encoding ASCII
    $raw = Join-Path $release 'compile probe.exe'
    $rawHash = (Get-FileHash -LiteralPath $raw).Hash.ToLowerInvariant()
    $bundled = & node "$repo\scripts\verify\release.cjs" payload $env:TND_NSIS_BUILD_ID $receipt $service $rawHash
    if ($LASTEXITCODE -ne 0) { throw 'Missing or invalid NSIS receipt' }
    $images = $bundled | ConvertFrom-Json
    if ($images.appSha256 -ne $appHash -or $images.serviceSha256 -ne $serviceHash) {
        throw 'The build receipt does not match the binaries in the installer'
    }

    # A direct Tauri invocation has no build reservation and must still compile.
    Remove-Item -LiteralPath Env:TND_NSIS_BUILD_ID
    $source | & $Compiler /WX /V3 /NOCD /INPUTCHARSET UTF8 -
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    Remove-Item -LiteralPath $service
    $ErrorActionPreference = 'Continue'
    try {
        $diagnostics = $source | & $Compiler /WX /V3 /NOCD /INPUTCHARSET UTF8 - 2>&1
    } finally {
        $ErrorActionPreference = 'Stop'
    }
    if ($LASTEXITCODE -eq 0 -or !($diagnostics -match 'Missing sibling service:')) {
        throw "Expected NSIS to reject a missing sibling service. $diagnostics"
    }
} finally {
    $env:TND_NSIS_BUILD_ID = $previousBuildId
    Remove-Item -LiteralPath $target -Recurse -Force
}
Write-Output "NSIS $version /WX passed for $($languages -join ', ') ($($expected.Count) strings per language, template.nsi + reinstall.nsh verified)"
