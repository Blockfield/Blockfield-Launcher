; Standalone NSIS installer for the Blockfield Native (Slint) launcher.
; Supports in-place upgrades over legacy Tauri NSIS installs (same per-user
; install directory, executable name, and uninstall registry key) and
; side-by-side DEV installs via -DDEV_BUILD=1.
Unicode true
ManifestDPIAware true
SetCompressor /SOLID lzma

!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "FileFunc.nsh"
!include "Win\RestartManager.nsh"

!define /ifndef ERROR_MORE_DATA 234

!ifndef VERSION
  !error "VERSION must be defined (e.g. -DVERSION=2.0.1)"
!endif
!ifndef VERSION_QUAD
  !error "VERSION_QUAD must be defined (e.g. -DVERSION_QUAD=2.0.1.0)"
!endif
!ifndef BINARY_PATH
  !error "BINARY_PATH must be defined"
!endif
!ifndef ICON_PATH
  !error "ICON_PATH must be defined"
!endif
!ifndef HEADER_BMP
  !error "HEADER_BMP must be defined"
!endif
!ifndef SIDEBAR_BMP
  !error "SIDEBAR_BMP must be defined"
!endif
!ifndef OUT_FILE
  !error "OUT_FILE must be defined"
!endif
!ifndef DISCORD_APP_ID
  !define DISCORD_APP_ID "1548300877125779456"
!endif

!define MANUFACTURER "Blockfield"
!ifdef DEV_BUILD
  !define PRODUCTNAME "blockfield-launcher-dev"
  !define DISPLAYNAME "Blockfield Launcher DEV"
  !define MAINBINARYNAME "blockfield-launcher-dev"
  !define BUNDLEID "com.blockfield.launcher.dev"
!else
  !define PRODUCTNAME "blockfield-launcher"
  !define DISPLAYNAME "Blockfield Launcher"
  !define MAINBINARYNAME "blockfield-launcher"
  !define BUNDLEID "com.blockfield.launcher"
!endif
!define HOMEPAGE "https://blockfield.pro"
!define COPYRIGHT "Blockfield"
!define UNINSTKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${PRODUCTNAME}"
!define MANUPRODUCTKEY "Software\${MANUFACTURER}\${PRODUCTNAME}"

; Dark theme matching Blockfield branding.
!define MUI_BGCOLOR "070604"
!define MUI_TEXTCOLOR "F3E7D0"
!define MUI_INSTFILESPAGE_COLORS "F3E7D0 11100D"
!define MUI_FORCECLASSICCONTROLS

!define MUI_ICON "${ICON_PATH}"
!define MUI_UNICON "${ICON_PATH}"
!define MUI_HEADERIMAGE
!define MUI_HEADERIMAGE_BITMAP "${HEADER_BMP}"
!define MUI_HEADERIMAGE_UNBITMAP "${HEADER_BMP}"
!define MUI_WELCOMEFINISHPAGE_BITMAP "${SIDEBAR_BMP}"

Var PassiveMode
Var UpdateMode

Name "${DISPLAYNAME}"
BrandingText "${COPYRIGHT}"
OutFile "${OUT_FILE}"
RequestExecutionLevel user
InstallDir "$LOCALAPPDATA\${PRODUCTNAME}"
InstallDirRegKey HKCU "${MANUPRODUCTKEY}" ""

VIProductVersion "${VERSION_QUAD}"
VIAddVersionKey "ProductName" "${DISPLAYNAME}"
VIAddVersionKey "FileDescription" "${DISPLAYNAME}"
VIAddVersionKey "LegalCopyright" "${COPYRIGHT}"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"

; Installer pages
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfPassive
!insertmacro MUI_PAGE_WELCOME

!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfPassive
!insertmacro MUI_PAGE_DIRECTORY

!insertmacro MUI_PAGE_INSTFILES

!define MUI_FINISHPAGE_NOAUTOCLOSE
!define MUI_FINISHPAGE_RUN "$INSTDIR\${MAINBINARYNAME}.exe"
!define MUI_FINISHPAGE_SHOWREADME
!define MUI_FINISHPAGE_SHOWREADME_TEXT "$(CreateDesktopShortcutText)"
!define MUI_FINISHPAGE_SHOWREADME_FUNCTION CreateDesktopShortcut
!define MUI_PAGE_CUSTOMFUNCTION_PRE SkipIfPassive
!insertmacro MUI_PAGE_FINISH

; Uninstaller pages
!define MUI_UNCONFIRMPAGE_TEXT_TOP "$(BlockfieldCleanupHint)"
!define MUI_PAGE_CUSTOMFUNCTION_PRE un.SkipIfPassive
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

; Languages
!insertmacro MUI_LANGUAGE "English"
!insertmacro MUI_LANGUAGE "Russian"
!insertmacro MUI_LANGUAGE "Ukrainian"

LangString CreateDesktopShortcutText ${LANG_ENGLISH} "Create Desktop shortcut"
LangString CreateDesktopShortcutText ${LANG_RUSSIAN} "Создать ярлык на рабочем столе"
LangString CreateDesktopShortcutText ${LANG_UKRAINIAN} "Створити ярлик на робочому столі"

LangString BlockfieldCleanupHint ${LANG_ENGLISH} "Blockfield Launcher and unchanged automatically downloaded game files will be removed. Manually added or modified files, worlds and screenshots are kept."
LangString BlockfieldCleanupHint ${LANG_RUSSIAN} "Будут удалены Blockfield Launcher и неизменённые автоматически загруженные файлы игры. Добавленные или изменённые вручную файлы, миры и скриншоты сохранятся."
LangString BlockfieldCleanupHint ${LANG_UKRAINIAN} "Буде видалено Blockfield Launcher та незмінені автоматично завантажені файли гри. Додані або змінені вручну файли, світи й знімки екрана збережуться."

LangString BlockfieldCleanupFailed ${LANG_ENGLISH} "Safe cleanup could not finish. No unverified files were removed. Close the game and try again; if needed, reinstall the launcher before uninstalling."
LangString BlockfieldCleanupFailed ${LANG_RUSSIAN} "Безопасную очистку не удалось завершить. Файлы без подтверждённого происхождения не удалены. Закройте игру и повторите; при необходимости переустановите лаунчер перед удалением."
LangString BlockfieldCleanupFailed ${LANG_UKRAINIAN} "Не вдалося завершити безпечне очищення. Файли без підтвердженого походження не видалено. Закрийте гру й повторіть; за потреби перевстановіть лаунчер перед видаленням."

LangString AppRunning ${LANG_ENGLISH} "${DISPLAYNAME} is currently running. Close it and try again."
LangString AppRunning ${LANG_RUSSIAN} "${DISPLAYNAME} сейчас запущен. Закройте его и повторите попытку."
LangString AppRunning ${LANG_UKRAINIAN} "${DISPLAYNAME} зараз запущено. Закрийте його та повторіть спробу."

LangString AppRunningOkKill ${LANG_ENGLISH} "${DISPLAYNAME} is currently running. Click OK to close it and continue."
LangString AppRunningOkKill ${LANG_RUSSIAN} "${DISPLAYNAME} сейчас запущен. Нажмите OK, чтобы закрыть его и продолжить."
LangString AppRunningOkKill ${LANG_UKRAINIAN} "${DISPLAYNAME} зараз запущено. Натисніть OK, щоб закрити його та продовжити."

LangString FailedToKillApp ${LANG_ENGLISH} "Could not close ${DISPLAYNAME}. Close it manually and try again."
LangString FailedToKillApp ${LANG_RUSSIAN} "Не удалось закрыть ${DISPLAYNAME}. Закройте его вручную и повторите попытку."
LangString FailedToKillApp ${LANG_UKRAINIAN} "Не вдалося закрити ${DISPLAYNAME}. Закрийте його вручну та повторіть спробу."

Function SkipIfPassive
  ${If} $PassiveMode = 1
    Abort
  ${EndIf}
FunctionEnd

Function un.SkipIfPassive
  ${If} $PassiveMode = 1
    Abort
  ${EndIf}
FunctionEnd

Function CreateDesktopShortcut
  CreateShortcut "$DESKTOP\${DISPLAYNAME}.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
FunctionEnd

Function .onInit
  ClearErrors
  ${GetOptions} $CMDLINE "/P" $R0
  ${IfNot} ${Errors}
    StrCpy $PassiveMode 1
  ${EndIf}

  ClearErrors
  ${GetOptions} $CMDLINE "/UPDATE" $R0
  ${IfNot} ${Errors}
    StrCpy $UpdateMode 1
  ${EndIf}

  !ifndef DEV_BUILD
    ; Legacy Tauri 1.x NSIS installs wrote their install dir under
    ; `Software\you\blockfield-launcher` (Cargo `authors = ["you"]`) and
    ; `Uninstall\blockfield-launcher\InstallLocation`. Preserve a custom
    ; 1.x directory instead of installing 2.x side-by-side in %LOCALAPPDATA%.
    ReadRegStr $R1 HKCU "${MANUPRODUCTKEY}" ""
    ${If} $R1 == ""
    ${AndIf} $INSTDIR == "$LOCALAPPDATA\${PRODUCTNAME}"
      ReadRegStr $R0 HKCU "Software\you\${PRODUCTNAME}" ""
      ${If} $R0 == ""
        ReadRegStr $R0 HKCU "${UNINSTKEY}" "InstallLocation"
        ; Strip surrounding quotes written by Tauri's Uninstall key.
        StrCpy $R2 $R0 1
        ${If} $R2 == '"'
          StrCpy $R0 $R0 "" 1
        ${EndIf}
        StrCpy $R2 $R0 1 -1
        ${If} $R2 == '"'
          StrCpy $R0 $R0 -1
        ${EndIf}
      ${EndIf}
      ${If} $R0 != ""
      ${AndIf} ${FileExists} "$R0\${MAINBINARYNAME}.exe"
        StrCpy $INSTDIR $R0
      ${EndIf}
    ${EndIf}
  !endif
FunctionEnd

Function un.onInit
  ClearErrors
  ${GetOptions} $CMDLINE "/P" $R0
  ${IfNot} ${Errors}
    StrCpy $PassiveMode 1
  ${EndIf}

  ClearErrors
  ${GetOptions} $CMDLINE "/UPDATE" $R0
  ${IfNot} ${Errors}
    StrCpy $UpdateMode 1
  ${EndIf}
FunctionEnd

Function .onInstSuccess
  ; The Tauri updater runs passive/silent updates as
  ; `<setup> /P /UPDATE /R /ARGS <args...>` and exits at once, so the Finish
  ; page never shows: relaunch the new binary here with the passed args.
  ${If} $PassiveMode = 1
  ${OrIf} ${Silent}
    ClearErrors
    ${GetOptions} $CMDLINE "/R" $R0
    ${IfNot} ${Errors}
      ClearErrors
      ${GetOptions} $CMDLINE "/ARGS" $R1
      ${If} ${Errors}
        StrCpy $R1 ""
      ${EndIf}
      ; The installer runs as the current user (RequestExecutionLevel user),
      ; so Exec already relaunches as that user.
      ${If} $R1 != ""
        Exec '"$INSTDIR\${MAINBINARYNAME}.exe" $R1'
      ${Else}
        Exec '"$INSTDIR\${MAINBINARYNAME}.exe"'
      ${EndIf}
    ${EndIf}
  ${EndIf}
FunctionEnd

!macro RegisterScheme SCHEME
  WriteRegStr HKCU "Software\Classes\${SCHEME}" "URL Protocol" ""
  WriteRegStr HKCU "Software\Classes\${SCHEME}" "" "URL:${BUNDLEID} protocol"
  WriteRegStr HKCU "Software\Classes\${SCHEME}\DefaultIcon" "" "$\"$INSTDIR\${MAINBINARYNAME}.exe$\",0"
  WriteRegStr HKCU "Software\Classes\${SCHEME}\shell\open\command" "" "$\"$INSTDIR\${MAINBINARYNAME}.exe$\" $\"%1$\""
!macroend

!macro UnregisterScheme SCHEME
  ReadRegStr $R7 HKCU "Software\Classes\${SCHEME}\shell\open\command" ""
  ${If} $R7 == "$\"$INSTDIR\${MAINBINARYNAME}.exe$\" $\"%1$\""
    DeleteRegKey HKCU "Software\Classes\${SCHEME}"
  ${EndIf}
!macroend

!macro CheckIfAppIsRunning executablePath
  !define UniqueID ${__LINE__}

  ${If} ${FileExists} "${executablePath}"
    !insertmacro RestartManager_StartSession $R0
    ${If} $R0 != ""
      !insertmacro RestartManager_RegisterFile $R0 "${executablePath}"
      ${If} $0 = 0
        System::Call 'RSTRTMGR::RmGetList(i $R0, *i .r1, *i .r2, p 0, *i .r3) i .r0'
        ; ERROR_SUCCESS means no locking processes; ERROR_MORE_DATA means at least one.
        ${If} $0 = ${ERROR_MORE_DATA}
          IfSilent kill_${UniqueID} 0
          ${If} $PassiveMode <> 1
            MessageBox MB_OKCANCEL|MB_ICONEXCLAMATION "$(AppRunningOkKill)" IDOK kill_${UniqueID} IDCANCEL cancel_${UniqueID}
          ${EndIf}
          kill_${UniqueID}:
            System::Call 'RSTRTMGR::RmShutdown(i $R0, i ${RmForceShutdown}, p 0) i .r0'
            ${If} $0 = 0
              Goto app_check_done_${UniqueID}
            ${Else}
              !insertmacro RestartManager_EndSession $R0
              Abort "$(FailedToKillApp)"
            ${EndIf}
          cancel_${UniqueID}:
            !insertmacro RestartManager_EndSession $R0
            Abort "$(AppRunning)"
          app_check_done_${UniqueID}:
        ${EndIf}
      ${EndIf}
      !insertmacro RestartManager_EndSession $R0
    ${EndIf}
  ${EndIf}

  !undef UniqueID
!macroend

Section Install
  SetOutPath "$INSTDIR"
  !insertmacro CheckIfAppIsRunning "$INSTDIR\${MAINBINARYNAME}.exe"
  ; The Tauri updater kills the running app via RestartManager and exits at
  ; once, so the old exe can still be locked for a moment: retry the delete
  ; briefly before writing the new binary.
  ${If} ${FileExists} "$INSTDIR\${MAINBINARYNAME}.exe"
    StrCpy $R9 0
    delete_retry:
      ClearErrors
      Delete "$INSTDIR\${MAINBINARYNAME}.exe"
      ${IfNot} ${Errors}
        Goto delete_done
      ${EndIf}
      IntOp $R9 $R9 + 1
      ${If} $R9 >= 20
        Goto delete_done
      ${EndIf}
      Sleep 250
      Goto delete_retry
    delete_done:
  ${EndIf}
  ClearErrors
  File "/oname=${MAINBINARYNAME}.exe" "${BINARY_PATH}"
  ${If} ${Errors}
    Abort "$(FailedToKillApp)"
  ${EndIf}

  !ifndef DEV_BUILD
    ; Migrate legacy native v2.0.0 NSIS installs (`blockfield-native`) into
    ; `blockfield-launcher` without touching user game data.
    ReadRegStr $R8 HKCU "Software\${MANUFACTURER}\blockfield-native" ""
    ${If} $R8 == ""
      ${If} ${FileExists} "$LOCALAPPDATA\blockfield-native\blockfield-native.exe"
        StrCpy $R8 "$LOCALAPPDATA\blockfield-native"
      ${EndIf}
    ${EndIf}
    ${If} $R8 != ""
      !insertmacro CheckIfAppIsRunning "$R8\blockfield-native.exe"
      Delete "$R8\blockfield-native.exe"
      ${If} $R8 != "$INSTDIR"
        Delete "$R8\uninstall.exe"
        RMDir "$R8"
      ${EndIf}
      DeleteRegKey HKCU "Software\Microsoft\Windows\CurrentVersion\Uninstall\blockfield-native"
      DeleteRegKey HKCU "Software\${MANUFACTURER}\blockfield-native"
    ${EndIf}

    ; Clean up a split Tauri 1.x NSIS install left behind in a custom dir
    ; (e.g. if an earlier 2.0.0-2.0.3 update already wrote %LOCALAPPDATA%).
    ReadRegStr $R8 HKCU "Software\you\${PRODUCTNAME}" ""
    ${If} $R8 != ""
    ${AndIf} $R8 != "$INSTDIR"
    ${AndIf} ${FileExists} "$R8\${MAINBINARYNAME}.exe"
      !insertmacro CheckIfAppIsRunning "$R8\${MAINBINARYNAME}.exe"
      Delete "$R8\${MAINBINARYNAME}.exe"
      Delete "$R8\uninstall.exe"
      RMDir "$R8"
    ${EndIf}
    DeleteRegKey HKCU "Software\you\${PRODUCTNAME}"

    !insertmacro RegisterScheme "blockfield"
    !insertmacro RegisterScheme "discord-${DISCORD_APP_ID}"
  !endif

  WriteUninstaller "$INSTDIR\uninstall.exe"
  WriteRegStr HKCU "${MANUPRODUCTKEY}" "" "$INSTDIR"

  WriteRegStr HKCU "${UNINSTKEY}" "DisplayName" "${DISPLAYNAME}"
  WriteRegStr HKCU "${UNINSTKEY}" "DisplayIcon" "$\"$INSTDIR\${MAINBINARYNAME}.exe$\""
  WriteRegStr HKCU "${UNINSTKEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTKEY}" "Publisher" "${MANUFACTURER}"
  WriteRegStr HKCU "${UNINSTKEY}" "MainBinaryName" "${MAINBINARYNAME}.exe"
  WriteRegStr HKCU "${UNINSTKEY}" "InstallLocation" "$\"$INSTDIR$\""
  WriteRegStr HKCU "${UNINSTKEY}" "UninstallString" "$\"$INSTDIR\uninstall.exe$\""
  WriteRegDWORD HKCU "${UNINSTKEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTKEY}" "NoRepair" 1
  WriteRegStr HKCU "${UNINSTKEY}" "URLInfoAbout" "${HOMEPAGE}"
  WriteRegStr HKCU "${UNINSTKEY}" "URLUpdateInfo" "${HOMEPAGE}"
  WriteRegStr HKCU "${UNINSTKEY}" "HelpLink" "${HOMEPAGE}"

  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0
  WriteRegDWORD HKCU "${UNINSTKEY}" "EstimatedSize" "$0"

  ; Refresh Start Menu shortcut on installs and legacy native migrations; also
  ; refresh an existing Desktop shortcut so migrated installs do not keep
  ; pointing at the removed `blockfield-native.exe`.
  ${If} $UpdateMode <> 1
  ${OrIf} ${FileExists} "$SMPROGRAMS\${DISPLAYNAME}\${DISPLAYNAME}.lnk"
    CreateDirectory "$SMPROGRAMS\${DISPLAYNAME}"
    CreateShortcut "$SMPROGRAMS\${DISPLAYNAME}\${DISPLAYNAME}.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
  ${EndIf}
  ${If} $UpdateMode = 1
    ${If} ${FileExists} "$DESKTOP\${DISPLAYNAME}.lnk"
      Call CreateDesktopShortcut
    ${EndIf}
    ; Refresh legacy Tauri 1.x PRODUCTNAME shortcuts so they cannot keep
    ; pointing at a stale 1.x binary after a directory migration.
    ${If} ${FileExists} "$DESKTOP\${PRODUCTNAME}.lnk"
      CreateShortcut "$DESKTOP\${PRODUCTNAME}.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
    ${EndIf}
    ${If} ${FileExists} "$SMPROGRAMS\${PRODUCTNAME}.lnk"
      CreateShortcut "$SMPROGRAMS\${PRODUCTNAME}.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
    ${EndIf}
    ${If} ${FileExists} "$SMPROGRAMS\${PRODUCTNAME}\${PRODUCTNAME}.lnk"
      CreateShortcut "$SMPROGRAMS\${PRODUCTNAME}\${PRODUCTNAME}.lnk" "$INSTDIR\${MAINBINARYNAME}.exe"
    ${EndIf}
  ${EndIf}

  ${If} $PassiveMode = 1
  ${OrIf} ${Silent}
    ${If} $UpdateMode <> 1
      Call CreateDesktopShortcut
    ${EndIf}
    SetAutoClose true
  ${ElseIf} $UpdateMode = 1
    SetAutoClose true
  ${EndIf}
SectionEnd

Section Uninstall
  !insertmacro CheckIfAppIsRunning "$INSTDIR\${MAINBINARYNAME}.exe"

  ; Skip destructive cleanup during upgrades.
  ${If} $UpdateMode <> 1
    ClearErrors
    ExecWait '"$INSTDIR\${MAINBINARYNAME}.exe" --uninstall-cleanup' $0
    ${If} ${Errors}
    ${OrIf} $0 <> 0
      MessageBox MB_OK|MB_ICONSTOP "$(BlockfieldCleanupFailed)" /SD IDOK
      Abort
    ${EndIf}
  ${EndIf}

  !ifndef DEV_BUILD
    !insertmacro UnregisterScheme "blockfield"
    !insertmacro UnregisterScheme "discord-${DISCORD_APP_ID}"
  !endif

  Delete "$INSTDIR\${MAINBINARYNAME}.exe"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"

  ${If} $UpdateMode <> 1
    Delete "$DESKTOP\${DISPLAYNAME}.lnk"
    Delete "$SMPROGRAMS\${DISPLAYNAME}\${DISPLAYNAME}.lnk"
    RMDir "$SMPROGRAMS\${DISPLAYNAME}"
    ; Legacy Tauri 1.0.31 shortcuts used PRODUCTNAME instead of DISPLAYNAME.
    ${If} ${FileExists} "$DESKTOP\${PRODUCTNAME}.lnk"
      Delete "$DESKTOP\${PRODUCTNAME}.lnk"
    ${EndIf}
    ${If} ${FileExists} "$SMPROGRAMS\${PRODUCTNAME}.lnk"
      Delete "$SMPROGRAMS\${PRODUCTNAME}.lnk"
    ${EndIf}
    ${If} ${FileExists} "$SMPROGRAMS\${PRODUCTNAME}\${PRODUCTNAME}.lnk"
      Delete "$SMPROGRAMS\${PRODUCTNAME}\${PRODUCTNAME}.lnk"
    ${EndIf}
    ${If} ${FileExists} "$SMPROGRAMS\${PRODUCTNAME}"
      RMDir "$SMPROGRAMS\${PRODUCTNAME}"
    ${EndIf}
  ${EndIf}

  DeleteRegKey HKCU "${UNINSTKEY}"
  DeleteRegKey HKCU "${MANUPRODUCTKEY}"

  ${If} $PassiveMode = 1
  ${OrIf} $UpdateMode = 1
    SetAutoClose true
  ${EndIf}
SectionEnd
