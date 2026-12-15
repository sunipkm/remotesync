; Hooks for Tauri's NSIS installer (src-tauri/tauri.conf.json:
; bundle.windows.nsis.installerHooks): register / remove the Explorer
; "Send with RemoteSync" verb, and remove the start-at-login entry on
; uninstall, and take the user out of RemoteSync's service (Settings: Keep
; running when signed out; it asks for an administrator then). The app owns
; these registrations (`remotesync integrate …`,
; `remotesync autostart …`), so the installer and the in-app Settings
; share one implementation.

; Installing over a copy whose RemoteSync runs from startup (as a service):
; it quits first, as the program file is in use (the service starts it
; again from the new file).
!macro NSIS_HOOK_PREINSTALL
  IfFileExists "$INSTDIR\remotesync.exe" 0 +2
    ExecWait '"$INSTDIR\remotesync.exe" service stop'
!macroend

!macro NSIS_HOOK_POSTINSTALL
  ExecWait '"$INSTDIR\remotesync.exe" integrate install'
  ExecWait '"$INSTDIR\remotesync.exe" service start'
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  ExecWait '"$INSTDIR\remotesync.exe" integrate uninstall'
  ExecWait '"$INSTDIR\remotesync.exe" autostart off'
  ExecWait '"$INSTDIR\remotesync.exe" service stop'
  ExecWait '"$INSTDIR\remotesync.exe" service leave'
!macroend
