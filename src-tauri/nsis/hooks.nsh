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
    StrCpy $TndOptIn "--opt-in"
  ${EndIf}
FunctionEnd
!macroend

!tempfile TND_DIGEST_FILE
!system `powershell.exe -NoProfile -NonInteractive -Command "Set-Content -LiteralPath '${TND_DIGEST_FILE}' -Encoding ASCII -NoNewline -Value (Get-FileHash -Algorithm SHA256 -LiteralPath '${TND_SERVICE_SOURCE}').Hash"` = 0
!define /file TND_SERVICE_SHA256 "${TND_DIGEST_FILE}"
!delfile "${TND_DIGEST_FILE}"

Var TndStage

!macro TND_MANAGE ACTION OPTIONS
  SetRegView 64
  Push $0
  Push $OUTDIR
  ; Use built-in instructions only. No external script host or caller-writable
  ; plugin directory participates in staging or launching the service transaction.
  ClearErrors
  SetOutPath "$PROGRAMFILES64"
  GetTempFileName $TndStage "$PROGRAMFILES64"
  ${If} ${Errors}
    Pop $OUTDIR
    ${If} ${FileExists} "$OUTDIR"
      SetOutPath "$OUTDIR"
    ${EndIf}
    Pop $0
    SetErrorLevel 1
    Abort "Cannot reserve service staging path"
  ${EndIf}
  ; Reserve the name until the transaction finishes. Program Files is the
  ; trusted parent even when the application directory is being removed.
  ${If} ${FileExists} "$TndStage.tnd"
    Delete "$TndStage"
    Pop $OUTDIR
    ${If} ${FileExists} "$OUTDIR"
      SetOutPath "$OUTDIR"
    ${EndIf}
    Pop $0
    SetErrorLevel 1
    Abort "Cannot secure service staging directory"
  ${EndIf}
  ClearErrors
  CreateDirectory "$TndStage.tnd"
  ${If} ${Errors}
    Delete "$TndStage"
    Pop $OUTDIR
    ${If} ${FileExists} "$OUTDIR"
      SetOutPath "$OUTDIR"
    ${EndIf}
    Pop $0
    SetErrorLevel 1
    Abort "Cannot secure service staging directory"
  ${EndIf}
  ClearErrors
  SetOutPath "$TndStage.tnd"
  ${IfNot} ${Errors}
    File /oname=tailnet-desk-svc.exe "${TND_SERVICE_SOURCE}"
  ${EndIf}
  StrCpy $0 1
  ${IfNot} ${Errors}
    ExecWait '"$TndStage.tnd\tailnet-desk-svc.exe" --manage-service ${ACTION} --expected-hash ${TND_SERVICE_SHA256} ${OPTIONS}' $0
    ${If} ${Errors}
      StrCpy $0 1
    ${EndIf}
  ${EndIf}
  SetOutPath "$PROGRAMFILES64"
  Delete "$TndStage.tnd\tailnet-desk-svc.exe"
  RMDir "$TndStage.tnd"
  Delete "$TndStage"
  Pop $OUTDIR
  ${If} ${FileExists} "$OUTDIR"
    SetOutPath "$OUTDIR"
  ${EndIf}
  ${If} $0 == 3010
    Pop $0
    SetRebootFlag true
    SetErrorLevel 3010
    Abort "$(tndServiceRestart)"
  ${ElseIf} $0 != 0
    Pop $0
    SetErrorLevel 1
    !if "${ACTION}" == "install"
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
      StrCpy $TndOptIn "--opt-in"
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
  !insertmacro TND_MANAGE install "$TndOptIn"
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
    !insertmacro TND_MANAGE remove ""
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
