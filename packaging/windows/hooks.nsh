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
!macroend

; The service installed (or updated to this program) and started again.
!macro NSIS_HOOK_POSTINSTALL
  ExecWait '"$INSTDIR\remotesync.exe" integrate install'
  ExecWait '"$INSTDIR\remotesync.exe" service install'
!macroend

; Every enrolled user's key goes back to their RemoteSync home, and the
; service is removed.
!macro NSIS_HOOK_PREUNINSTALL
  ExecWait '"$INSTDIR\remotesync.exe" integrate uninstall'
  ExecWait '"$INSTDIR\remotesync.exe" autostart off'
  ExecWait '"$INSTDIR\remotesync.exe" service uninstall'
!macroend
