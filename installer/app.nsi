; VibeRename's installer: per user, no admin, the window's exe and the command line's
; (VibeRename-cli.exe, for scripts and AI agents), with the licence and the third-party notices
; beside them. Built by installer\build.ps1:
;   makensis /DVERSION=0.1.0 /DVERSION4=0.1.0.0 /DEXE=<VibeRename.exe> /DCLI=<VibeRename-cli.exe>
;            /DLICENSE=<LICENSE> /DNOTICES=<THIRD-PARTY-NOTICES.txt> /DOUTFILE=<setup.exe> app.nsi
;
; Interactive: folder (inside the user's own profile only), install, finish (with "Run VibeRename").
; /S /RUN    silent (an updater), then VibeRename starts again.
; The new exes are unpacked next to the old ones first and swapped in only once both are complete,
; both or neither: a step of the swap that fails puts back what was there (on a first install:
; takes out what was placed) and says "unchanged" only when every put-back step worked; otherwise
; it says the install is incomplete. An install killed between two renames, or a put-back that
; cannot finish, can leave it incomplete: installing again puts it right. With /RUN whichever
; VibeRename is then in place is started again, so an update never leaves the user without the app
; when one is there.

Unicode true
SetCompressor /SOLID lzma
RequestExecutionLevel user
ManifestDPIAware true

!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "LogicLib.nsh"

; build.ps1 -Sign only (/DSIGN=<sign.json> /DSIGNED_UNINSTALLER=<copy>): sign.ps1 signs the
; uninstaller before it is packed (WriteUninstaller writes that signed file) and keeps a copy for
; build.ps1's check, then signs the finished installer. Any failure fails the build.
!ifdef SIGN
  !define SIGN_WITH '"$%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "${__FILEDIR__}\sign.ps1" -Config "${SIGN}"'
  !uninstfinalize '${SIGN_WITH} -File "%1" -Keep "${SIGNED_UNINSTALLER}"' = 0
  !finalize '${SIGN_WITH} -File "%1"' = 0
!endif

!define NAME "VibeRename"
!define CLI_NAME "VibeRename-cli"
!define PUBLISHER "Ted K. Johansen"
!define UNINSTALL_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${NAME}"

Name "${NAME}"
OutFile "${OUTFILE}"
InstallDir "$LOCALAPPDATA\Programs\${NAME}"
InstallDirRegKey HKCU "${UNINSTALL_KEY}" "InstallLocation"
BrandingText "${NAME} ${VERSION}"

VIProductVersion "${VERSION4}"
VIAddVersionKey "ProductName" "${NAME}"
VIAddVersionKey "ProductVersion" "${VERSION}"
VIAddVersionKey "FileVersion" "${VERSION}"
VIAddVersionKey "FileDescription" "${NAME} installer"
VIAddVersionKey "CompanyName" "${PUBLISHER}"
VIAddVersionKey "LegalCopyright" "${PUBLISHER}"

!define MUI_ICON "..\assets\app.ico"
!define MUI_UNICON "..\assets\app.ico"
!define MUI_ABORTWARNING
!define MUI_FINISHPAGE_RUN "$INSTDIR\${NAME}.exe"
!define MUI_FINISHPAGE_RUN_TEXT "Run ${NAME}"
!define MUI_DIRECTORYPAGE_TEXT_TOP "Setup will install ${NAME} in the folder below. It has to be a folder inside your own user folder ($PROFILE), so no other account on this PC can change the app. For a folder anywhere else, Next stays greyed out."

!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES
!insertmacro MUI_PAGE_FINISH
!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES
!insertmacro MUI_LANGUAGE "English"

; Started by an updater (/RUN): start VibeRename, whichever version is in place.
Function RestartIfAsked
  ${GetParameters} $R0
  ClearErrors
  ${GetOptions} $R0 "/RUN" $R1
  ${IfNot} ${Errors}
  ${AndIf} ${FileExists} "$INSTDIR\${NAME}.exe"
    Exec '"$INSTDIR\${NAME}.exe"'
  ${EndIf}
FunctionEnd

; Only a folder inside the user's own profile, $PROFILE or $LOCALAPPDATA: a
; folder made anywhere else, say C:\Tools\${NAME}, inherits the drive's "Authenticated Users:
; Modify", so another account on the PC could swap the exe. No ".." anywhere, so a path that
; starts in the profile can't climb out of it. $R8 is 1 when $INSTDIR is fine, else 0.
Function CheckInstDir
  StrCpy $R8 0
  StrLen $R6 $INSTDIR
  StrCpy $R5 0
  ${DoWhile} $R5 < $R6
    StrCpy $R4 $INSTDIR 2 $R5
    ${If} $R4 == ".."
      Return
    ${EndIf}
    IntOp $R5 $R5 + 1
  ${Loop}
  ${If} $PROFILE != ""
    StrLen $R5 "$PROFILE\"
    StrCpy $R4 $INSTDIR $R5
    ${If} $R4 == "$PROFILE\"
    ${AndIf} $R6 > $R5
      StrCpy $R8 1
    ${EndIf}
  ${EndIf}
  ${If} $LOCALAPPDATA != ""
    StrLen $R5 "$LOCALAPPDATA\"
    StrCpy $R4 $INSTDIR $R5
    ${If} $R4 == "$LOCALAPPDATA\"
    ${AndIf} $R6 > $R5
      StrCpy $R8 1
    ${EndIf}
  ${EndIf}
FunctionEnd

; The folder page: Next stays greyed out for a folder CheckInstDir refuses.
Function .onVerifyInstDir
  Call CheckInstDir
  ${If} $R8 != 1
    Abort
  ${EndIf}
FunctionEnd

!macro Fail code message
  Delete "$INSTDIR\${NAME}.exe.new"
  Delete "$INSTDIR\${CLI_NAME}.exe.new"
  DetailPrint "${message}"
  Call RestartIfAsked
  SetErrorLevel ${code}
  Abort "${message}"
!macroend

; Rename $0 to $1, a few tries (an antivirus scan can hold a new file for a moment). Errors set
; when it never worked.
Function RenameRetry
  StrCpy $R3 0
  ${Do}
    ClearErrors
    Rename $0 $1
    ${IfNot} ${Errors}
      Return
    ${EndIf}
    IntOp $R3 $R3 + 1
    Sleep 300
  ${LoopWhile} $R3 < 10
  SetErrors
FunctionEnd

; Where the installed BASE.exe steps aside (into VAR): .old, or .old2 while the last update's
; .old is still running (it is deleted once it is not). Both still running: nothing has been
; touched yet, so the install stops there.
!macro OldSlot BASE VAR
  Delete "$INSTDIR\${BASE}.exe.old"
  Delete "$INSTDIR\${BASE}.exe.old2"
  StrCpy ${VAR} "$INSTDIR\${BASE}.exe.old"
  ${If} ${FileExists} ${VAR}
    StrCpy ${VAR} "$INSTDIR\${BASE}.exe.old2"
  ${EndIf}
  ${If} ${FileExists} "$INSTDIR\${BASE}.exe"
  ${AndIf} ${FileExists} ${VAR}
    !insertmacro Fail 3 "Older copies of ${BASE} are still running; close them and install again. The installed version is unchanged."
  ${EndIf}
!macroend

; Undoes a swap that did not complete: the new window exe, if it was placed
; ($R2: the command line's new exe moves in last, so it never needs taking out), moves back to its
; .new name (Fail then deletes the .new files), and each old exe goes back from where it stepped
; aside ($R5: the window's, from $R9; $R4: the command line's, from $R7). Each step is as
; patient as the swap's own (RenameRetry: an antivirus scan holding the fresh file for a moment
; must not leave a new VibeRename.exe beside an old VibeRename-cli.exe). Every step is checked: $R6
; is 1 afterwards when one did not work, and the install is then incomplete; 0 means the exes are
; exactly the ones there before the install (on a first install: none).
Function Rollback
  StrCpy $R6 0
  ${If} $R2 == 1
    StrCpy $0 "$INSTDIR\${NAME}.exe"
    StrCpy $1 "$INSTDIR\${NAME}.exe.new"
    Call RenameRetry
    ${If} ${Errors}
      StrCpy $R6 1
    ${EndIf}
  ${EndIf}
  ${If} $R5 == 1
    StrCpy $0 $R9
    StrCpy $1 "$INSTDIR\${NAME}.exe"
    Call RenameRetry
    ${If} ${Errors}
      StrCpy $R6 1
    ${EndIf}
  ${EndIf}
  ${If} $R4 == 1
    StrCpy $0 $R7
    StrCpy $1 "$INSTDIR\${CLI_NAME}.exe"
    Call RenameRetry
    ${If} ${Errors}
      StrCpy $R6 1
    ${EndIf}
  ${EndIf}
FunctionEnd

; The swap stops: `Rollback`, then "unchanged" only when it is true, else that the install is
; incomplete.
!macro FailBack message
  Call Rollback
  ${If} $R6 == 1
    !insertmacro Fail 4 "The install is incomplete: ${NAME} could not put its files back as they were. Install again."
  ${EndIf}
  !insertmacro Fail 4 "${message}"
!macroend
Section "Install"
  ; Again here, before anything is made: a silent install (/S, /D=, an old install's folder from
  ; the registry) never shows the folder page.
  Call CheckInstDir
  ${If} $R8 != 1
    !insertmacro Fail 5 "${NAME} installs only inside your own user folder ($PROFILE), so no other account on this PC can change it; the installed version is unchanged."
  ${EndIf}
  SetOutPath "$INSTDIR"
  SetOverwrite on

  ; Both or neither, on a first install as well as on an update. Both new exes
  ; are unpacked in full first, as .new. A running exe can be renamed but not overwritten: the old
  ; ones step aside, the new ones take their names, and the old ones go once nothing runs them any
  ; more. The command line may be running too (a script's command): it is swapped the same way.
  Delete "$INSTDIR\${NAME}.exe.new"
  Delete "$INSTDIR\${CLI_NAME}.exe.new"
  ClearErrors
  File "/oname=${NAME}.exe.new" "${EXE}"
  File "/oname=${CLI_NAME}.exe.new" "${CLI}"
  ${If} ${Errors}
    !insertmacro Fail 2 "Could not unpack ${NAME}; the installed version is unchanged."
  ${EndIf}
  ; Everything that can be checked, for both, before either moves: where each old exe steps
  ; aside ($R9, $R7).
  !insertmacro OldSlot "${NAME}" $R9
  !insertmacro OldSlot "${CLI_NAME}" $R7
  ; What has moved so far, for `Rollback`: nothing yet.
  StrCpy $R5 0
  StrCpy $R4 0
  StrCpy $R2 0
  ${If} ${FileExists} "$INSTDIR\${NAME}.exe"
    StrCpy $0 "$INSTDIR\${NAME}.exe"
    StrCpy $1 $R9
    Call RenameRetry
    ${If} ${Errors}
      !insertmacro Fail 3 "${NAME}.exe could not be replaced; the installed version is unchanged."
    ${EndIf}
    StrCpy $R5 1
  ${EndIf}
  ${If} ${FileExists} "$INSTDIR\${CLI_NAME}.exe"
    StrCpy $0 "$INSTDIR\${CLI_NAME}.exe"
    StrCpy $1 $R7
    Call RenameRetry
    ${If} ${Errors}
      !insertmacro FailBack "${CLI_NAME}.exe could not be replaced; the installed version is unchanged."
    ${EndIf}
    StrCpy $R4 1
  ${EndIf}
  ; The new ones in; if either cannot be, everything back as it was, as patiently: without the
  ; old ones nothing restarts.
  StrCpy $0 "$INSTDIR\${NAME}.exe.new"
  StrCpy $1 "$INSTDIR\${NAME}.exe"
  Call RenameRetry
  ${If} ${Errors}
    !insertmacro FailBack "Could not put the new ${NAME}.exe in place; the installed version is unchanged."
  ${EndIf}
  StrCpy $R2 1
  StrCpy $0 "$INSTDIR\${CLI_NAME}.exe.new"
  StrCpy $1 "$INSTDIR\${CLI_NAME}.exe"
  Call RenameRetry
  ${If} ${Errors}
    !insertmacro FailBack "Could not put the new ${CLI_NAME}.exe in place; the installed version is unchanged."
  ${EndIf}
  ; Both new exes are in place. An old one still running stays until the next install deletes it.
  Delete $R9
  Delete $R7
  ; VibeRename's licence (AGPL-3.0) and the third-party notices, next to the exe.
  File "/oname=LICENSE.txt" "${LICENSE}"
  File "/oname=THIRD-PARTY-NOTICES.txt" "${NOTICES}"
  WriteUninstaller "$INSTDIR\uninstall.exe"
  CreateShortcut "$SMPROGRAMS\${NAME}.lnk" "$INSTDIR\${NAME}.exe"
  ; Explorer's Send to: the selected files (or one folder) open in VibeRename.
  CreateShortcut "$SENDTO\${NAME}.lnk" "$INSTDIR\${NAME}.exe"

  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayName" "${NAME}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayVersion" "${VERSION}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "Publisher" "${PUBLISHER}"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "DisplayIcon" "$INSTDIR\${NAME}.exe"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegStr HKCU "${UNINSTALL_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "${UNINSTALL_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "NoRepair" 1
  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  WriteRegDWORD HKCU "${UNINSTALL_KEY}" "EstimatedSize" $0

  Call RestartIfAsked
SectionEnd

; The uninstaller's act on the exes: each one there is opened for writing and
; deleting with no sharing (a running exe refuses that with a sharing violation, error 32, and a
; held handle keeps anyone from starting it meanwhile); then each is marked for deletion on its
; handle, and the handles are closed, which removes them. The name itself is opened, never what a
; link there points at (FILE_FLAG_OPEN_REPARSE_POINT, 0x00200000), so a delete mark can only land
; on a file in $INSTDIR. REG holds the handle (0: not there or not opened); $R6 the first problem,
; which stops everything before anything is removed.
!macro Take FILE REG MSG
  StrCpy ${REG} 0
  ${If} $R6 == ""
  ${AndIf} ${FileExists} "${FILE}"
    StrCpy $9 "${FILE}"
    System::Call 'kernel32::CreateFileW(w r9, i 0x40010000, i 0, p 0, i 3, i 0x00200000, p 0) p.r7 ?e'
    Pop $8
    ${If} $7 == -1
      ${If} $8 == 32
        StrCpy $R6 "${MSG}"
      ${Else}
        StrCpy $R6 "${NAME} could not be removed: ${FILE} could not be opened (Windows error $8). Nothing was removed."
      ${EndIf}
    ${Else}
      StrCpy ${REG} $7
    ${EndIf}
  ${EndIf}
!macroend

; Marks REG's file for deletion when its handle closes (FileDispositionInfo); a failure is the
; first problem ($R6).
!macro MarkGone REG
  ${If} $R6 == ""
  ${AndIf} ${REG} != 0
    System::Call 'kernel32::SetFileInformationByHandle(p ${REG}, i 4, *i 1, i 1) i.r7 ?e'
    Pop $8
    ${If} $7 == 0
      StrCpy $R6 "${NAME} could not be removed (Windows error $8). Nothing was removed."
    ${EndIf}
  ${EndIf}
!macroend

; Takes the deletion mark back (after a problem), checked: $R7 is 1 when that did not work (the
; file may then go when its handle closes), then closes the handle.
!macro Let REG
  ${If} ${REG} != 0
    ${If} $R6 != ""
      System::Call 'kernel32::SetFileInformationByHandle(p ${REG}, i 4, *i 0, i 1) i.r7'
      ${If} $7 == 0
        StrCpy $R7 1
      ${EndIf}
    ${EndIf}
    System::Call 'kernel32::CloseHandle(p ${REG})'
  ${EndIf}
!macroend

; FILE still there after the act: added to $R6's list.
!macro Left FILE
  ${If} ${FileExists} "${FILE}"
    StrCpy $R6 "$R6 ${FILE}"
  ${EndIf}
!macroend
; Settings (%APPDATA%\com.tedkj.viberename) and local state (%LOCALAPPDATA%\com.tedkj.viberename)
; stay: a reinstall finds them where they were. An install on a removable disk, or one with a file
; named `portable` beside it, runs portable (portable.rs), so its data is in ${NAME}-data beside
; the exe: it stays too, and the uninstaller says where.
Section "Uninstall"
  ; Both exes, and any old copy of either a long run still holds, are taken first: if one is in
  ; use, the uninstall stops here, says which, and has removed nothing.
  StrCpy $R6 ""
  StrCpy $R7 0
  !insertmacro Take "$INSTDIR\${NAME}.exe" $R0 "${NAME} is running or open in another program. Close it, then uninstall again. Nothing was removed."
  !insertmacro Take "$INSTDIR\${NAME}.exe.old" $R1 "${NAME} is running or open in another program. Close it, then uninstall again. Nothing was removed."
  !insertmacro Take "$INSTDIR\${NAME}.exe.old2" $R2 "${NAME} is running or open in another program. Close it, then uninstall again. Nothing was removed."
  !insertmacro Take "$INSTDIR\${CLI_NAME}.exe" $R3 "A ${NAME} command is running, or ${CLI_NAME}.exe is open in another program. Let it finish or close it, then uninstall again. Nothing was removed."
  !insertmacro Take "$INSTDIR\${CLI_NAME}.exe.old" $R4 "A ${NAME} command is running, or ${CLI_NAME}.exe is open in another program. Let it finish or close it, then uninstall again. Nothing was removed."
  !insertmacro Take "$INSTDIR\${CLI_NAME}.exe.old2" $R5 "A ${NAME} command is running, or ${CLI_NAME}.exe is open in another program. Let it finish or close it, then uninstall again. Nothing was removed."
  ; All taken: each marked for deletion (a failure takes every mark back).
  !insertmacro MarkGone $R0
  !insertmacro MarkGone $R1
  !insertmacro MarkGone $R2
  !insertmacro MarkGone $R3
  !insertmacro MarkGone $R4
  !insertmacro MarkGone $R5
  ; The handles closed: marked files go now; after a problem, all of them stay.
  !insertmacro Let $R0
  !insertmacro Let $R1
  !insertmacro Let $R2
  !insertmacro Let $R3
  !insertmacro Let $R4
  !insertmacro Let $R5
  ${If} $R6 != ""
  ${AndIf} $R7 == 1
    MessageBox MB_OK|MB_ICONEXCLAMATION "The uninstall stopped and is incomplete: a file it had already marked for removal could not be kept and may be gone. Uninstall again." /SD IDOK
    SetErrorLevel 4
    Abort
  ${EndIf}
  ${If} $R6 != ""
    MessageBox MB_OK|MB_ICONEXCLAMATION "$R6" /SD IDOK
    SetErrorLevel 3
    Abort
  ${EndIf}
  ; Every exe should be gone now. One that is not: the uninstall is incomplete, said so, and the
  ; rest (the uninstaller, the entry in Settings) stays so it can run again.
  !insertmacro Left "$INSTDIR\${NAME}.exe"
  !insertmacro Left "$INSTDIR\${NAME}.exe.old"
  !insertmacro Left "$INSTDIR\${NAME}.exe.old2"
  !insertmacro Left "$INSTDIR\${CLI_NAME}.exe"
  !insertmacro Left "$INSTDIR\${CLI_NAME}.exe.old"
  !insertmacro Left "$INSTDIR\${CLI_NAME}.exe.old2"
  ${If} $R6 != ""
    MessageBox MB_OK|MB_ICONEXCLAMATION "The uninstall is incomplete: these are still there:$R6. Uninstall again." /SD IDOK
    SetErrorLevel 4
    Abort
  ${EndIf}
  ; Both exes are gone: the rest goes.
  Delete "$INSTDIR\${NAME}.exe.new"
  Delete "$INSTDIR\${CLI_NAME}.exe.new"
  Delete "$INSTDIR\LICENSE.txt"
  Delete "$INSTDIR\THIRD-PARTY-NOTICES.txt"
  Delete "$INSTDIR\uninstall.exe"
  Delete "$SMPROGRAMS\${NAME}.lnk"
  Delete "$SENDTO\${NAME}.lnk"
  RMDir "$INSTDIR"
  DeleteRegKey HKCU "${UNINSTALL_KEY}"
  ${If} ${FileExists} "$INSTDIR\${NAME}-data\*.*"
    DetailPrint "Your settings and undo journal were kept in $INSTDIR\${NAME}-data."
    MessageBox MB_OK|MB_ICONINFORMATION "${NAME} is uninstalled. Your settings and undo journal were kept in $INSTDIR\${NAME}-data. Delete that folder if you don't need them any more." /SD IDOK
  ${EndIf}
SectionEnd
