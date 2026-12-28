; Custom maintenance/upgrade page based on Tauri 2.13.1 `pages/reinstall.nsh`.
; NSIS upgrades always run in place. Only explicit same-version removal
; and interactive migration from WiX can start an uninstaller.

; Which radio button was selected the last time the page was shown,
; 1 for the first option and 2 for the second one
Var ReinstallPageCheck

; Text of the page controls
Var ReinstallMessage
Var ReinstallFirstOptionText
Var ReinstallSecondOptionText

; Header subtext shown when upgrading or downgrading
Var ChooseHowToInstallText

; Window handles of the page controls
Var ReinstallDialog
Var ReinstallLabel
Var ReinstallFirstOption
Var ReinstallSecondOption

; State of the first radio button, `${BST_CHECKED}` when the user
; selected the first option and 0 when they selected the second one
Var ReinstallSelection

; Values read while looking for a previous WiX installation
Var WixSearchIndex
Var WixSearchKey
Var WixDisplayName
Var WixPublisher
Var WixUninstallString
Var WixMsiexecOffset

; A version alone does not prove there is an NSIS installation to update.
Var ExistingUninstallKeyValue
Var ExistingUninstallString

; Command used to uninstall the previous installation and its exit code
Var UninstallCommand
Var UninstallExitCode

Function FindWixInstall
  StrCpy $WixUninstallKey ""
  StrCpy $WixSearchIndex 0
  wix_loop:
    EnumRegKey $WixSearchKey HKLM "${WINDOWSUNINSTKEY}" $WixSearchIndex
    StrCmp $WixSearchKey "" wix_loop_done ; Exit loop if there is no more keys to loop on
    IntOp $WixSearchIndex $WixSearchIndex + 1
    ReadRegStr $WixDisplayName HKLM "${WINDOWSUNINSTKEY}\$WixSearchKey" "DisplayName"
    ReadRegStr $WixPublisher HKLM "${WINDOWSUNINSTKEY}\$WixSearchKey" "Publisher"
    StrCmp $WixDisplayName "${PRODUCTNAME}" 0 wix_loop
    StrCmp $WixPublisher "${MANUFACTURER}" 0 wix_loop
    ; Our own NSIS entry can precede a matching MSI in the enumeration.
    ReadRegDWORD $0 HKLM "${WINDOWSUNINSTKEY}\$WixSearchKey" "WindowsInstaller"
    ${If} $0 != 1
      ReadRegStr $WixUninstallString HKLM "${WINDOWSUNINSTKEY}\$WixSearchKey" "UninstallString"
      ${StrCase} $WixUninstallString $WixUninstallString "L"
      ${StrLoc} $WixMsiexecOffset $WixUninstallString "msiexec" ">"
      StrCmp $WixMsiexecOffset 0 0 wix_loop
    ${EndIf}
    StrCpy $WixUninstallKey "${WINDOWSUNINSTKEY}\$WixSearchKey"
  wix_loop_done:
FunctionEnd

; One decision for the downgrade gate, the maintenance button and consent,
; including when the user goes Back. Never infer consent from an empty version.
Function DetectPreviousInstall
  SetRegView 64
  StrCpy $TndAutoUpgrade 0
  ReadRegStr $ExistingUninstallKeyValue SHCTX "${UNINSTKEY}" ""
  ReadRegStr $ExistingUninstallString SHCTX "${UNINSTKEY}" "UninstallString"
  ReadRegStr $ExistingVersion SHCTX "${UNINSTKEY}" "DisplayVersion"
  StrCpy $VersionCompareResult 1
  ${If} $ExistingVersion != ""
    nsis_tauri_utils::SemverCompare "${VERSION}" $ExistingVersion
    Pop $VersionCompareResult
  ${EndIf}

  Call FindWixInstall
  ${If} $WixUninstallKey != ""
    ; MSI versions can have a fourth numeric field. A newer NSIS version
    ; must still block setup if both registrations are present.
    ${If} $VersionCompareResult <> -1
      ReadRegStr $ExistingVersion HKLM "$WixUninstallKey" "DisplayVersion"
      ${If} $ExistingVersion != ""
        ${VersionCompare} "${VERSION}" "$ExistingVersion" $VersionCompareResult
        ${IfThen} $VersionCompareResult = 2 ${|} StrCpy $VersionCompareResult -1 ${|}
      ${EndIf}
    ${EndIf}
  ${ElseIf} $VersionCompareResult = 1
  ${AndIf} $ExistingVersion != ""
  ${AndIf} "$ExistingUninstallKeyValue$ExistingUninstallString" != ""
    StrCpy $TndAutoUpgrade 1
  ${EndIf}
FunctionEnd

Function PageReinstall
  ${If} $PassiveMode = 1
  ${OrIf} "$WixUninstallKey$ExistingUninstallKeyValue$ExistingUninstallString" == ""
    Abort
  ${EndIf}

  StrCpy $ChooseHowToInstallText "$(chooseHowToInstall)"
  ${IfThen} $ChooseHowToInstallText == "" ${|} StrCpy $ChooseHowToInstallText "$(choowHowToInstall)" ${|}

  ${If} $WixUninstallKey != ""
    StrCpy $ReinstallMessage "$(tndMsiMigration)"
    !insertmacro MUI_HEADER_TEXT "$(alreadyInstalled)" "${PRODUCTNAME} ${VERSION}"
  ${ElseIf} $VersionCompareResult = 0
  ${AndIf} $UpdateMode <> 1
    StrCpy $ReinstallMessage "$(alreadyInstalledLong)"
    StrCpy $ReinstallFirstOptionText "$(addOrReinstall)"
    StrCpy $ReinstallSecondOptionText "$(uninstallApp)"
    !insertmacro MUI_HEADER_TEXT "$(alreadyInstalled)" "$(chooseMaintenanceOption)"
  ; No destructive choice before the native prepare/install transaction.
  ${ElseIf} $VersionCompareResult = 1
  ${OrIf} $UpdateMode = 1
    StrCpy $ReinstallMessage "$(olderOrUnknownVersionInstalled)"
    !insertmacro MUI_HEADER_TEXT "$(alreadyInstalled)" "${PRODUCTNAME} ${VERSION}"
  ; Downgrading
  ${ElseIf} $VersionCompareResult = -1
    StrCpy $ReinstallMessage "$(newerVersionInstalled)"
    StrCpy $ReinstallFirstOptionText "$(uninstallBeforeInstalling)"
    !if "${ALLOWDOWNGRADES}" == "true"
      StrCpy $ReinstallSecondOptionText "$(dontUninstall)"
    !else
      StrCpy $ReinstallSecondOptionText "$(dontUninstallDowngrade)"
    !endif
    !insertmacro MUI_HEADER_TEXT "$(alreadyInstalled)" "$ChooseHowToInstallText"
  ${Else}
    Abort
  ${EndIf}

  nsDialogs::Create 1018
  Pop $ReinstallDialog
  ${If} $ReinstallDialog == error
    SetErrorLevel 2
    Quit
  ${EndIf}
  ${IfThen} $(^RTL) = 1 ${|} nsDialogs::SetRTL $(^RTL) ${|}
  ${NSD_CreateLabel} 0 0 100% 42u $ReinstallMessage
  Pop $ReinstallLabel

  ; The consent page sets Install on this same window. Reset it on Back.
  GetDlgItem $0 $HWNDPARENT 1
  ${If} $TndAutoUpgrade == 1
  ${OrIf} $UpdateMode == 1
    SendMessage $0 ${WM_SETTEXT} 0 "STR:$(^InstallBtn)"
  ${Else}
    SendMessage $0 ${WM_SETTEXT} 0 "STR:$(^NextBtn)"
  ${EndIf}
  ${If} $VersionCompareResult = 1
  ${OrIf} $WixUninstallKey != ""
  ${OrIf} $UpdateMode = 1
    ${NSD_SetFocus} $0
    nsDialogs::Show
    Return
  ${EndIf}

  ${NSD_CreateRadioButton} 30u 50u -30u 8u $ReinstallFirstOptionText
  Pop $ReinstallFirstOption
  ${NSD_OnClick} $ReinstallFirstOption PageReinstallUpdateSelection

  ${NSD_CreateRadioButton} 30u 70u -30u 8u $ReinstallSecondOptionText
  Pop $ReinstallSecondOption
  !if "${ALLOWDOWNGRADES}" == "false"
    ${IfThen} $VersionCompareResult = -1 ${|} EnableWindow $ReinstallSecondOption 0 ${|}
  !endif
  ${NSD_OnClick} $ReinstallSecondOption PageReinstallUpdateSelection

  ${If} $ReinstallPageCheck <> 2
    SendMessage $ReinstallFirstOption ${BM_SETCHECK} ${BST_CHECKED} 0
  ${Else}
    SendMessage $ReinstallSecondOption ${BM_SETCHECK} ${BST_CHECKED} 0
  ${EndIf}

  ${NSD_SetFocus} $ReinstallFirstOption
  nsDialogs::Show
FunctionEnd

Function PageReinstallUpdateSelection
  ${NSD_GetState} $ReinstallFirstOption $ReinstallSelection
  ${If} $ReinstallSelection == ${BST_CHECKED}
    StrCpy $ReinstallPageCheck 1
  ${Else}
    StrCpy $ReinstallPageCheck 2
  ${EndIf}
FunctionEnd

Function PageLeaveReinstall
  ; No radio buttons on update or migration pages. WiX removal is deferred
  ; until the user chooses Install on the final consent page.
  ${If} $WixUninstallKey != ""
  ${OrIf} $UpdateMode = 1
  ${OrIf} $PassiveMode = 1
  ${OrIf} $VersionCompareResult <> 0
    Return
  ${EndIf}
  ${NSD_GetState} $ReinstallSecondOption $ReinstallSelection
  ${If} $ReinstallSelection = ${BST_CHECKED}
    Call RunMaintenanceUninstaller
    ; Explicit removal must never continue into a reinstall.
    !insertmacro TND_TX_UNLOCK
    SetErrorLevel 0
    Quit
  ${EndIf}
FunctionEnd

Function RunMaintenanceUninstaller
  ClearErrors
  SetOutPath "$PROGRAMFILES64"
  IfErrors uninstall_failed
  ${If} $WixUninstallKey != ""
    ; Use the registered product code, not an arbitrary command from ARP.
    StrCpy $UninstallCommand '"$SYSDIR\msiexec.exe" /x "$WixSearchKey" /norestart'
  ${Else}
    Call GetPreviousInstallLocation
    ${If} $PreviousInstallDir != "$PROGRAMFILES64\${PRODUCTNAME}"
      Goto uninstall_failed
    ${EndIf}
    ; A pending journal may need to restore or delete the live uninstall.exe.
    ; Run our embedded same-version uninstaller from a protected sibling path.
    ClearErrors
    GetTempFileName $TndStage "$PROGRAMFILES64"
    IfErrors uninstall_failed
    ${If} ${FileExists} "$TndStage.exe"
      Delete "$TndStage"
      Goto uninstall_failed
    ${EndIf}
    ClearErrors
    WriteUninstaller "$TndStage.exe"
    ${If} ${Errors}
    ${OrIfNot} ${FileExists} "$TndStage.exe"
      Delete "$TndStage.exe"
      Delete "$TndStage"
      Goto uninstall_failed
    ${EndIf}
    ; _?= must be last and unquoted: wait for the real UI, not a relauncher.
    StrCpy $UninstallCommand '"$TndStage.exe" _?=$PreviousInstallDir'
  ${EndIf}

  HideWindow
  !insertmacro TND_TX_UNLOCK
  ClearErrors
  ExecWait '$UninstallCommand' $UninstallExitCode
  ${IfThen} ${Errors} ${|} StrCpy $UninstallExitCode 2 ${|}
  ${If} $WixUninstallKey == ""
    Delete "$TndStage.exe"
    Delete "$TndStage"
  ${EndIf}
  BringToFront
  !insertmacro TND_TX_LOCK

  ${If} $UninstallExitCode = 1
  ${OrIf} $UninstallExitCode = 1602
    Abort
  ${EndIf}
  ${If} $UninstallExitCode <> 0
  ${OrIf} ${FileExists} "$PROGRAMFILES64\${PRODUCTNAME}\${MAINBINARYNAME}.exe"
    Goto uninstall_failed
  ${EndIf}
  ${If} $WixUninstallKey != ""
    ReadRegStr $0 HKLM "$WixUninstallKey" "DisplayName"
    ${If} $0 != ""
      Goto uninstall_failed
    ${EndIf}
  ${EndIf}
  Return

  uninstall_failed:
    MessageBox MB_OK|MB_ICONEXCLAMATION "$(unableToUninstall)"
    Abort
FunctionEnd
