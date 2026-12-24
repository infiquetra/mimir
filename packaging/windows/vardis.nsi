; Per-user installer. It asks for no administrator rights, writes only to the
; user's own folders, and never touches saved Vardis data.
Unicode true
SetCompressor /SOLID lzma
!include "MUI2.nsh"
!include "x64.nsh"

!ifndef VERSION | SOURCE | OUTPUT
  !error "VERSION, SOURCE and OUTPUT are required"
!endif
!define KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\Vardis"

Name "Vardis"
OutFile "${OUTPUT}"
RequestExecutionLevel user
InstallDir "$LOCALAPPDATA\Programs\Vardis"
InstallDirRegKey HKCU "${KEY}" "InstallLocation"
BrandingText "Vardis ${VERSION}"
VIProductVersion "${VERSION}.0"
VIAddVersionKey "ProductName" "Vardis"
VIAddVersionKey "FileDescription" "Vardis installer"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "LegalCopyright" "AGPL-3.0"

!define MUI_ICON "${SOURCE}\vardis.ico"
!define MUI_UNICON "${SOURCE}\vardis.ico"
!define MUI_FINISHPAGE_RUN "$INSTDIR\vardis.exe"
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_ICONSTOP "Vardis needs 64-bit Windows." /SD IDOK
    Abort
  ${EndIf}
FunctionEnd

Section "Vardis"
  SetOutPath "$INSTDIR"
  ; Without this, an upgrade over a running copy would report success.
  ClearErrors
  File "${SOURCE}\vardis.exe"
  ${If} ${Errors}
    MessageBox MB_ICONSTOP "Close Vardis, then run this installer again." /SD IDOK
    SetErrorLevel 1
    Abort
  ${EndIf}
  File "${SOURCE}\LICENSE.txt"
  File "${SOURCE}\THIRD-PARTY-LICENSES.txt"
  WriteUninstaller "$INSTDIR\uninstall.exe"
  CreateShortcut "$SMPROGRAMS\Vardis.lnk" "$INSTDIR\vardis.exe"
  WriteRegStr HKCU "${KEY}" "DisplayName" "Vardis"
  WriteRegStr HKCU "${KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${KEY}" "DisplayIcon" "$INSTDIR\vardis.exe"
  WriteRegStr HKCU "${KEY}" "Publisher" "Infiquetra"
  WriteRegStr HKCU "${KEY}" "URLInfoAbout" "https://github.com/infiquetra/mimir"
  WriteRegStr HKCU "${KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "${KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKCU "${KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${KEY}" "NoRepair" 1
SectionEnd

Section "Uninstall"
  ; Name each file. The folder may be one the user already had.
  Delete "$INSTDIR\vardis.exe"
  Delete "$INSTDIR\LICENSE.txt"
  Delete "$INSTDIR\THIRD-PARTY-LICENSES.txt"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
  Delete "$SMPROGRAMS\Vardis.lnk"
  DeleteRegKey HKCU "${KEY}"
SectionEnd
