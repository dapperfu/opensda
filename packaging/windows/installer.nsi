; Self-extracting installer of opensda-server, opensda and opensda-gui, built by
; build-installer.sh (`make win`), which defines VERSION, BUILD, BIN_DIR, ROOT
; and OUT.
;
; The target is the e200 toolchain's own folder. Everything is added beside the
; other tools there, and the uninstaller names each file it removes: neither may
; ever delete a folder with something else in it.
;
; Silent install: <file>.exe /S [/D=C:\some\folder]

Unicode true
SetCompressor /SOLID lzma
ManifestDPIAware true
!include LogicLib.nsh
!include MUI2.nsh

!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\opensda"
!define SHORTCUT "$SMPROGRAMS\OpenSDA Flasher.lnk"

Name "opensda ${VERSION}"
OutFile "${OUT}"
InstallDir "C:\e200-toolchain"
; Folders below C:\ are writable without elevation by default.
RequestExecutionLevel user

VIProductVersion "${VERSION}.0"
VIAddVersionKey ProductName "opensda"
VIAddVersionKey ProductVersion "${BUILD}"
VIAddVersionKey FileVersion "${VERSION}"
VIAddVersionKey FileDescription "opensda installer"
VIAddVersionKey LegalCopyright "MIT License"

!define MUI_FINISHPAGE_RUN "$INSTDIR\bin\opensda-gui.exe"
!define MUI_FINISHPAGE_RUN_TEXT "Start OpenSDA Flasher"
; The readme box of the finish page, used for the driver instead.
!define MUI_FINISHPAGE_SHOWREADME
!define MUI_FINISHPAGE_SHOWREADME_TEXT "Set up the USB driver of the connected probe (needed once per probe, asks for administrator rights)"
!define MUI_FINISHPAGE_SHOWREADME_NOTCHECKED
!define MUI_FINISHPAGE_SHOWREADME_FUNCTION BindDriver
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

Function BindDriver
  ; Waits, so that the flasher starts with the driver in place.
  ExecWait `"$WINDIR\System32\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -ExecutionPolicy Bypass -Command "& '$INSTDIR\share\opensda\install-driver.ps1'; Read-Host 'Press Enter to close'"`
FunctionEnd

!macro EachProgram ACTION FOLDER
  !insertmacro ${ACTION} "${FOLDER}" "opensda-server.exe"
  !insertmacro ${ACTION} "${FOLDER}" "opensda.exe"
  !insertmacro ${ACTION} "${FOLDER}" "opensda-gui.exe"
!macroend

; Change nothing while a program is running: Windows locks it, so an upgrade
; would replace only some of them. The user closes them, because stopping one
; could interrupt a flash.
!macro RequireFree FOLDER FILE
  ${Do}
    ${IfNot} ${FileExists} "${FOLDER}\${FILE}"
      ${ExitDo}
    ${EndIf}
    ClearErrors
    FileOpen $1 "${FOLDER}\${FILE}" a
    ${IfNot} ${Errors}
      FileClose $1
      ${ExitDo}
    ${EndIf}
    ${If} ${Cmd} `MessageBox MB_RETRYCANCEL|MB_ICONEXCLAMATION "${FILE} is running, or cannot be written.$\r$\n$\r$\nLet any flash finish, close OpenSDA Flasher and end debug sessions, then choose Retry." /SD IDCANCEL IDCANCEL`
      SetErrorLevel 2
      Abort "${FOLDER}\${FILE} is in use. Nothing was changed."
    ${EndIf}
  ${Loop}
!macroend

!macro Pack FOLDER FILE
  File "${FOLDER}\${FILE}"
!macroend

!macro Remove FOLDER FILE
  Delete "${FOLDER}\${FILE}"
!macroend

Section "Install"
  !insertmacro EachProgram RequireFree "$INSTDIR\bin"
  ClearErrors
  SetOutPath "$INSTDIR\bin"
  !insertmacro EachProgram Pack "${BIN_DIR}"
  SetOutPath "$INSTDIR\share\opensda"
  File "${ROOT}\README.md"
  File "${ROOT}\LICENSE"
  File "${ROOT}\packaging\windows\install-driver.ps1"
  WriteUninstaller "$INSTDIR\share\opensda\uninstall.exe"
  ${If} ${Errors}
    SetErrorLevel 2
    Abort "Could not write to $INSTDIR. Check the permissions of the folder and try again."
  ${EndIf}

  SetOutPath "$INSTDIR\bin"
  CreateShortcut "${SHORTCUT}" "$INSTDIR\bin\opensda-gui.exe"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "opensda"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "Comments" "${BUILD}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\bin\opensda-gui.exe"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\share\opensda\uninstall.exe"'
  WriteRegStr HKCU "${UNINSTALL_KEY}" "QuietUninstallString" '"$INSTDIR\share\opensda\uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1
SectionEnd

; Leaves the probe's driver and the user's flash history in place.
Section "Uninstall"
  ; The uninstaller is in share\opensda; go up to the install folder.
  GetFullPathName $0 "$INSTDIR\..\.."
  !insertmacro EachProgram RequireFree "$0\bin"
  SetOutPath "$TEMP"
  !insertmacro EachProgram Remove "$0\bin"
  Delete "$0\share\opensda\README.md"
  Delete "$0\share\opensda\LICENSE"
  Delete "$0\share\opensda\install-driver.ps1"
  Delete "$0\share\opensda\uninstall.exe"
  ; RMDir without /r removes a folder only when it is empty.
  RMDir "$0\share\opensda"
  RMDir "$0\share"
  RMDir "$0\bin"
  RMDir "$0"
  Delete "${SHORTCUT}"
  DeleteRegKey HKCU "${UNINSTALL_KEY}"
SectionEnd
