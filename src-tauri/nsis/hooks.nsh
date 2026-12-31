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
!ifndef TND_GUI_SOURCE
  !error "The Tauri main binary path is required"
!endif
; Anchor the replacement to the final component. A Windows path cannot contain '|'.
!searchreplace TND_GUI_PATH "${TND_GUI_SOURCE}" "/" "\"
!searchreplace TND_SERVICE_SOURCE "${TND_GUI_PATH}|" "\tailnet-desk.exe|" "\tailnet-desk-svc.exe"
!if "${TND_SERVICE_SOURCE}" == "${TND_GUI_PATH}|"
  !error "Expected tailnet-desk.exe at the Tauri main binary path: ${TND_GUI_SOURCE}"
!endif
!if ! /FileExists "${TND_SERVICE_SOURCE}"
  !error "Missing sibling service: ${TND_SERVICE_SOURCE}"
!endif

Var TndOptIn
Var TndDesktop
Var TndNoShortcuts
Var TndCheckbox
Var TndAutoUpgrade
Var TndTxMutex
Var TndTxNamespace
Var TndTxId
Var TndDeleteData

!if ${NSIS_PTR_SIZE} == 8
  !define TND_SA_SIZE 24
!else
  !define TND_SA_SIZE 12
!endif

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
  ${If} ${Silent}
  ${OrIf} $PassiveMode == 1
  ${OrIf} $UpdateMode == 1
  ${OrIf} $TndAutoUpgrade == 1
    Abort
  ${EndIf}
  nsDialogs::Create 1018
  Pop $0
  ${If} $0 == error
    SetErrorLevel 2
    Quit
  ${EndIf}
  !insertmacro MUI_HEADER_TEXT "$(tndConsentTitle)" "$(tndConsentCaption)"
  ${NSD_CreateLabel} 0 4u 100% 76u "$(tndConsentInfo)"
  Pop $0
  ${NSD_CreateCheckbox} 0 86u 100% 20u "$(tndConsentCheck)"
  Pop $TndCheckbox
  ${NSD_Uncheck} $TndCheckbox
  ${If} $WixUninstallKey != ""
    ${NSD_CreateLabel} 0 108u 100% 28u "$(tndMsiMigration)"
    Pop $0
  ${EndIf}
  ; The installation starts right after this page.
  GetDlgItem $0 $HWNDPARENT 1
  SendMessage $0 ${WM_SETTEXT} 0 "STR:$(^InstallBtn)"
  nsDialogs::Show
FunctionEnd

Function TndConsentLeave
  ${If} $WixUninstallKey != ""
    Call RunMaintenanceUninstaller
  ${EndIf}
  ${NSD_GetState} $TndCheckbox $0
  ${If} $0 == ${BST_CHECKED}
    StrCpy $TndOptIn "--opt-in"
  ${EndIf}
FunctionEnd
!macroend

; Compile-time SHA-256 hashes only (never invoked at installer runtime).
!tempfile TND_DIGEST_FILE
!system `powershell.exe -NoProfile -NonInteractive -Command "Set-Content -LiteralPath '${TND_DIGEST_FILE}' -Encoding ASCII -NoNewline -Value (Get-FileHash -Algorithm SHA256 -LiteralPath '${TND_SERVICE_SOURCE}').Hash"` = 0
!define /file TND_SERVICE_SHA256 "${TND_DIGEST_FILE}"
!delfile "${TND_DIGEST_FILE}"

!tempfile TND_GUI_HASH_FILE
!system `powershell.exe -NoProfile -NonInteractive -Command "Set-Content -LiteralPath '${TND_GUI_HASH_FILE}' -Encoding ASCII -NoNewline -Value (Get-FileHash -Algorithm SHA256 -LiteralPath '${TND_GUI_SOURCE}').Hash"` = 0
!define /file TND_GUI_SHA256 "${TND_GUI_HASH_FILE}"
!delfile "${TND_GUI_HASH_FILE}"

; Tauri restores the unbundled GUI after makensis. Only the build that
; reserved this receipt gets the exact hashes checked by the installer.
!define TND_RECEIPT "${TND_GUI_PATH}.$%TND_NSIS_BUILD_ID%.sha256"
!if /FileExists "${TND_RECEIPT}"
  !finalize 'node "${TAURIDIR}\..\scripts\verify\release.cjs" stamp "$%TND_NSIS_BUILD_ID%" "${TND_RECEIPT}" "%1" "${TND_GUI_SHA256}" "${TND_SERVICE_SHA256}"' = 0
!endif

Var TndStage
Var TndManageExit

; The application directory and service stage share a volume. Leave the app
; stage before ExecWait: the native manager publishes it by directory rename.
!macro TND_STAGE_APPLICATION
  SetOutPath "$TndStage.tnd\app"
  ${If} ${Errors}
    SetErrors
  ${Else}
    File /oname=tailnet-desk.exe "${TND_GUI_SOURCE}"
    File /oname=LICENSE "${TAURIDIR}\..\LICENSE"
    File /oname=THIRD_PARTY_NOTICES.md "${TAURIDIR}\..\THIRD_PARTY_NOTICES.md"
    WriteUninstaller "$TndStage.tnd\app\uninstall.exe"
    ${If} ${Errors}
    ${OrIfNot} ${FileExists} "$TndStage.tnd\app\uninstall.exe"
      SetErrors
    ${Else}
      SetOutPath "$TndStage.tnd"
    ${EndIf}
  ${EndIf}
!macroend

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
  StrCpy $0 45
  ClearErrors
  SetOutPath "$TndStage.tnd"
  ${IfNot} ${Errors}
    File /oname=tailnet-desk-svc.exe "${TND_SERVICE_SOURCE}"
    ${IfNot} ${Errors}
      !if "${ACTION}" == "install"
        !insertmacro TND_STAGE_APPLICATION
      !endif
      ${IfNot} ${Errors}
        ExecWait '"$TndStage.tnd\tailnet-desk-svc.exe" --manage-service ${ACTION} --expected-hash ${TND_SERVICE_SHA256} ${OPTIONS}' $0
        ${If} ${Errors}
          StrCpy $0 1
        ${EndIf}
      ${EndIf}
    ${EndIf}
  ${EndIf}
  ; Preserve the exit code in $TndManageExit before cleanup and Pop $0.
  StrCpy $TndManageExit $0
  SetOutPath "$PROGRAMFILES64"
  !if "${ACTION}" == "install"
    ; On success the whole app directory has already left this stage.
    Delete "$TndStage.tnd\service.new"
    Delete "$TndStage.tnd\app\application.json"
    Delete "$TndStage.tnd\app\rollback.json"
    Delete "$TndStage.tnd\app\tailnet-desk.exe"
    Delete "$TndStage.tnd\app\uninstall.exe"
    Delete "$TndStage.tnd\app\LICENSE"
    Delete "$TndStage.tnd\app\THIRD_PARTY_NOTICES.md"
    RMDir "$TndStage.tnd\app"
  !endif
  Delete "$TndStage.tnd\tailnet-desk-svc.exe"
  RMDir "$TndStage.tnd"
  Delete "$TndStage"
  Pop $OUTDIR
  ${If} ${FileExists} "$OUTDIR"
    SetOutPath "$OUTDIR"
  ${EndIf}
  Pop $0
  ${If} $TndManageExit == 3010
    SetRebootFlag true
    SetErrorLevel 3010
    Abort "$(tndServiceRestart)"
  ${ElseIf} $TndManageExit == 40
    SetErrorLevel 40
    Abort "$(tndPrepLockedError)"
  ${ElseIf} $TndManageExit == 41
    SetErrorLevel 41
    Abort "$(tndPrepOtherSessionError)"
  ${ElseIf} $TndManageExit == 42
    SetErrorLevel 42
    Abort "$(tndPrepStopTimeoutError)"
  ${ElseIf} $TndManageExit == 43
    SetErrorLevel 43
    Abort "$(tndServiceBackupError)"
  ${ElseIf} $TndManageExit == 44
    SetErrorLevel 44
    Abort "$(tndGuiHashError)"
  ${ElseIf} $TndManageExit == 45
    SetErrorLevel 45
    Abort "$(tndServiceAccessError)"
  ${ElseIf} $TndManageExit == 47
    SetErrorLevel 47
    Abort "$(tndDataRemainsError)"
  ${ElseIf} $TndManageExit != 0
    SetErrorLevel 1
    !if "${ACTION}" == "remove"
      Abort "$(tndServiceRemoveError)"
    !else if "${ACTION}" == "delete-data"
      Abort "$(tndDataRemainsError)"
    !else if "${ACTION}" == "prepare-remove"
      Abort "$(tndServiceRemoveError)"
    !else
      Abort "$(tndServiceInstallError)"
    !endif
  ${EndIf}
!macroend

; Unique per-attempt transaction ID (`[A-Za-z0-9]`, 18 chars) initialized on the
; UI thread in `.onInit`/`un.onInit` so `InstallTx` records are strictly scoped
; to the originating installer/uninstaller attempt.
!macro TND_TX_ID_INIT
  Push $0
  Push $1
  System::Call 'kernel32::GetCurrentProcessId() i .r0'
  System::Call 'kernel32::GetTickCount() i .r1'
  IntFmt $0 "%08X" $0
  IntFmt $1 "%08X" $1
  StrCpy $TndTxId "tx$0$1"
  Pop $1
  Pop $0
!macroend

; Full-transaction NSIS mutex inside an Admin-bound Win32 Private Namespace
; (`TailnetDeskSetupBoundary` -> `TailnetDeskSetupNs\TailnetDeskSetupTx`) owned
; exclusively by the main UI thread (`.onInit`/`un.onInit` and `PageLeaveReinstall`)
; so NSIS's Section worker thread exit never turns the mutex into WAIT_ABANDONED (128)
; before `.onInstFailed`/`un.onUninstFailed` completes. Bound to `S-1-5-32-544`
; (`BUILTIN\Administrators`, enabled for both elevated Admins and LocalSystem) with
; protected Admin/SYSTEM-only DACL so a non-admin user can never pre-create or squat
; the lock, and distinct from the child CLI lock (`TailnetDeskManageBoundary` /
; `TailnetDeskManageCli`) so ExecWait never deadlocks.
!macro TND_TX_LOCK
  ${If} $TndTxMutex == ""
  ${OrIf} $TndTxMutex == 0
    Push $0
    Push $1
    Push $2
    Push $3
    Push $4
    Push $5
    Push $6
    Push $7
    StrCpy $0 0
    StrCpy $2 0
    StrCpy $3 0
    StrCpy $5 0
    StrCpy $6 0
    StrCpy $7 0
    ; 1. Build boundary descriptor restricted to BUILTIN\Administrators (S-1-5-32-544).
    System::Call 'advapi32::ConvertStringSidToSidW(w "S-1-5-32-544", *p .r2) i .r4'
    ${If} $4 != 0
    ${AndIf} $2 != 0
      System::Call 'kernel32::CreateBoundaryDescriptorW(w "TailnetDeskSetupBoundary", i 0) p .r3'
      ${If} $3 != 0
        System::Call 'kernel32::AddSIDToBoundaryDescriptor(*p r3r3, p r2) i .r4'
        ${If} $4 != 0
        ${AndIf} $3 != 0
          ; 2. Build protected SYSTEM + Administrators-only security descriptor.
          System::Call 'advapi32::ConvertStringSecurityDescriptorToSecurityDescriptorW(w "D:P(A;;GA;;;SY)(A;;GA;;;BA)", i 1, *p .r5, p 0) i .r4'
          ${If} $4 != 0
          ${AndIf} $5 != 0
            System::Call '*(p ${TND_SA_SIZE}, p r5, p 0) p .r6'
            ${If} $6 != 0
              ; 3. Create or open the private namespace, retrying transient close races.
              StrCpy $1 0
              ${DoWhile} $1 < 5
                System::Call 'kernel32::CreatePrivateNamespaceW(p r6, p r3, w "TailnetDeskSetupNs") p .r7 ?e'
                Pop $4
                ${If} $7 != 0
                  ${ExitDo}
                ${EndIf}
                ${If} $4 == 183
                  System::Call 'kernel32::OpenPrivateNamespaceW(p r3, w "TailnetDeskSetupNs") p .r7 ?e'
                  Pop $4
                  ${If} $7 != 0
                    ${ExitDo}
                  ${EndIf}
                ${Else}
                  ${ExitDo}
                ${EndIf}
                IntOp $1 $1 + 1
                Sleep 20
              ${Loop}
              ${If} $7 != 0
                System::Call 'kernel32::CreateMutexW(p r6, i 0, w "TailnetDeskSetupNs\TailnetDeskSetupTx") p .r0'
              ${EndIf}
            ${EndIf}
          ${EndIf}
        ${EndIf}
      ${EndIf}
    ${EndIf}
    ; Release all temporary descriptor/attribute buffers on every path.
    ${If} $6 != 0
      System::Free $6
    ${EndIf}
    ${If} $5 != 0
      System::Call 'kernel32::LocalFree(p r5)'
    ${EndIf}
    ${If} $3 != 0
      System::Call 'kernel32::DeleteBoundaryDescriptor(p r3)'
    ${EndIf}
    ${If} $2 != 0
      System::Call 'kernel32::LocalFree(p r2)'
    ${EndIf}
    ${If} $0 == 0
      ${If} $7 != 0
        System::Call 'kernel32::ClosePrivateNamespace(p r7, i 0)'
      ${EndIf}
      Pop $7
      Pop $6
      Pop $5
      Pop $4
      Pop $3
      Pop $2
      Pop $1
      Pop $0
      ${IfNot} ${Silent}
        MessageBox MB_OK|MB_ICONSTOP "$(tndPrepStopTimeoutError)" /SD IDOK
      ${EndIf}
      SetErrorLevel 42
      Quit
    ${EndIf}
    System::Call 'kernel32::WaitForSingleObject(p r0, i 0) i .r1'
    ${If} $1 != 0
    ${AndIf} $1 != 128
      System::Call 'kernel32::CloseHandle(p r0)'
      System::Call 'kernel32::ClosePrivateNamespace(p r7, i 0)'
      Pop $7
      Pop $6
      Pop $5
      Pop $4
      Pop $3
      Pop $2
      Pop $1
      Pop $0
      ${IfNot} ${Silent}
        MessageBox MB_OK|MB_ICONSTOP "$(tndPrepStopTimeoutError)" /SD IDOK
      ${EndIf}
      SetErrorLevel 42
      Quit
    ${EndIf}
    StrCpy $TndTxMutex $0
    StrCpy $TndTxNamespace $7
    Pop $7
    Pop $6
    Pop $5
    Pop $4
    Pop $3
    Pop $2
    Pop $1
    Pop $0
  ${EndIf}
!macroend

!macro TND_TX_UNLOCK
  ${If} $TndTxMutex != ""
  ${AndIf} $TndTxMutex != 0
    System::Call 'kernel32::ReleaseMutex(p $TndTxMutex)'
    System::Call 'kernel32::CloseHandle(p $TndTxMutex)'
    StrCpy $TndTxMutex 0
  ${EndIf}
  ${If} $TndTxNamespace != ""
  ${AndIf} $TndTxNamespace != 0
    System::Call 'kernel32::ClosePrivateNamespace(p $TndTxNamespace, i 0)'
    StrCpy $TndTxNamespace 0
  ${EndIf}
!macroend

; Non-aborting best-effort service resume for .onInstFailed / un.onUninstFailed.
; Scoped via --tx-id $TndTxId and never calls Abort or SetErrorLevel so the
; original NSIS failure exit code is preserved.
!macro TND_RESUME_SERVICE
  SetRegView 64
  Push $0
  Push $OUTDIR
  ClearErrors
  SetOutPath "$PROGRAMFILES64"
  GetTempFileName $TndStage "$PROGRAMFILES64"
  ${IfNot} ${Errors}
    ${IfNot} ${FileExists} "$TndStage.tnd"
      ClearErrors
      CreateDirectory "$TndStage.tnd"
      ${IfNot} ${Errors}
        ClearErrors
        SetOutPath "$TndStage.tnd"
        ${IfNot} ${Errors}
          File /oname=tailnet-desk-svc.exe "${TND_SERVICE_SOURCE}"
          ${IfNot} ${Errors}
            ExecWait '"$TndStage.tnd\tailnet-desk-svc.exe" --manage-service resume-service --expected-hash ${TND_SERVICE_SHA256} --tx-id $TndTxId' $0
          ${EndIf}
        ${EndIf}
        SetOutPath "$PROGRAMFILES64"
        Delete "$TndStage.tnd\tailnet-desk-svc.exe"
        RMDir "$TndStage.tnd"
      ${EndIf}
    ${EndIf}
    Delete "$TndStage"
  ${EndIf}
  Pop $OUTDIR
  ${If} ${FileExists} "$OUTDIR"
    SetOutPath "$OUTDIR"
  ${EndIf}
  Pop $0
!macroend

; Native pre-flight never terminates third-party processes.
!macro TND_PREPARE ACTION
  !insertmacro TND_MANAGE prepare-${ACTION} "--tx-id $TndTxId"
!macroend

!macro TND_INSTALL
  !insertmacro TND_MANAGE install "--tx-id $TndTxId --gui-hash ${TND_GUI_SHA256} $TndOptIn"
  SetOutPath "$INSTDIR"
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
  ; Keep the current directory outside the live app until the transaction
  ; succeeds. A failed first install can then remove its empty directories.
  StrCpy $INSTDIR "$PROGRAMFILES64\TailnetDesk"
  ClearErrors
  SetOutPath "$PROGRAMFILES64"
  ${If} ${Errors}
    SetErrorLevel 45
    Abort "$(tndServiceAccessError)"
  ${EndIf}
  !insertmacro TND_OPTIONS
!macroend

!macro NSIS_HOOK_POSTINSTALL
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
  ; Service removal runs earlier in Section Uninstall before deleting uninstall.exe
  ; and ARP entries so any failure preserves retryability.
  ${If} $UpdateMode != 1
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
    RMDir "$INSTDIR"
    System::Call 'shell32::SHChangeNotify(i 0x08000000, i 0, p 0, p 0)'
  ${EndIf}
!macroend
