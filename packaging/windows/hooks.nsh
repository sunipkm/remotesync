; Hooks for Tauri's NSIS installer (src-tauri/tauri.conf.json:
; bundle.windows.nsis.installerHooks): register / remove the Explorer
; "Send with RemoteSync" verb, and remove the start-at-login entry on
; uninstall. The app owns both registrations (`remotesync integrate …`,
; `remotesync autostart …`), so the installer and the in-app Settings
; share one implementation.

!macro NSIS_HOOK_POSTINSTALL
  ExecWait '"$INSTDIR\remotesync.exe" integrate install'
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  ExecWait '"$INSTDIR\remotesync.exe" integrate uninstall'
  ExecWait '"$INSTDIR\remotesync.exe" autostart off'
!macroend
