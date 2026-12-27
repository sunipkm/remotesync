; The host device's installer (remotesync-host), built by
; scripts/build-host.ps1 with:
;   /DVERSION=<version> /DSOURCE=<folder> /DOUTFILE=<installer>
; SOURCE holds remotesync.exe, icon.ico and display\ (the virtual display
; driver). The program does the rest itself: `remotesync service install`
; creates the device's identity, the service, the firewall rule and the
; PATH entry, and `service uninstall` removes them.
;
; Quiet: /S. For everyone on the computer only, as an administrator.

Unicode true
SetCompressor /SOLID lzma
!include "MUI2.nsh"
!include "LogicLib.nsh"
!include "x64.nsh"

!define UNINSTKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\RemoteSync Host"
; The app's, in an installation for everyone or for this user.
!define APPKEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\RemoteSync"

Name "RemoteSync Host"
OutFile "${OUTFILE}"
RequestExecutionLevel admin
InstallDir "$PROGRAMFILES64\RemoteSync Host"
ShowInstDetails show
ShowUninstDetails show
BrandingText "RemoteSync Host ${VERSION}"

!define MUI_ICON "${SOURCE}\icon.ico"
!define MUI_UNICON "${SOURCE}\icon.ico"
!define MUI_ABORTWARNING
!define MUI_WELCOMEPAGE_TITLE "RemoteSync Host"
!define MUI_WELCOMEPAGE_TEXT "RemoteSync Host permits authorized devices to view and control this computer, the login screen included.$\r$\n$\r$\nIt runs as a Windows service from startup, and has no window."
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_NOAUTOCLOSE
!define MUI_FINISHPAGE_TITLE "RemoteSync Host Is Installed"
!define MUI_FINISHPAGE_TEXT "To enroll this computer, create a key in RemoteSync on another device (Devices, Add a Managed Device).$\r$\n$\r$\nThen open a terminal as administrator, and run:$\r$\n$\r$\nremotesync host login <server> --key <key>"
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

Function .onInit
  ${IfNot} ${RunningX64}
    MessageBox MB_OK|MB_ICONSTOP "RemoteSync Host requires 64-bit Windows." /SD IDOK
    SetErrorLevel 2
    Quit
  ${EndIf}
  SetRegView 64
  ; One RemoteSync per computer: both would claim the service and the
  ; screen.
  ReadRegStr $0 HKLM "${APPKEY}" "UninstallString"
  ${If} $0 == ""
    ReadRegStr $0 HKCU "${APPKEY}" "UninstallString"
  ${EndIf}
  ${If} $0 != ""
    MessageBox MB_OK|MB_ICONSTOP "The RemoteSync app is installed on this computer. RemoteSync Host replaces it: uninstall the app first." /SD IDOK
    SetErrorLevel 2
    Quit
  ${EndIf}
FunctionEnd

Function un.onInit
  SetRegView 64
FunctionEnd

Section
  ; An update: the service stops, and with it the node and any session, as
  ; the program file is in use while they run.
  ${If} ${FileExists} "$INSTDIR\remotesync.exe"
    DetailPrint "Stopping RemoteSync"
    nsExec::ExecToLog '"$INSTDIR\remotesync.exe" service stop'
    Pop $0
    ; A notification of a session's (10 seconds) may still use the file.
    ${For} $1 1 30
      ClearErrors
      Delete "$INSTDIR\remotesync.exe"
      ${IfNot} ${Errors}
        ${Break}
      ${EndIf}
      Sleep 500
    ${Next}
  ${EndIf}
  SetOutPath "$INSTDIR"
  File "${SOURCE}\remotesync.exe"
  File "${SOURCE}\icon.ico"
  SetOutPath "$INSTDIR\display"
  File "${SOURCE}\display\MttVDD.inf"
  File "${SOURCE}\display\MttVDD.dll"
  File "${SOURCE}\display\MttVDD.cat"
  SetOutPath "$INSTDIR"
  WriteUninstaller "$INSTDIR\uninstall.exe"
  WriteRegStr HKLM "${UNINSTKEY}" "DisplayName" "RemoteSync Host"
  WriteRegStr HKLM "${UNINSTKEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKLM "${UNINSTKEY}" "DisplayIcon" "$INSTDIR\icon.ico"
  WriteRegStr HKLM "${UNINSTKEY}" "Publisher" "Sunip K. Mukherjee"
  WriteRegStr HKLM "${UNINSTKEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKLM "${UNINSTKEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKLM "${UNINSTKEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKLM "${UNINSTKEY}" "NoModify" 1
  WriteRegDWORD HKLM "${UNINSTKEY}" "NoRepair" 1

  DetailPrint "Installing the virtual display driver"
  nsExec::ExecToLog '"$INSTDIR\remotesync.exe" virtual-display install "$INSTDIR\display"'
  Pop $0
  ${If} $0 != 0
    DetailPrint "The virtual display was not installed ($0): remote desktop requires a monitor that is turned on"
  ${EndIf}
  DetailPrint "Installing the service"
  nsExec::ExecToLog '"$INSTDIR\remotesync.exe" service install'
  Pop $0
  ${If} $0 != 0
    SetErrorLevel 1
    MessageBox MB_OK|MB_ICONSTOP "The RemoteSync service was not installed. The reason is shown under Show Details, and in $COMMONPROGRAMDATA\RemoteSync\remotesync.log." /SD IDOK
    Abort
  ${EndIf}
SectionEnd

Section "Uninstall"
  nsExec::ExecToLog '"$INSTDIR\remotesync.exe" service uninstall'
  Pop $0
  nsExec::ExecToLog '"$INSTDIR\remotesync.exe" virtual-display uninstall'
  Pop $0
  Delete "$INSTDIR\remotesync.exe"
  Delete "$INSTDIR\icon.ico"
  Delete "$INSTDIR\display\MttVDD.inf"
  Delete "$INSTDIR\display\MttVDD.dll"
  Delete "$INSTDIR\display\MttVDD.cat"
  RMDir "$INSTDIR\display"
  Delete "$INSTDIR\uninstall.exe"
  RMDir "$INSTDIR"
  DeleteRegKey HKLM "${UNINSTKEY}"
SectionEnd
