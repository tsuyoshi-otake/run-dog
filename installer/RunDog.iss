; Per-user, unsigned installer for RunDog.
; The release workflow invokes ISCC with /DAppVersion=X.Y.Z.

#ifndef AppVersion
  #define AppVersion "1.1.51"
#endif

#ifndef UpdateRepository
  #define UpdateRepository "tsuyoshi-otake/run-dog"
#endif

#define AppName "RunDog"
#define AppPublisher "tsuyoshi-otake"
#define AppExeName "RunDog.exe"

[Setup]
AppId={{9A37D507-7198-4BEB-8F84-9B95443C653C}
AppName={#AppName}
AppVersion={#AppVersion}
AppPublisher={#AppPublisher}
AppUpdatesURL=https://github.com/{#UpdateRepository}/releases
DefaultDirName={localappdata}\Programs\RunDog
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
OutputDir=..\dist
OutputBaseFilename=RunDog-Setup-x64
Compression=lzma2/ultra64
SolidCompression=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
UninstallDisplayIcon={app}\{#AppExeName}
SetupIconFile=..\assets\rundog.ico
CloseApplications=yes
CloseApplicationsFilter={#AppExeName}
RestartApplications=no

[Files]
Source: "..\target\release\{#AppExeName}"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\RunDog"; Filename: "{app}\{#AppExeName}"
Name: "{autodesktop}\RunDog"; Filename: "{app}\{#AppExeName}"

[Run]
; Always start the resident application after installation, including a silent
; in-app upgrade. The updater starts Setup with CreateProcess after SHA-256
; verification, then asks the existing instance to close.
Filename: "{app}\{#AppExeName}"; Flags: nowait

; RunDog-owned cache only. Do not name Claude or Codex homes here.
[UninstallDelete]
Type: filesandordirs; Name: "{localappdata}\RunDog"
; Data root of RunDog 1.1.56 and earlier, under the former publisher folder.
Type: filesandordirs; Name: "{localappdata}\SystemExe\RunDog"

[Code]
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usUninstall then
  begin
    RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'RunDog');
    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\RunDog');
    { Left only when a start was interrupted mid-migration. }
    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\RunDog.migrating');
    { Settings key of RunDog 1.1.56 and earlier. Its parent is shared with
      other products, so it goes only when nothing else is left in it. }
    RegDeleteKeyIncludingSubkeys(HKCU, 'Software\SystemExe\RunDog');
    RegDeleteKeyIfEmpty(HKCU, 'Software\SystemExe');
  end;
  if CurUninstallStep = usPostUninstall then
  begin
    { [UninstallDelete] has removed the legacy data root by now. RemoveDir
      deletes the former publisher folder only when it is empty. }
    RemoveDir(ExpandConstant('{localappdata}\SystemExe'));
  end;
end;
