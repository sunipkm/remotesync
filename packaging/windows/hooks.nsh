; Hooks for Tauri's NSIS installer (src-tauri/tauri.conf.json:
; bundle.windows.nsis.installerHooks). The installer offers RemoteSync for
; everyone on the computer (Program Files, as an administrator) or for one
; user. Installed for everyone, it installs RemoteSync's service (Settings:
; Keep running when logged out); `remotesync service …` does nothing in an
; installation for one user. The app owns its registrations (`remotesync
; integrate …`, `remotesync autostart …`), so the installer and the in-app
; Settings share one implementation.

; Installing over a copy for everyone: the service stops, and the nodes it
; runs with it, as the program file is in use while they run.
!macro NSIS_HOOK_PREINSTALL
  IfFileExists "$INSTDIR\remotesync.exe" 0 +2
    ExecWait '"$INSTDIR\remotesync.exe" service stop'
  ; Installing for everyone: a copy installed for this user alone is
  ; removed first. Two copies share the user's RemoteSync home, and an
  ; earlier build there neither knows a key the service holds nor this
  ; service, so it would make the device a new one.
  ${If} $MultiUser.InstallMode == "AllUsers"
    ReadRegStr $0 HKCU "${UNINSTKEY}" "InstallLocation"
    ${If} $0 != ""
      StrCpy $1 $0 1
      ${If} $1 == '"'
        StrCpy $0 $0 -1 1
      ${EndIf}
      ${If} $0 != $INSTDIR
      ${AndIf} ${FileExists} "$0\uninstall.exe"
        DetailPrint "Removing the copy of ${PRODUCTNAME} installed for this user alone"
        ExecWait '"$0\uninstall.exe" /S _?=$0'
        Delete "$0\uninstall.exe"
        RMDir "$0"
      ${EndIf}
    ${EndIf}
  ${EndIf}
!macroend

; The service installed (or updated to this program) and started again.
; Installed for everyone, the virtual display driver too, disabled until a
; remote desktop session on a computer with no display turned on needs it
; (`remotesync virtual-display`).
!macro NSIS_HOOK_POSTINSTALL
  ExecWait '"$INSTDIR\remotesync.exe" integrate install'
  ${If} $MultiUser.InstallMode == "AllUsers"
    DetailPrint "Installing the virtual display driver"
    nsExec::ExecToLog '"$INSTDIR\remotesync.exe" virtual-display install "$INSTDIR\display"'
    Pop $0
    ${If} $0 != 0
      DetailPrint "The virtual display wasn't installed ($0): remote desktop needs a display turned on"
    ${EndIf}
  ${EndIf}
  ExecWait '"$INSTDIR\remotesync.exe" service install'
!macroend

; Every enrolled user's key goes back to their RemoteSync home, and the
; service is removed. Not when the installer runs the uninstaller over an
; earlier installation (REMOTESYNC_REINSTALL, set by installer.nsi): that
; is an update, which keeps the service, its users and the start at login.
!macro NSIS_HOOK_PREUNINSTALL
  ExecWait '"$INSTDIR\remotesync.exe" integrate uninstall'
  ReadEnvStr $0 REMOTESYNC_REINSTALL
  ${If} $0 != "1"
    ExecWait '"$INSTDIR\remotesync.exe" autostart off'
    ExecWait '"$INSTDIR\remotesync.exe" service uninstall'
    ${If} $MultiUser.InstallMode == "AllUsers"
      nsExec::ExecToLog '"$INSTDIR\remotesync.exe" virtual-display uninstall'
      Pop $0
    ${EndIf}
  ${Else}
    ; The service and its nodes stop while the program is replaced; the
    ; installation starts them again (service install).
    ExecWait '"$INSTDIR\remotesync.exe" service stop'
  ${EndIf}
!macroend
