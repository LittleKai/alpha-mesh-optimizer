!define AMO_NSIS_HOOKS_DIR "${__FILEDIR__}"

!macro NSIS_HOOK_PREINSTALL
  InitPluginsDir
  File "/oname=$PLUGINSDIR\bridge-setup.ps1" "${AMO_NSIS_HOOKS_DIR}\bridge-setup.ps1"
  nsExec::Exec '"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -File "$PLUGINSDIR\bridge-setup.ps1" -Action preinstall -InstDir "$INSTDIR"'
  Pop $0
!macroend

!macro NSIS_HOOK_POSTINSTALL
  InitPluginsDir
  File "/oname=$PLUGINSDIR\bridge-setup.ps1" "${AMO_NSIS_HOOKS_DIR}\bridge-setup.ps1"
  nsExec::Exec '"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -File "$PLUGINSDIR\bridge-setup.ps1" -Action postinstall -InstDir "$INSTDIR"'
  Pop $0
!macroend

!macro NSIS_HOOK_PREUNINSTALL
  InitPluginsDir
  File "/oname=$PLUGINSDIR\bridge-setup.ps1" "${AMO_NSIS_HOOKS_DIR}\bridge-setup.ps1"
  nsExec::Exec '"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -File "$PLUGINSDIR\bridge-setup.ps1" -Action preuninstall -InstDir "$INSTDIR"'
  Pop $0
!macroend

!macro NSIS_HOOK_POSTUNINSTALL
  InitPluginsDir
  File "/oname=$PLUGINSDIR\bridge-setup.ps1" "${AMO_NSIS_HOOKS_DIR}\bridge-setup.ps1"
  nsExec::Exec '"$SYSDIR\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -ExecutionPolicy Bypass -WindowStyle Hidden -File "$PLUGINSDIR\bridge-setup.ps1" -Action postuninstall -InstDir "$INSTDIR"'
  Pop $0
!macroend
