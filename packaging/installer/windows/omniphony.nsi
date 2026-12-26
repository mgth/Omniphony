; Omniphony for Windows: the player (mpv-omniphony), Studio with its renderer,
; and the engine library, from one release. Design: docs/installer.md.
;
;   makensis -DTAG=v0.7.0 -DSTAGE=<dir> -DOUTFILE=<setup.exe> omniphony.nsi
;
; STAGE holds player/ (the player zip's files) and studio/ (the Studio
; archive's tree), plus install-files.nsh and uninstall-files.nsh, the two file
; lists build.sh writes from them.
;
; Per user by default, no elevation: files under %LOCALAPPDATA%\Programs\Omniphony,
; the engine in %LOCALAPPDATA%\omniphony\lib where the player, Studio and
; orender look before their own copy. No config file is written.
;
; Switches (after /S for a silent run):
;   /STARTUP          start the renderer when the user logs on (the unchecked
;                     component of the wizard)
;   /ALLUSERS         per machine, under %ProgramFiles%\Omniphony. The wizard
;                     does not offer it; started with it, it elevates through
;                     UAC. A silent run must already be elevated (exit code 2
;                     otherwise).
;   /SERVICE          with /ALLUSERS: install the renderer as a Windows
;   /SERVICE=auto     service, started on demand, or at boot with =auto.
;                     A service that is already there (an upgrade) is kept
;                     without the switch, with its start type and its
;                     arguments, moved to its own account, and pointed at
;                     this install's orender.exe.
;                     Not offered by the wizard: audio output from session 0
;                     is untested (docs/installer.md, step 6).
;   /D=<dir>          the install directory (last on the line, no quotes)

Unicode true
!include MUI2.nsh
!include LogicLib.nsh
!include FileFunc.nsh
!include Sections.nsh
!include WordFunc.nsh

!ifndef TAG
  !error "pass -DTAG=<release tag>"
!endif
!ifndef STAGE
  !error "pass -DSTAGE=<staged tree>"
!endif
!ifndef OUTFILE
  !error "pass -DOUTFILE=<installer path>"
!endif

!define PRODUCT "Omniphony"
!define UNINST_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\Omniphony"
!define SERVICE_NAME "omniphony-renderer"
; The service's own virtual account, and the only privileges its token keeps
; (`sc privs`): see the "Renderer service" section. The same as Studio's
; "Install service" (windows_service_account in the Studio core).
!define SERVICE_ACCOUNT "NT SERVICE\${SERVICE_NAME}"
!define SERVICE_PRIVILEGES "SeChangeNotifyPrivilege/SeCreateGlobalPrivilege"
; The command line Studio gives the renderer it starts and the service it
; installs (orender_render_args in the Studio core), with Studio's defaults.
!define RENDER_ARGS "render \\.\pipe\orender.input --continuous --enable-vbap --osc --osc-host 127.0.0.1 --osc-port 9000 --osc-rx-port 9000 --osc-yield"
!define STARTUP_LINK "Omniphony Renderer.lnk"

Name "${PRODUCT} ${TAG}"
OutFile "${OUTFILE}"
RequestExecutionLevel user
SetCompressor /SOLID lzma
ManifestDPIAware true
ShowInstDetails show
ShowUninstDetails show

Var Machine        ; "1" per machine (/ALLUSERS), "" per user
Var Service        ; "", "demand" or "auto" (/SERVICE, per machine only)
Var EngineDir      ; the per-user engine folder of the installing account
Var ConfigDir      ; %ProgramData%\omniphony
Var BridgeReport   ; what the last page says about the decoder bridge
Var WasRunning     ; "1" when the service was stopped for an upgrade
Var HeldStart      ; the start type of a service held to demand for the upgrade

; ── Pages ────────────────────────────────────────────────────────────────────
!define MUI_ABORTWARNING
!define MUI_COMPONENTSPAGE_NODESC
!insertmacro MUI_PAGE_WELCOME
!insertmacro MUI_PAGE_LICENSE "${STAGE}/studio/LICENSE"
!insertmacro MUI_PAGE_COMPONENTS
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!define MUI_FINISHPAGE_TITLE "Omniphony ${TAG} is installed"
!define MUI_FINISHPAGE_TEXT "$BridgeReport"
!define MUI_FINISHPAGE_LINK "Install page: from nothing to a film playing"
!define MUI_FINISHPAGE_LINK_LOCATION "https://github.com/mgth/Omniphony/blob/main/docs/install/windows.md"
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

; ── Shared by the installer and the uninstaller ──────────────────────────────

; Ends a silent run with a message on the log and a non-zero exit code; a
; wizard shows the message.
; A service held to start by hand for the upgrade (HeldStart) stays so
; after a failure, never back on LocalSystem over half-replaced files: the
; message says so, and how to get its start type back.
!macro Fail MESSAGE
  StrCpy $R9 "${MESSAGE}"
  ${If} $HeldStart != ""
    StrCpy $R9 "$R9 The renderer service (${SERVICE_NAME}) was set to start by hand for the upgrade and stays so until an upgrade completes: running this installer again restores its start type ($HeldStart)."
  ${EndIf}
  DetailPrint "$R9"
  IfSilent +2
    MessageBox MB_OK|MB_ICONSTOP "$R9"
  SetErrorLevel 2
  Abort "$R9"
!macroend

; The config directory is granted to every user (and to the service): never
; through a junction or a symbolic link someone put at its name, which would
; carry the grant to wherever it points (`%ProgramData%` lets any user create
; a folder there). Checked before each grant.
!macro RefuseReparseConfigDir
  System::Call 'kernel32::GetFileAttributesW(w "$ConfigDir") i .R9'
  ${If} $R9 != -1
    IntOp $R9 $R9 & 0x400
    ${If} $R9 != 0
      !insertmacro Fail "$ConfigDir is a link (a junction or a symbolic link), not a folder: nothing is granted through it. Remove it, then run this again."
    ${EndIf}
  ${EndIf}
!macroend

; Per machine needs an administrator. A wizard asks once, through UAC, and
; waits for the elevated copy; a silent run is refused instead, since it could
; neither answer the prompt nor hand back that copy's exit code. TARGET is the
; program to start again: the uninstaller runs from a temporary copy, which
; cannot be started a second time.
!macro ElevateIfMachine TARGET KEEP_DIR
  ${If} $Machine == "1"
    UserInfo::GetAccountType
    Pop $0
    ${If} $0 != "Admin"
      ${If} ${Silent}
        SetErrorLevel 2
        Quit
      ${EndIf}
      ${GetParameters} $1
      ; NSIS has already taken /D= off the command line.
      ${If} "${KEEP_DIR}" == "1"
      ${AndIf} $INSTDIR != ""
        StrCpy $1 "$1 /D=$INSTDIR"
      ${EndIf}
      ExecShellWait "runas" "${TARGET}" "$1"
      Quit
    ${EndIf}
  ${EndIf}
!macroend

!macro Folders
  ; A 32-bit installer of 64-bit programs: the registry's 64-bit view, where
  ; %ProgramFiles% installs are looked for.
  SetRegView 64
  SetShellVarContext current
  StrCpy $EngineDir "$LOCALAPPDATA\omniphony\lib"
  ReadEnvStr $ConfigDir ProgramData
  StrCpy $ConfigDir "$ConfigDir\omniphony"
  ${If} $Machine == "1"
    SetShellVarContext all
  ${EndIf}
!macroend

; The renderer service: "" when there is none, "stopped", or "active" while it
; runs, starts or stops. A stopping service still holds orender.exe. Asked of
; the service manager itself rather than read from the text sc.exe prints.
!macro ServiceState RESULT
  StrCpy ${RESULT} ""
  ; SC_MANAGER_CONNECT, then SERVICE_QUERY_STATUS: both open to a plain user.
  System::Call 'advapi32::OpenSCManagerW(p 0, p 0, i 0x0001) p .R0'
  ${If} $R0 P<> 0
    System::Call 'advapi32::OpenServiceW(p R0, w "${SERVICE_NAME}", i 0x0004) p .R1'
    ${If} $R1 P<> 0
      StrCpy ${RESULT} "active"
      ; SERVICE_STATUS, seven DWORDs: dwCurrentState is the second,
      ; SERVICE_STOPPED is 1.
      System::Call '*(i 0, i 0, i 0, i 0, i 0, i 0, i 0) p .R7'
      System::Call 'advapi32::QueryServiceStatus(p R1, p R7) i .R8'
      System::Call '*$R7(i, i .R2)'
      System::Free $R7
      ${If} $R8 != 0
      ${AndIf} $R2 == 1
        StrCpy ${RESULT} "stopped"
      ${EndIf}
      System::Call 'advapi32::CloseServiceHandle(p R1)'
    ${EndIf}
    System::Call 'advapi32::CloseServiceHandle(p R0)'
  ${EndIf}
!macroend

; Stop the service and wait until it has stopped: orender answers the stop
; request at once and takes up to its 30 s to end. OK is "1" once it is
; stopped, "" when it could not be (no rights to stop it, or it never ended).
!macro StopService OK
  StrCpy ${OK} ""
  nsExec::ExecToLog 'sc.exe stop ${SERVICE_NAME}'
  Pop $R6
  StrCpy $R3 0
  ${Do}
    !insertmacro ServiceState $R4
    ${If} $R4 != "active"
      StrCpy ${OK} "1"
      ${ExitDo}
    ${EndIf}
    ; Refused (a per-user run cannot stop a service): waiting changes nothing.
    ${If} $R6 != 0
    ${AndIf} $R3 >= 4
      ${ExitDo}
    ${EndIf}
    ${If} $R3 > 80
      ${ExitDo}
    ${EndIf}
    Sleep 500
    IntOp $R3 $R3 + 1
  ${Loop}
!macroend

; Start the service and wait until it runs: `sc start` returns as soon as the
; request is taken, while the service is still starting or already failing.
; OK is "1" once the service manager reports it running, "" when the start
; was refused, when the service fell back to stopped, or when it is still
; starting after the time it asked for itself: the wait hint it gives the
; service manager with START_PENDING (120 s for orender, which loads its
; VBAP tables first) plus 10 s, never less than 30 s nor more than 5 min.
!macro StartService OK
  StrCpy ${OK} ""
  nsExec::ExecToLog 'sc.exe start ${SERVICE_NAME}'
  Pop $R6
  ${If} $R6 == 0
    StrCpy $R3 0
    ; $R5: how many half seconds to wait, raised to the service's own hint.
    StrCpy $R5 60
    ${Do}
      ; dwCurrentState, as in ServiceState: 4 is SERVICE_RUNNING, 2 is
      ; SERVICE_START_PENDING, 1 is SERVICE_STOPPED; 0 here when the service
      ; cannot be asked. dwWaitHint, in milliseconds, is the seventh field.
      StrCpy $R2 0
      StrCpy $R4 0
      System::Call 'advapi32::OpenSCManagerW(p 0, p 0, i 0x0001) p .R0'
      ${If} $R0 P<> 0
        System::Call 'advapi32::OpenServiceW(p R0, w "${SERVICE_NAME}", i 0x0004) p .R1'
        ${If} $R1 P<> 0
          System::Call '*(i 0, i 0, i 0, i 0, i 0, i 0, i 0) p .R7'
          System::Call 'advapi32::QueryServiceStatus(p R1, p R7) i .R8'
          ${If} $R8 != 0
            System::Call '*$R7(i, i .R2, i, i, i, i, i .R4)'
          ${EndIf}
          System::Free $R7
          System::Call 'advapi32::CloseServiceHandle(p R1)'
        ${EndIf}
        System::Call 'advapi32::CloseServiceHandle(p R0)'
      ${EndIf}
      ${If} $R2 == 4
        StrCpy ${OK} "1"
        ${ExitDo}
      ${EndIf}
      ${If} $R2 == 2
      ${AndIf} $R4 > 0
        ; The hint in half seconds, plus 10 s; 600 half seconds at most.
        IntOp $R4 $R4 / 500
        IntOp $R4 $R4 + 20
        ${If} $R4 > 600
          StrCpy $R4 600
        ${EndIf}
        ${If} $R4 > $R5
          StrCpy $R5 $R4
        ${EndIf}
      ${EndIf}
      ${If} $R2 == 1
      ${OrIf} $R3 >= $R5
        ${ExitDo}
      ${EndIf}
      Sleep 500
      IntOp $R3 $R3 + 1
    ${Loop}
  ${EndIf}
!macroend

!define SERVICE_HINT "Stop it from Omniphony Studio, or with `sc stop ${SERVICE_NAME}` from an administrator prompt, then run this again."

; A file that exists and cannot be opened for writing is loaded by a running
; program: Windows would refuse to replace or delete it. A service stopped
; for the occasion goes back to running before the message.
!macro RefuseIfLocked FILE
  ${If} ${FileExists} "${FILE}"
    ClearErrors
    FileOpen $R0 "${FILE}" a
    ${If} ${Errors}
      ${If} $WasRunning == "1"
        nsExec::ExecToLog 'sc.exe start ${SERVICE_NAME}'
        Pop $R0
      ${EndIf}
      !insertmacro Fail "In use: ${FILE}. Close mpv, Omniphony Studio and the renderer, then run this again. A renderer running as a service: ${SERVICE_HINT}"
    ${EndIf}
    FileClose $R0
  ${EndIf}
!macroend

; ── Install ──────────────────────────────────────────────────────────────────

Section "Player, Studio and engine" SecCore
  SectionIn RO

  ; A per-user install cannot move a service to its own account (that needs
  ; the machine install's rights, "-Renderer service"), yet may replace the
  ; binary an earlier release's service runs: Studio's "Install service"
  ; registered a per-user engine as well. Left so, that service would start
  ; the replaced binary as LocalSystem, or whatever account it has. So a
  ; per-user install refuses while a service exists on any other account
  ; than its own; nothing has been changed yet.
  !insertmacro ServiceState $0
  ${If} $0 != ""
  ${AndIf} $Machine != "1"
    ReadRegStr $4 HKLM "SYSTEM\CurrentControlSet\Services\${SERVICE_NAME}" "ObjectName"
    ${If} $4 != "${SERVICE_ACCOUNT}"
      !insertmacro Fail "The renderer service (${SERVICE_NAME}) of an earlier release runs as $4. Install for all users (/ALLUSERS) to move it to its own account, or remove the service first. ${SERVICE_HINT}"
    ${EndIf}
  ${EndIf}

  ; The renderer service of an earlier install, or Studio's, holds orender.exe.
  StrCpy $WasRunning ""
  !insertmacro ServiceState $0
  ${If} $0 == "active"
    !insertmacro StopService $1
    ${If} $1 != "1"
      !insertmacro Fail "The renderer service (${SERVICE_NAME}) is running and could not be stopped from here. ${SERVICE_HINT}"
    ${EndIf}
    StrCpy $WasRunning "1"
  ${EndIf}
  ; A service not yet on its own account (an earlier release's LocalSystem
  ; one) is held to start by hand while its files are replaced: an upgrade
  ; interrupted before the account is moved (below, "-Renderer service")
  ; must not boot the new binary as LocalSystem. Its start type comes back
  ; once the account is checked. It is recorded (HeldServiceStart) before
  ; the service is changed, so that a run interrupted after the hold leaves
  ; it for the next run to restore.
  StrCpy $HeldStart ""
  ${If} $0 == ""
  ${AndIf} $Machine == "1"
    ; No service: a record left by an earlier run is about none.
    DeleteRegValue HKLM "${UNINST_KEY}" "HeldServiceStart"
  ${EndIf}
  ${If} $0 != ""
  ${AndIf} $Machine == "1"
    ReadRegStr $6 HKLM "${UNINST_KEY}" "HeldServiceStart"
    ReadRegStr $4 HKLM "SYSTEM\CurrentControlSet\Services\${SERVICE_NAME}" "ObjectName"
    ${If} $4 == "${SERVICE_ACCOUNT}"
      ; Moved by an earlier run that stopped before restoring it, and still
      ; held: a start type set since (disabled, or by hand) is the user's.
      ReadRegDWORD $4 HKLM "SYSTEM\CurrentControlSet\Services\${SERVICE_NAME}" "Start"
      ${If} $4 == 3
        StrCpy $HeldStart $6
      ${Else}
        DeleteRegValue HKLM "${UNINST_KEY}" "HeldServiceStart"
      ${EndIf}
    ${Else}
      ReadRegDWORD $4 HKLM "SYSTEM\CurrentControlSet\Services\${SERVICE_NAME}" "Start"
      ReadRegDWORD $5 HKLM "SYSTEM\CurrentControlSet\Services\${SERVICE_NAME}" "DelayedAutostart"
      ${If} $4 == 2
        StrCpy $HeldStart "auto"
        ${If} $5 == 1
          StrCpy $HeldStart "delayed-auto"
        ${EndIf}
      ${ElseIf} $4 == 3
        ; Held by an earlier run that stopped: what it recorded, if any.
        StrCpy $HeldStart $6
      ${Else}
        ; Disabled since: the user's choice, and nothing to restore.
        DeleteRegValue HKLM "${UNINST_KEY}" "HeldServiceStart"
      ${EndIf}
      ; A disabled service is left so: holding it to demand would loosen it.
      ${If} $HeldStart != ""
        ClearErrors
        WriteRegStr HKLM "${UNINST_KEY}" "HeldServiceStart" "$HeldStart"
        ${If} ${Errors}
          ; Not held yet: the failure message must not say it was.
          StrCpy $HeldStart ""
          !insertmacro Fail "The renderer service's start type could not be recorded before it is held for the upgrade. ${SERVICE_HINT}"
        ${EndIf}
        nsExec::ExecToLog 'sc.exe config ${SERVICE_NAME} start= demand'
        Pop $5
        ${If} $5 != 0
          !insertmacro Fail "The renderer service (${SERVICE_NAME}) runs on another account and could not be held from starting at boot while it is upgraded (sc.exe returned $5). ${SERVICE_HINT}"
        ${EndIf}
      ${EndIf}
    ${EndIf}
  ${EndIf}
  !insertmacro RefuseIfLocked "$INSTDIR\player\mpv.exe"
  !insertmacro RefuseIfLocked "$INSTDIR\studio\omniphony-studio-egui.exe"
  !insertmacro RefuseIfLocked "$INSTDIR\studio\orender.exe"
  !insertmacro RefuseIfLocked "$EngineDir\orender.dll"

  ; The engine's config directory, for every account and for a service. Made
  ; ahead with the grant Studio's service install applies, so a second account
  ; can write the file the first one created. No config.yaml is written.
  ; Before any file is replaced: a folder that cannot be granted fails the
  ; install while the release in place is still whole.
  !insertmacro RefuseReparseConfigDir
  CreateDirectory "$ConfigDir"
  !insertmacro RefuseReparseConfigDir
  nsExec::ExecToLog 'icacls.exe "$ConfigDir" /grant *S-1-5-32-545:(OI)(CI)M'
  Pop $0
  ${If} $0 != 0
    ; A per-machine install has the rights to grant it: a refusal there is
    ; a folder the accounts and the service would not write to. A per-user
    ; one may find the folder a per-machine install made, granted already,
    ; and not its own to change: said, not fatal.
    ${If} $Machine == "1"
      !insertmacro Fail "Every user could not be granted write access to $ConfigDir (icacls returned $0): the renderer could not keep its config, its credentials or its uploads there. Fix the folder's permissions, then run this again."
    ${EndIf}
    DetailPrint "Every user could not be granted write access to $ConfigDir (icacls returned $0); left as it is."
  ${EndIf}

  ; What the release this one replaces installed and this one no longer has.
  ; Only this product's own uninstaller, the one the registry names for this
  ; folder: any other uninstall.exe found there is someone else's.
  ${If} $Machine == "1"
    ReadRegStr $0 HKLM "${UNINST_KEY}" "InstallLocation"
  ${Else}
    ReadRegStr $0 HKCU "${UNINST_KEY}" "InstallLocation"
  ${EndIf}
  ${If} $0 == "$INSTDIR"
  ${AndIf} ${FileExists} "$INSTDIR\uninstall.exe"
    ExecWait '"$INSTDIR\uninstall.exe" /S /UPGRADE _?=$INSTDIR'
  ${EndIf}

  !include "${STAGE}/install-files.nsh"

  ; The engine in the folder every host searches before its own copy: the
  ; bytes Studio deploys there on its first start.
  CreateDirectory "$EngineDir"
  CopyFiles /SILENT "$INSTDIR\studio\engine\*.*" "$EngineDir"
  ${If} $Machine == "1"
    ; A service has no per-user folder: the engine next to the player as well.
    CopyFiles /SILENT "$INSTDIR\studio\engine\*.*" "$INSTDIR\player"
  ${EndIf}

  WriteUninstaller "$INSTDIR\uninstall.exe"
  ${If} $Machine == "1"
    WriteRegStr HKLM "${UNINST_KEY}" "DisplayName" "${PRODUCT}"
    WriteRegStr HKLM "${UNINST_KEY}" "DisplayVersion" "${TAG}"
    WriteRegStr HKLM "${UNINST_KEY}" "Publisher" "Omniphony"
    WriteRegStr HKLM "${UNINST_KEY}" "InstallLocation" "$INSTDIR"
    WriteRegStr HKLM "${UNINST_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
    WriteRegStr HKLM "${UNINST_KEY}" "EngineDir" "$EngineDir"
    WriteRegDWORD HKLM "${UNINST_KEY}" "NoModify" 1
    WriteRegDWORD HKLM "${UNINST_KEY}" "NoRepair" 1
  ${Else}
    WriteRegStr HKCU "${UNINST_KEY}" "DisplayName" "${PRODUCT}"
    WriteRegStr HKCU "${UNINST_KEY}" "DisplayVersion" "${TAG}"
    WriteRegStr HKCU "${UNINST_KEY}" "Publisher" "Omniphony"
    WriteRegStr HKCU "${UNINST_KEY}" "InstallLocation" "$INSTDIR"
    WriteRegStr HKCU "${UNINST_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
    WriteRegStr HKCU "${UNINST_KEY}" "EngineDir" "$EngineDir"
    WriteRegDWORD HKCU "${UNINST_KEY}" "NoModify" 1
    WriteRegDWORD HKCU "${UNINST_KEY}" "NoRepair" 1
  ${EndIf}
SectionEnd

Section "Start menu shortcuts" SecShortcuts
  CreateDirectory "$SMPROGRAMS\${PRODUCT}"
  ; A shortcut starts in the output folder of the moment.
  SetOutPath "$INSTDIR\studio"
  CreateShortCut "$SMPROGRAMS\${PRODUCT}\Omniphony Studio.lnk" "$INSTDIR\studio\omniphony-studio-egui.exe"
  ; Studio opened on its Pair a device section (#1048), for a listener who
  ; would not look for it.
  CreateShortCut "$SMPROGRAMS\${PRODUCT}\Omniphony - pair a device.lnk" "$INSTDIR\studio\omniphony-studio-egui.exe" "--pair-device"
  ; The player's own default decoders are left alone: this entry asks for
  ; Omniphony's.
  SetOutPath "$INSTDIR\player"
  CreateShortCut "$SMPROGRAMS\${PRODUCT}\mpv-omniphony.lnk" "$INSTDIR\player\mpv.exe" "--ad=orender --player-operation-mode=pseudo-gui"
  SetOutPath "$INSTDIR"
  CreateShortCut "$SMPROGRAMS\${PRODUCT}\Uninstall Omniphony.lnk" "$INSTDIR\uninstall.exe"
SectionEnd

; In the user's session: the same audio devices as the player, the same
; per-user engine folder. A minimized console window, since orender is a
; console program; closing it stops the renderer.
Section /o "Start the renderer when I log on" SecStartup
  SetOutPath "$INSTDIR\studio"
  CreateShortCut "$SMSTARTUP\${STARTUP_LINK}" "$INSTDIR\studio\orender.exe" "${RENDER_ARGS}" "" 0 SW_SHOWMINIMIZED
  SetOutPath "$INSTDIR"
SectionEnd

; Unticked in the wizard on an upgrade: the logon start goes. A silent upgrade
; finds it ticked when it exists (.onInit) and keeps it.
Section "-Logon start off"
  ${IfNot} ${SectionIsSelected} ${SecStartup}
    Delete "$SMSTARTUP\${STARTUP_LINK}"
  ${EndIf}
SectionEnd

; Created per machine with /SERVICE only. The service Studio's "Install
; service" creates: same name, same command line. A service that is already
; there is put on its own account whatever the switches: an upgrade that
; names only /ALLUSERS must not start an earlier release's LocalSystem
; service again, on the new binaries. Nor an earlier release's binary: the
; one Studio's "Install service" registered may sit in another folder this
; installer does not update (an earlier Studio install, a per-user engine),
; and kept as it was, it would go on running that release's renderer, its
; listeners and its library loading included, on the new account.
Section "-Renderer service"
  !insertmacro ServiceState $0
  ; $3: "1" when there is a service to put on its own account.
  StrCpy $3 ""
  ${If} $0 != ""
    StrCpy $3 "1"
  ${EndIf}
  ${If} $Service != ""
    StrCpy $3 "1"
    ${If} $0 != ""
      ; Its start type is set only once its account is checked (below).
      nsExec::ExecToLog 'sc.exe config ${SERVICE_NAME} binPath= "\"$INSTDIR\studio\orender.exe\" ${RENDER_ARGS}" DisplayName= "Omniphony Renderer"'
    ${Else}
      ; Created on its own account and started by hand only: it never
      ; exists as a LocalSystem service, nor one that starts at boot before
      ; its account and privileges are checked (below).
      nsExec::ExecToLog 'sc.exe create ${SERVICE_NAME} binPath= "\"$INSTDIR\studio\orender.exe\" ${RENDER_ARGS}" start= demand obj= "${SERVICE_ACCOUNT}" DisplayName= "Omniphony Renderer"'
    ${EndIf}
    Pop $0
    ${If} $0 != 0
      !insertmacro Fail "The renderer service could not be installed (sc.exe returned $0)."
    ${EndIf}
    nsExec::ExecToLog 'sc.exe description ${SERVICE_NAME} "Omniphony spatial audio renderer"'
    Pop $0
  ${EndIf}
  ${If} $3 == "1"
  ${AndIf} $Service == ""
  ${AndIf} $Machine == "1"
    ; Kept without /SERVICE: the arguments it was given stay (the options
    ; Studio added, a slower start hint), the executable becomes this
    ; install's. Set through the service manager, whose record the registry
    ; holds, and read back from there.
    StrCpy $0 0
    ReadRegStr $4 HKLM "SYSTEM\CurrentControlSet\Services\${SERVICE_NAME}" "ImagePath"
    ; $5: what follows the executable, " render ..." or "". Quoted, it ends
    ; at the second quote; unquoted (no space in its path, or a service
    ; registered by hand), at the first ".exe".
    StrCpy $6 $4 1
    ClearErrors
    ${If} $6 == '"'
      ${WordFind} $4 '"' "E+2}" $5
    ${Else}
      ${WordFind} $4 ".exe" "E+1}" $5
    ${EndIf}
    ${If} ${Errors}
      ; Not a command line this can take apart: Studio's own one instead.
      DetailPrint "The renderer service's command line was not understood ($4): it gets the default one."
      StrCpy $5 " ${RENDER_ARGS}"
    ${EndIf}
    StrCpy $6 '"$INSTDIR\studio\orender.exe"$5'
    ${If} $4 != $6
      DetailPrint "The renderer service ran $4; now $6."
      ; SC_MANAGER_CONNECT, then SERVICE_CHANGE_CONFIG; SERVICE_NO_CHANGE
      ; for the type, the start type and the error control.
      StrCpy $0 "binary"
      System::Call 'advapi32::OpenSCManagerW(p 0, p 0, i 0x0001) p .R0'
      ${If} $R0 P<> 0
        System::Call 'advapi32::OpenServiceW(p R0, w "${SERVICE_NAME}", i 0x0002) p .R1'
        ${If} $R1 P<> 0
          System::Call 'advapi32::ChangeServiceConfigW(p R1, i 0xffffffff, i 0xffffffff, i 0xffffffff, w r6, p 0, p 0, p 0, p 0, p 0, p 0) i .R2'
          System::Call 'advapi32::CloseServiceHandle(p R1)'
        ${EndIf}
        System::Call 'advapi32::CloseServiceHandle(p R0)'
      ${EndIf}
      ReadRegStr $4 HKLM "SYSTEM\CurrentControlSet\Services\${SERVICE_NAME}" "ImagePath"
      ${If} $4 == $6
        StrCpy $0 0
      ${Else}
        DetailPrint "The renderer service still runs '$4'."
      ${EndIf}
    ${EndIf}
  ${EndIf}
  ${If} $3 == "1"
    ; Never LocalSystem. The service reads a config every account may edit,
    ; which names the native libraries it loads, and takes controls from any
    ; process on this machine: as LocalSystem, that was SYSTEM for any local
    ; user. Its own virtual account, keeping only the privileges a renderer
    ; needs (no SeImpersonatePrivilege to climb with), stops that short. An
    ; existing service (an upgrade, with or without /SERVICE) moves to it
    ; too, keeping its start type and its command line; one that cannot is
    ; removed rather than left on LocalSystem.
    ; $0 is "binary" when the executable above could not be replaced.
    ${If} $0 == 0
    ${OrIf} $Machine != "1"
    ${OrIf} $Service != ""
      nsExec::ExecToLog 'sc.exe config ${SERVICE_NAME} obj= "${SERVICE_ACCOUNT}"'
      Pop $0
    ${EndIf}
    ${If} $0 == 0
      nsExec::ExecToLog 'sc.exe privs ${SERVICE_NAME} ${SERVICE_PRIVILEGES}'
      Pop $0
    ${EndIf}
    ; Read back from the service manager's own record before anything starts
    ; the service again: an exit code alone is not the account.
    ${If} $0 == 0
      ReadRegStr $4 HKLM "SYSTEM\CurrentControlSet\Services\${SERVICE_NAME}" "ObjectName"
      ${If} $4 != "${SERVICE_ACCOUNT}"
        DetailPrint "The renderer service is still registered as '$4'."
        StrCpy $0 "account"
      ${EndIf}
    ${EndIf}
    ${If} $0 != 0
      ${If} $Machine == "1"
        nsExec::ExecToLog 'sc.exe delete ${SERVICE_NAME}'
        Pop $1
        ; Removed: nothing held is left to restore.
        DeleteRegValue HKLM "${UNINST_KEY}" "HeldServiceStart"
        StrCpy $HeldStart ""
        !insertmacro Fail "The renderer service could not be moved to this release's renderer on its own account ($0), and was removed."
      ${EndIf}
      ; A per-user run has no rights over a service: it stays as it was, and
      ; is not started from here.
      DetailPrint "The renderer service (${SERVICE_NAME}) could not be moved to its own account from a per-user install. Run the installer with /ALLUSERS, or install the service again from Omniphony Studio."
      StrCpy $WasRunning ""
    ${Else}
      ; Its config, its live sidecar and the HRTFs uploaded to it are written
      ; there, by that account.
      !insertmacro RefuseReparseConfigDir
      nsExec::ExecToLog 'icacls.exe "$ConfigDir" /grant "${SERVICE_ACCOUNT}:(OI)(CI)M"'
      Pop $0
      ; Without it the service cannot write its config, its credentials or
      ; its uploads: the install does not succeed, the start type is not
      ; set (one held for the upgrade stays held), and a service stopped
      ; for it is not started again.
      ${If} $0 != 0
        !insertmacro Fail "The renderer service's account (${SERVICE_ACCOUNT}) could not be granted write access to $ConfigDir (icacls returned $0): the service cannot keep its config, its credentials or its uploads there. Fix the folder's permissions, then run this again."
      ${EndIf}
      ; With the service installed, remote control is the service's alone
      ; (docs/remote-control.md): the identity and the paired clients an
      ; engine of another account made here become its own, pairings kept.
      ; orender changes each file on one handle, never through a link or a
      ; second name. Not fatal: the service runs, without remote control,
      ; and says why.
      nsExec::ExecToLog '"$INSTDIR\studio\orender.exe" hand-remote-files --to service --dir "$ConfigDir"'
      Pop $1
      ${If} $1 != 0
        DetailPrint "The remote-control identity and paired clients in $ConfigDir could not all be handed to the renderer service (orender returned $1, said above): it has no remote control until they are removed and its clients paired again."
      ${EndIf}
      ${If} $Service != ""
        ; Its account and privileges checked: now it may start on its own.
        nsExec::ExecToLog 'sc.exe config ${SERVICE_NAME} start= $Service'
        Pop $0
        ${If} $0 != 0
          !insertmacro Fail "The renderer service is installed on its own account, but its start type could not be set (sc.exe returned $0)."
        ${EndIf}
        WriteRegStr HKLM "${UNINST_KEY}" "Service" "1"
        DeleteRegValue HKLM "${UNINST_KEY}" "HeldServiceStart"
      ${ElseIf} $HeldStart != ""
        ; Held to demand for the upgrade: on its own account now, it gets
        ; its start type back.
        nsExec::ExecToLog 'sc.exe config ${SERVICE_NAME} start= $HeldStart'
        Pop $0
        ${If} $0 != 0
          !insertmacro Fail "The renderer service is on its own account, but its start type ($HeldStart) could not be restored (sc.exe returned $0)."
        ${EndIf}
        DeleteRegValue HKLM "${UNINST_KEY}" "HeldServiceStart"
      ${EndIf}
    ${EndIf}
  ${EndIf}
  ; A service stopped for the upgrade goes back to running, on the account
  ; checked above. An upgrade that leaves it stopped has not succeeded: the
  ; files are in place, the renderer the machine relied on is not.
  ${If} $WasRunning == "1"
    !insertmacro StartService $0
    ${If} $0 != "1"
      !insertmacro Fail "Omniphony was upgraded, but the renderer service (${SERVICE_NAME}) that was running did not start again (sc.exe start returned $R6; see the Windows event log). Start it from Omniphony Studio or with `sc start ${SERVICE_NAME}` once the cause is fixed."
    ${EndIf}
  ${EndIf}
SectionEnd

; The decoder bridge is installed apart. Say where it goes, and whether the
; engine accepts the one that is there.
Section "-Decoder bridge report"
  ${If} $Machine == "1"
    StrCpy $2 "$INSTDIR\player and $INSTDIR\studio"
  ${Else}
    StrCpy $2 "$EngineDir"
  ${EndIf}
  StrCpy $BridgeReport "The decoder bridge is not part of this installer. Put its library into $2, next to the engine."
  ; `check-bridges` came with the `bridge_api:` line of `--version`: an older
  ; orender would take the word for an input to render.
  nsExec::ExecToStack '"$INSTDIR\studio\orender.exe" --version'
  Pop $0
  Pop $1
  ClearErrors
  ${WordFind} "$1" "bridge_api:" "E+1{" $3
  ${IfNot} ${Errors}
    nsExec::ExecToStack '"$INSTDIR\studio\orender.exe" check-bridges'
    Pop $0
    Pop $1
    DetailPrint "orender check-bridges:"
    DetailPrint "$1"
    ${If} $0 == 0
      StrCpy $BridgeReport "Decoder bridge: found, and accepted by this engine.$\r$\n$\r$\n$1"
    ${Else}
      StrCpy $BridgeReport "No usable decoder bridge yet: films play through mpv's own decoders, not through Omniphony.$\r$\n$\r$\nPut the bridge library into $2, next to the engine.$\r$\n$\r$\n$1"
    ${EndIf}
  ${EndIf}
  DetailPrint "$BridgeReport"
SectionEnd

; After the sections: it selects one by its index.
Function .onInit
  ${GetParameters} $0
  ClearErrors
  ${GetOptions} "$0" "/ALLUSERS" $1
  ${IfNot} ${Errors}
    StrCpy $Machine "1"
  ${EndIf}
  ClearErrors
  ${GetOptions} "$0" "/SERVICE" $1
  ${IfNot} ${Errors}
    ${If} $1 == "=auto"
      StrCpy $Service "auto"
    ${Else}
      StrCpy $Service "demand"
    ${EndIf}
    ${If} $Machine != "1"
      MessageBox MB_OK|MB_ICONSTOP "/SERVICE needs /ALLUSERS: a Windows service cannot read a per-user install." /SD IDOK
      SetErrorLevel 2
      Quit
    ${EndIf}
  ${EndIf}
  ClearErrors
  ${GetOptions} "$0" "/STARTUP" $1
  ${IfNot} ${Errors}
    !insertmacro SelectSection ${SecStartup}
  ${EndIf}

  !insertmacro ElevateIfMachine "$EXEPATH" "1"
  !insertmacro Folders
  ; An upgrade shows the logon start as it is.
  ${If} ${FileExists} "$SMSTARTUP\${STARTUP_LINK}"
    !insertmacro SelectSection ${SecStartup}
  ${EndIf}

  ; An earlier install says where it is; /D= wins over it.
  ${If} $INSTDIR == ""
    ${If} $Machine == "1"
      ReadRegStr $INSTDIR HKLM "${UNINST_KEY}" "InstallLocation"
    ${Else}
      ReadRegStr $INSTDIR HKCU "${UNINST_KEY}" "InstallLocation"
    ${EndIf}
  ${EndIf}
  ${If} $INSTDIR == ""
    ${If} $Machine == "1"
      StrCpy $INSTDIR "$PROGRAMFILES64\${PRODUCT}"
    ${Else}
      StrCpy $INSTDIR "$LOCALAPPDATA\Programs\${PRODUCT}"
    ${EndIf}
  ${EndIf}
FunctionEnd

; ── Uninstall ────────────────────────────────────────────────────────────────

Var Upgrade   ; "1": called by a newer installer, program files only

Function un.onInit
  SetRegView 64
  ReadRegStr $0 HKLM "${UNINST_KEY}" "InstallLocation"
  ${If} $0 == "$INSTDIR"
    StrCpy $Machine "1"
  ${EndIf}
  ${GetParameters} $0
  ClearErrors
  ${GetOptions} "$0" "/UPGRADE" $1
  ${IfNot} ${Errors}
    StrCpy $Upgrade "1"
  ${EndIf}
  !insertmacro ElevateIfMachine "$INSTDIR\uninstall.exe" "0"
  !insertmacro Folders
  ${If} $Machine == "1"
    ReadRegStr $0 HKLM "${UNINST_KEY}" "EngineDir"
  ${Else}
    ReadRegStr $0 HKCU "${UNINST_KEY}" "EngineDir"
  ${EndIf}
  ${If} $0 != ""
    StrCpy $EngineDir $0
  ${EndIf}
FunctionEnd

Section "Uninstall"
  ${If} $Upgrade != "1"
    ; The service this installer created, stopped before its binary goes.
    ReadRegStr $0 HKLM "${UNINST_KEY}" "Service"
    ${If} $Machine == "1"
    ${AndIf} $0 == "1"
      !insertmacro StopService $1
      ${If} $1 != "1"
        !insertmacro Fail "The renderer service (${SERVICE_NAME}) could not be stopped. ${SERVICE_HINT}"
      ${EndIf}
    ${EndIf}
    ; Nothing is removed while a program of this install runs: a file left
    ; behind would have no uninstaller any more. That includes a renderer
    ; started by the logon shortcut, by Studio, or by a service Studio made.
    !insertmacro RefuseIfLocked "$INSTDIR\player\mpv.exe"
    !insertmacro RefuseIfLocked "$INSTDIR\studio\omniphony-studio-egui.exe"
    !insertmacro RefuseIfLocked "$INSTDIR\studio\orender.exe"
    !insertmacro RefuseIfLocked "$EngineDir\orender.dll"
    !insertmacro RefuseIfLocked "$INSTDIR\player\orender.dll"
    ${If} $Machine == "1"
    ${AndIf} $0 == "1"
      ; The remote-control identity and paired clients go back to the
      ; account removing the service, whose engines keep remote control
      ; from now on. Said, not fatal: another account removes them and
      ; pairs again.
      nsExec::ExecToLog '"$INSTDIR\studio\orender.exe" hand-remote-files --to me --dir "$ConfigDir"'
      Pop $1
      ${If} $1 != 0
        DetailPrint "The remote-control identity and paired clients in $ConfigDir could not all be handed back from the renderer service (orender returned $1, said above): remove them, then pair the clients again."
      ${EndIf}
      nsExec::ExecToLog 'sc.exe delete ${SERVICE_NAME}'
      Pop $0
    ${EndIf}
    Delete "$SMSTARTUP\${STARTUP_LINK}"
    Delete "$SMPROGRAMS\${PRODUCT}\Omniphony Studio.lnk"
    Delete "$SMPROGRAMS\${PRODUCT}\Omniphony - pair a device.lnk"
    Delete "$SMPROGRAMS\${PRODUCT}\mpv-omniphony.lnk"
    Delete "$SMPROGRAMS\${PRODUCT}\Uninstall Omniphony.lnk"
    RMDir "$SMPROGRAMS\${PRODUCT}"
  ${EndIf}

  ; The engine copies, named as the ones in studio\engine: the per-user
  ; folder's (Studio's deployed copy is the same file) and, per machine, the
  ; one next to the player.
  FindFirst $0 $1 "$INSTDIR\studio\engine\*.*"
  ${DoWhile} $1 != ""
    ${If} $1 != "."
    ${AndIf} $1 != ".."
      ${If} $Upgrade != "1"
        Delete "$EngineDir\$1"
      ${EndIf}
      ${If} $Machine == "1"
        Delete "$INSTDIR\player\$1"
      ${EndIf}
    ${EndIf}
    FindNext $0 $1
  ${Loop}
  FindClose $0

  ; Exactly the files this release installed: a decoder bridge put next to
  ; them, and its folder, stay.
  !include "${STAGE}/uninstall-files.nsh"

  ${If} $Upgrade != "1"
    RMDir "$EngineDir"
    Delete "$INSTDIR\uninstall.exe"
    RMDir "$INSTDIR"
    ${If} $Machine == "1"
      DeleteRegKey HKLM "${UNINST_KEY}"
    ${Else}
      DeleteRegKey HKCU "${UNINST_KEY}"
    ${EndIf}
    ; Kept: %ProgramData%\omniphony (config.yaml and its backups), Studio's
    ; own settings, mpv.conf, logs.
  ${EndIf}
SectionEnd
