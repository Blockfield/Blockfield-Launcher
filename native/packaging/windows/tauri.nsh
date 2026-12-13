; Tauri 1.x used the same HKCU product key as native NSIS (case-insensitive).
; Its quoted uninstall registration identifies the install even if another
; setup has since changed the default value under Software\Blockfield.
!define TAURI_UNINSTALL "Software\Microsoft\Windows\CurrentVersion\Uninstall\blockfield-launcher"
Var TauriDir

Function FindTauriInstall
  StrCpy $TauriDir ""
  ReadRegStr $0 HKCU "${TAURI_UNINSTALL}" "DisplayName"
  StrCmp $0 "blockfield-launcher" 0 done
  ReadRegStr $0 HKCU "${TAURI_UNINSTALL}" "DisplayVersion"
  StrCpy $0 $0 2
  StrCmp $0 "1." 0 done
  ReadRegStr $0 HKCU "${TAURI_UNINSTALL}" "MainBinaryName"
  StrCmp $0 "blockfield-launcher.exe" 0 done
  ReadRegStr $0 HKCU "${TAURI_UNINSTALL}" "InstallLocation"
  StrCpy $1 $0 -1 1
  StrCmp $0 '"$1"' 0 done
  StrCmp $1 "" done
  GetFullPathName $0 "$1"
  StrCmp $0 $1 0 done
  ReadRegStr $0 HKCU "${TAURI_UNINSTALL}" "UninstallString"
  StrCmp $0 '"$1\uninstall.exe"' 0 done

  ; Require the matching 1.x launcher/uninstaller pair before retiring files.
  ClearErrors
  GetDLLVersion "$1\blockfield-launcher.exe" $2 $3
  IfErrors done
  GetDLLVersion "$1\uninstall.exe" $4 $5
  IfErrors done
  IntOp $0 $2 >> 16
  StrCmp $0 1 0 done
  StrCmp $2 $4 0 done
  StrCmp $3 $5 0 done
  StrCpy $TauriDir $1
  done:
FunctionEnd
