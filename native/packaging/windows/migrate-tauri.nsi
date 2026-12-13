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
Var TauriTarget
Var MsiTarget

; Read the link at $0 without asking the shell to search for a moved target.
; $3 is the HRESULT, $4 the normalized target, and $6 the arguments.
Function ReadShortcut
  StrCpy $3 -1
  StrCpy $4 ""
  StrCpy $6 ""
  !insertmacro ComHlpr_CreateInProcInstance ${CLSID_ShellLink} ${IID_IShellLink} r1 ""
  ${If} $1 P<> 0
    ${IUnknown::QueryInterface} $1 '("${IID_IPersistFile}",.r2)'
    ${If} $2 P<> 0
      ${IPersistFile::Load} $2 '(r0,0).r3'
      ${If} $3 = 0
        ${IShellLink::GetPath} $1 '(.r4,${NSIS_MAX_STRLEN},0,0).r3'
        ${If} $3 = 0
          ExpandEnvStrings $5 "$4"
          GetFullPathName /SHORT $4 "$5"
          ${IShellLink::GetArguments} $1 '(.r6,${NSIS_MAX_STRLEN}).r3'
        ${EndIf}
      ${EndIf}
      ${IUnknown::Release} $2 ""
    ${EndIf}
    ${IUnknown::Release} $1 ""
  ${EndIf}
FunctionEnd

Function RepairShortcut
  Pop $0
  IfFileExists "$0" 0 done
  Call ReadShortcut
  StrCmp $3 0 0 failed
  StrCmp $4 "" failed
  StrCmp $4 $TauriTarget 0 done

  ; Rebuild the link without the old shell tracking data. Reopen it before
  ; retiring the old target so a failed save cannot strand the shortcut.
  ClearErrors
  CreateShortcut "$0" "$INSTDIR\blockfield-launcher.exe" "$6"
  IfErrors failed
  Call ReadShortcut
  StrCmp $3 0 0 failed
  StrCmp $4 $MsiTarget done
  failed:
    StrCpy $RepairFailed 1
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
  ; MSI directory properties include a trailing backslash.
  StrCpy $1 $0 1 -1
  ${If} $1 == "\"
    StrCpy $0 $0 -1
  ${EndIf}
  GetFullPathName $INSTDIR "$0"
  IfFileExists "$INSTDIR\blockfield-launcher.exe" 0 done
  ; IShellLink returns long names even when the installer registered an
  ; 8.3 parent directory. Normalize all components on both sides, including
  ; the read-back after saving. Keep the original paths for file operations.
  GetFullPathName /SHORT $TauriTarget "$TauriDir\blockfield-launcher.exe"
  GetFullPathName /SHORT $MsiTarget "$INSTDIR\blockfield-launcher.exe"
  StrCmp $TauriTarget "" done
  StrCmp $MsiTarget "" done
  StrCmp $TauriTarget $MsiTarget done
  ; CreateShortcut takes its working directory from $OUTDIR.
  SetOutPath "$INSTDIR"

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
