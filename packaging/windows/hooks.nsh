; Hooks for Tauri's NSIS installer (src-tauri/tauri.conf.json:
; bundle.windows.nsis.installerHooks): register / remove the Explorer
; "Send with FileSync" verb, and remove the start-at-login entry on
; uninstall. The app owns both registrations (`filesync integrate …`,
; `filesync autostart …`), so the installer and the in-app Settings
; share one implementation.

!macro NSIS_HOOK_POSTINSTALL
  ExecWait '"$INSTDIR\filesync.exe" integrate install'
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  ExecWait '"$INSTDIR\filesync.exe" integrate uninstall'
  ExecWait '"$INSTDIR\filesync.exe" autostart off'
!macroend
