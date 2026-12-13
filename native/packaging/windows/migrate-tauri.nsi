; Run in the installing user's context after MSI commit. An older updater
; can select the generic Windows (MSI) target from a per-user NSIS install.
Unicode true
RequestExecutionLevel user
SilentInstall silent
Name "Blockfield Launcher"
OutFile "${OUT_FILE}"

!include "LogicLib.nsh"
!include "Win\COM.nsh"
!include "tauri.nsh"
Var RepairFailed

; Only change links still targeting the verified Tauri executable. Preserve
; arguments, the AppUserModelID, and the user's choice of shortcut locations.
Function RepairShortcut
  Pop $0
  IfFileExists "$0" 0 done
  StrCpy $3 -1
  !insertmacro ComHlpr_CreateInProcInstance ${CLSID_ShellLink} ${IID_IShellLink} r1 ""
  ${If} $1 P<> 0
    ${IUnknown::QueryInterface} $1 '("${IID_IPersistFile}",.r2)'
    ${If} $2 P<> 0
      ${IPersistFile::Load} $2 '(r0,0).r3'
      ${If} $3 = 0
        ${IShellLink::GetPath} $1 '(.r4,${NSIS_MAX_STRLEN},0,0).r3'
        ${If} $3 = 0
        ${AndIf} $4 == "$TauriDir\blockfield-launcher.exe"
          ${IShellLink::SetPath} $1 '("$INSTDIR\blockfield-launcher.exe").r3'
          ${If} $3 = 0
            ${IShellLink::SetWorkingDirectory} $1 '("$INSTDIR")'
            ${IShellLink::SetIconLocation} $1 '("$INSTDIR\blockfield-launcher.exe",0)'
            ${IPersistFile::Save} $2 '(r0,1).r3'
          ${EndIf}
        ${EndIf}
      ${EndIf}
      ${IUnknown::Release} $2 ""
    ${EndIf}
    ${IUnknown::Release} $1 ""
  ${EndIf}
  ; If a link could not be read or saved, keep its target and registration.
  ${If} $3 != 0
    StrCpy $RepairFailed 1
  ${EndIf}
  done:
FunctionEnd

!macro RemoveOldScheme scheme
  ReadRegStr $0 HKCU "Software\Classes\${scheme}\shell\open\command" ""
  ${If} $0 == '"$TauriDir\blockfield-launcher.exe" "%1"'
    DeleteRegKey HKCU "Software\Classes\${scheme}"
  ${EndIf}
!macroend

Section
  Call FindTauriInstall
  StrCmp $TauriDir "" done
  SetRegView 64
  ReadRegStr $0 HKLM "Software\Blockfield\blockfield-launcher" "InstallDir"
  SetRegView 32
  StrCmp $0 "" done
  GetFullPathName $INSTDIR "$0"
  StrCmp $INSTDIR $TauriDir done
  IfFileExists "$INSTDIR\blockfield-launcher.exe" 0 done

  Push "$DESKTOP\blockfield-launcher.lnk"
  Call RepairShortcut
  Push "$SMPROGRAMS\blockfield-launcher.lnk"
  Call RepairShortcut
  Push "$SMPROGRAMS\blockfield-launcher\blockfield-launcher.lnk"
  Call RepairShortcut
  Push "$APPDATA\Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar\blockfield-launcher.lnk"
  Call RepairShortcut
  StrCmp $RepairFailed 1 done

  ; Never run the user-supplied uninstall command or trigger game cleanup.
  ; Remove only files owned by this version, leaving other content intact.
  ClearErrors
  Delete "$TauriDir\blockfield-launcher.exe"
  IfErrors done
  Delete "$TauriDir\uninstall.exe"
  RMDir "$TauriDir"
  DeleteRegKey HKCU "${TAURI_UNINSTALL}"
  ReadRegStr $0 HKCU "Software\Blockfield\blockfield-launcher" ""
  ${If} $0 == $TauriDir
    DeleteRegValue HKCU "Software\Blockfield\blockfield-launcher" ""
  ${EndIf}
  !insertmacro RemoveOldScheme "blockfield"
  !insertmacro RemoveOldScheme "discord-${DISCORD_APP_ID}"
  done:
SectionEnd
