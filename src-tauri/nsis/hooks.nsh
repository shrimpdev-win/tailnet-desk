!include "LogicLib.nsh"
!include "FileFunc.nsh"
!include "nsDialogs.nsh"
!include "x64.nsh"

; Tauri includes hooks before MUI_PAGE_WELCOME and the language files after it.
!define MUI_HEADERIMAGE_RIGHT
!define MUI_WELCOMEPAGE_TEXT "$(tndWelcome)"

!ifndef TAURIDIR
  !define TAURIDIR "${__FILEDIR__}\.."
!endif
!ifndef TND_SERVICE_SOURCE
  !define TND_SERVICE_SOURCE "${TAURIDIR}\..\target\release\tailnet-desk-svc.exe"
!endif

Var TndOptIn
Var TndDesktop
Var TndNoShortcuts
Var TndCheckbox
Page custom TndConsent TndConsentLeave

; Two protected CI passes. The uninstaller must be signed before it is embedded.
!if "$%TND_SIGN_STAGE%" == "extract"
  !uninstfinalize 'powershell.exe -NoProfile -NonInteractive -File "${TAURIDIR}\ci\uninstaller.ps1" -Action Extract -Target "%1"' = 0
!else if "$%TND_SIGN_STAGE%" == "embed"
  !uninstfinalize 'powershell.exe -NoProfile -NonInteractive -File "${TAURIDIR}\ci\uninstaller.ps1" -Action Embed -Target "%1"' = 0
!endif

; The template defines VERSION, UNINSTKEY and the mode variables after including hooks.
!macro NSIS_HOOK_PREFINISHPAGE
Function TndConsent
  SetRegView 64
  StrCpy $TndOptIn ""
  ReadRegStr $0 HKLM "${UNINSTKEY}" "DisplayVersion"
  ${If} $0 != ""
    nsis_tauri_utils::SemverCompare "${VERSION}" $0
    Pop $1
    ${If} $1 == 1
      ; Keep the service, consent baseline and firewall rule on an in-place update.
      StrCpy $UpdateMode 1
    ${ElseIf} $1 == -1
      MessageBox MB_OK|MB_ICONSTOP "$(newerVersionInstalled)" /SD IDOK
      SetErrorLevel 1
      Quit
    ${EndIf}
  ${EndIf}
  ${If} ${Silent}
  ${OrIf} $PassiveMode == 1
  ${OrIf} $UpdateMode == 1
    Abort
  ${EndIf}
  nsDialogs::Create 1018
  Pop $0
  ${If} $0 == error
    Abort
  ${EndIf}
  !insertmacro MUI_HEADER_TEXT "$(tndConsentTitle)" "$(tndConsentCaption)"
  ${NSD_CreateLabel} 0 8u 100% 52u "$(tndConsentInfo)"
  Pop $0
  ${NSD_CreateCheckbox} 0 66u 100% 30u "$(tndConsentCheck)"
  Pop $TndCheckbox
  ${NSD_Uncheck} $TndCheckbox
  nsDialogs::Show
FunctionEnd

Function TndConsentLeave
  ${NSD_GetState} $TndCheckbox $0
  ${If} $0 == ${BST_CHECKED}
    StrCpy $TndOptIn "-OptIn"
  ${EndIf}
FunctionEnd
!macroend

!macro TND_MANAGE ACTION OPTIONS
  SetRegView 64
  InitPluginsDir
  Push $0
  Push $OUTDIR
  SetOutPath "$PLUGINSDIR"
  File /oname=tnd-service.ps1 "${TAURIDIR}\nsis\service.ps1"
  !if "${ACTION}" == "Install"
    File /oname=tailnet-desk-svc.exe "${TND_SERVICE_SOURCE}"
  !endif
  Pop $0
  SetOutPath "$0"
  StrCpy $0 "$SYSDIR"
  ${If} ${IsWow64}
    StrCpy $0 "$WINDIR\Sysnative"
  ${EndIf}
  nsExec::ExecToLog '"$0\WindowsPowerShell\v1.0\powershell.exe" -NoLogo -NoProfile -NonInteractive -ExecutionPolicy RemoteSigned -File "$PLUGINSDIR\tnd-service.ps1" -Action ${ACTION} ${OPTIONS}'
  Pop $0
  ${If} $0 == 3010
    SetRebootFlag true
    SetErrorLevel 3010
    Abort "$(tndServiceRestart)"
  ${ElseIf} $0 != 0
    SetErrorLevel 1
    !if "${ACTION}" == "Install"
      Abort "$(tndServiceInstallError)"
    !else
      Abort "$(tndServiceRemoveError)"
    !endif
  ${EndIf}
  Pop $0
!macroend

; The branded installer passes explicit choices to the silent payload.
; Interactive installs continue to use the consent and finish pages.
!macro TND_OPTIONS
  ${If} ${Silent}
    Push $0
    Push $1
    StrCpy $TndOptIn ""
    StrCpy $TndDesktop 0
    ${GetParameters} $0
    ${GetOptions} $0 "/TND_OPTIN=" $1
    ${If} $1 == "1"
      StrCpy $TndOptIn "-OptIn"
    ${EndIf}
    ${GetOptions} $0 "/TND_DESKTOP=" $1
    ${If} $1 == "1"
      StrCpy $TndDesktop 1
    ${EndIf}
    ClearErrors
    Pop $1
    Pop $0
    ; Tauri would create both shortcuts before POSTINSTALL in silent mode.
    StrCpy $TndNoShortcuts $NoShortcutMode
    StrCpy $NoShortcutMode 1
  ${EndIf}
!macroend

!macro NSIS_HOOK_PREINSTALL
  SetRegView 64
  ; Tauri already set OUTDIR from the directory page, /D or the previous install.
  ; Reset both paths before it checks the running app and extracts the main file.
  StrCpy $INSTDIR "$PROGRAMFILES64\TailnetDesk"
  ClearErrors
  SetOutPath "$INSTDIR"
  ${If} ${Errors}
    SetErrorLevel 1
    Abort "$(^ErrorCreating)$INSTDIR"
  ${EndIf}
  !insertmacro TND_OPTIONS
!macroend

!macro NSIS_HOOK_POSTINSTALL
  !insertmacro TND_MANAGE Install "$TndOptIn"
  ${If} ${Silent}
    StrCpy $NoShortcutMode $TndNoShortcuts
    Call CreateOrUpdateStartMenuShortcut
  ${EndIf}
  ; Refresh only our own existing shortcut, including interactive upgrades.
  ; A missing desktop link is created solely on explicit silent opt-in.
  SetShellVarContext all
  Push $0
  StrCpy $0 0
  ${If} ${FileExists} "$DESKTOP\TailnetDesk.lnk"
    !insertmacro IsShortcutTarget "$DESKTOP\TailnetDesk.lnk" "$INSTDIR\tailnet-desk.exe"
    Pop $0
  ${ElseIf} ${Silent}
    ${If} $TndDesktop == 1
      StrCpy $0 1
    ${EndIf}
  ${EndIf}
  ${If} $0 == 1
    ClearErrors
    CreateShortcut "$DESKTOP\TailnetDesk.lnk" "$INSTDIR\tailnet-desk.exe" "" "$INSTDIR\tailnet-desk.exe" 0
    ${IfNot} ${Errors}
      !insertmacro SetLnkAppUserModelId "$DESKTOP\TailnetDesk.lnk"
    ${Else}
      DetailPrint "TailnetDesk desktop shortcut update failed."
    ${EndIf}
  ${EndIf}
  Pop $0
  System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  SetRegView 64
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  ${If} $UpdateMode != 1
    !insertmacro TND_MANAGE Remove ""
    SetRegView 64
    DeleteRegValue HKCU "Software\Microsoft\Windows\CurrentVersion\Run" "TailnetDesk"
    ClearErrors
    ; Tauri may have switched back to the current user during data removal.
    SetShellVarContext all
    !insertmacro IsShortcutTarget "$DESKTOP\TailnetDesk.lnk" "$INSTDIR\tailnet-desk.exe"
    Pop $0
    ${If} $0 == 1
      Delete "$DESKTOP\TailnetDesk.lnk"
    ${EndIf}
    System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'
  ${EndIf}
!macroend
