; Inno Setup 6 installer script for Landdive (LDive) — Windows x86_64.
;
; Commercial-ready installer supporting:
; - Per-user (default, no UAC prompt) and per-machine (/ALLUSERS or interactive) installs
; - English + Simplified Chinese wizard (gracefully enabled when ChineseSimplified.isl exists)
; - Start Menu shortcut, optional Desktop shortcut, optional Launch at Windows Startup, optional PATH entry
; - Silent self-update handoff via /WAITPID=<pid> (polls until old process exits) and /RESTARTLANDDIVE=1
; - Optional Authenticode signing integration hooks (Azure Trusted Signing / SignTool)
;
; Code Signing Integration (optional):
;   Pass /S"landdive_signtool=..." to ISCC.exe and uncomment SignTool / SignedUninstaller below:
;     1) Azure Trusted Signing (TrustedSigningClient / SignTool + Azure.CodeSigning.Dlib.dll):
;        iscc /S"landdive_signtool=signtool.exe sign /v /fd SHA256 /tr http://timestamp.acs.microsoft.com /td SHA256 /dlib Azure.CodeSigning.Dlib.dll /dmdf metadata.json $f" ^
;             /DAppVersion=0.17.0 /DNumericVersion=0.17.0.0 packaging\windows\landdive.iss
;     2) Standard EV / OV Code Signing Certificate (SignTool.exe):
;        iscc /S"landdive_signtool=signtool.exe sign /v /fd SHA256 /tr http://timestamp.digicert.com /td SHA256 /f cert.pfx /p <password> $f" ^
;             /DAppVersion=0.17.0 /DNumericVersion=0.17.0.0 packaging\windows\landdive.iss

#ifndef AppVersion
  #define AppVersion "0.17.0"
#endif
#ifndef NumericVersion
  #define NumericVersion "0.17.0.0"
#endif
#ifndef BinDir
  #define BinDir "..\..\target\release"
#endif
#ifndef OutputDir
  #define OutputDir "..\..\dist"
#endif

#define AppName "Landdive"
#define AppShortName "LDive"
#define AppPublisher "Landdive"
#define AppURL "https://github.com/JonePoon/landdive"
#define AppUserModelId "com.landdive.desktop"

[Setup]
; Dedicated Landdive AppId GUID (independent from upstream Freefall).
AppId={{B95218DE-FC31-492F-9FEE-72120A4F50EB}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppPublisher}
AppPublisherURL={#AppURL}
AppSupportURL={#AppURL}/issues
AppUpdatesURL={#AppURL}/releases
VersionInfoVersion={#NumericVersion}
VersionInfoProductName={#AppName} ({#AppShortName})
VersionInfoProductVersion={#NumericVersion}
VersionInfoDescription={#AppName} Windows Installer
VersionInfoCopyright=Copyright (c) 2026 Landdive Contributors; Portions Copyright (c) 2026 Ivan Malison (MIT License)
DefaultDirName={autopf}\{#AppName}
DefaultGroupName={#AppName}
DisableProgramGroupPage=yes
LicenseFile=..\..\LICENSE
SetupIconFile=..\landdive.ico
UninstallDisplayIcon={app}\landdive.exe
UninstallDisplayName={#AppName}
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog commandline
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
ChangesEnvironment=yes
CloseApplications=yes
CloseApplicationsFilter=landdive.exe
RestartApplications=no
OutputDir={#OutputDir}
OutputBaseFilename=Landdive-{#AppVersion}-x86_64-setup
; Uncomment when invoking ISCC with /S"landdive_signtool=..." (Azure Trusted Signing or SignTool):
; SignTool=landdive_signtool
; SignedUninstaller=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
#if FileExists(AddBackslash(CompilerPath) + "Languages\ChineseSimplified.isl")
Name: "chinesesimplified"; MessagesFile: "compiler:Languages\ChineseSimplified.isl"
#endif

[CustomMessages]
english.TaskAddToPath=Add Landdive to &PATH (for PowerShell and terminal commands)
english.TaskAutoStart=Start Landdive &automatically when signing in to Windows
english.TaskGroupOptions=Additional options:
english.ShortcutComment=Launch Landdive (LDive) floating desktop agent
#if FileExists(AddBackslash(CompilerPath) + "Languages\ChineseSimplified.isl")
chinesesimplified.TaskAddToPath=将 Landdive 添加到系统 &PATH（支持终端命令行调用）
chinesesimplified.TaskAutoStart=开机自动启动 Landdive (&A)
chinesesimplified.TaskGroupOptions=附加选项:
chinesesimplified.ShortcutComment=启动 Landdive (LDive) Windows 桌面视觉助手
#endif

[Tasks]
Name: "addtopath"; Description: "{cm:TaskAddToPath}"; GroupDescription: "{cm:TaskGroupOptions}"
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "autostart"; Description: "{cm:TaskAutoStart}"; GroupDescription: "{cm:TaskGroupOptions}"; Flags: unchecked

[Files]
Source: "{#BinDir}\landdive.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\THIRD_PARTY_NOTICES.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
; Launch landdive.exe with no arguments so the Windows floating control bar starts cleanly without a console window.
Name: "{autoprograms}\{#AppName}"; Filename: "{app}\landdive.exe"; WorkingDir: "{app}"; Comment: "{cm:ShortcutComment}"; AppUserModelID: "{#AppUserModelId}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\landdive.exe"; WorkingDir: "{app}"; Comment: "{cm:ShortcutComment}"; AppUserModelID: "{#AppUserModelId}"; Tasks: desktopicon

[Registry]
Root: HKA; Subkey: "Software\Microsoft\Windows\CurrentVersion\App Paths\landdive.exe"; ValueType: string; ValueName: ""; ValueData: "{app}\landdive.exe"; Flags: uninsdeletekey
Root: HKA; Subkey: "Software\Microsoft\Windows\CurrentVersion\App Paths\landdive.exe"; ValueType: string; ValueName: "Path"; ValueData: "{app}"
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "{#AppName}"; ValueData: """{app}\landdive.exe"""; Flags: uninsdeletevalue; Tasks: autostart

[Run]
Filename: "{app}\landdive.exe"; Description: "{cm:LaunchProgram,{#StringChange(AppName, '&', '&&')}}"; Flags: nowait postinstall skipifsilent

[Code]
const
  SYNCHRONIZE = $00100000;
  PROCESS_QUERY_LIMITED_INFORMATION = $00001000;
  WAIT_OBJECT_0 = $00000000;
  STILL_ACTIVE = 259;
  WAITPID_POLL_SLICE_MS = 200;
  WAITPID_MAX_WAIT_MS = 30000;

function OpenProcess(dwDesiredAccess: DWORD; bInheritHandle: BOOL; dwProcessId: DWORD): THandle;
  external 'OpenProcess@kernel32.dll stdcall';
function WaitForSingleObject(hHandle: THandle; dwMilliseconds: DWORD): DWORD;
  external 'WaitForSingleObject@kernel32.dll stdcall';
function GetExitCodeProcess(hProcess: THandle; var lpExitCode: DWORD): BOOL;
  external 'GetExitCodeProcess@kernel32.dll stdcall';
function CloseHandle(hObject: THandle): BOOL;
  external 'CloseHandle@kernel32.dll stdcall';

function ParseWaitPidParam(): DWORD;
var
  RawPid: string;
  Parsed: Integer;
begin
  RawPid := Trim(ExpandConstant('{param:WAITPID|0}'));
  Parsed := StrToIntDef(RawPid, 0);
  if Parsed > 0 then
    Result := DWORD(Parsed)
  else
    Result := 0;
end;

function ShouldRestartLanddive(): Boolean;
var
  RawFlag: string;
begin
  RawFlag := Trim(ExpandConstant('{param:RESTARTLANDDIVE|0}'));
  Result :=
    (RawFlag = '1') or
    (CompareText(RawFlag, 'true') = 0) or
    (CompareText(RawFlag, 'yes') = 0);
end;

procedure WaitForTargetPidIfSpecified();
var
  Pid: DWORD;
  ProcHandle: THandle;
  WaitResult: DWORD;
  ExitCode: DWORD;
  ElapsedMs: Integer;
begin
  Pid := ParseWaitPidParam();
  if Pid = 0 then
    Exit;

  Log(Format('Landdive updater requested /WAITPID=%d; waiting for previous process to exit.', [Pid]));
  ProcHandle := OpenProcess(SYNCHRONIZE or PROCESS_QUERY_LIMITED_INFORMATION, False, Pid);
  if ProcHandle = 0 then
  begin
    Log(Format('PID %d is already closed or inaccessible; continuing installation.', [Pid]));
    Exit;
  end;

  try
    ElapsedMs := 0;
    while ElapsedMs < WAITPID_MAX_WAIT_MS do
    begin
      WaitResult := WaitForSingleObject(ProcHandle, WAITPID_POLL_SLICE_MS);
      if WaitResult = WAIT_OBJECT_0 then
      begin
        Log(Format('PID %d exited cleanly after %d ms.', [Pid, ElapsedMs]));
        Break;
      end;

      if GetExitCodeProcess(ProcHandle, ExitCode) then
      begin
        if ExitCode <> STILL_ACTIVE then
        begin
          Log(Format('PID %d reported exit code %d; continuing.', [Pid, ExitCode]));
          Break;
        end;
      end;

      ElapsedMs := ElapsedMs + WAITPID_POLL_SLICE_MS;
    end;

    if ElapsedMs >= WAITPID_MAX_WAIT_MS then
      Log(Format('Timed out waiting %d ms for PID %d; proceeding with installation.', [WAITPID_MAX_WAIT_MS, Pid]));
  finally
    CloseHandle(ProcHandle);
  end;

  { Brief grace period for Windows to release image file locks after process termination. }
  Sleep(250);
end;

procedure RestartLanddiveIfRequested();
var
  ExePath: string;
  ResultCode: Integer;
begin
  if not ShouldRestartLanddive() then
    Exit;

  ExePath := ExpandConstant('{app}\landdive.exe');
  if not FileExists(ExePath) then
  begin
    Log('Skipping /RESTARTLANDDIVE=1 because executable was not found: ' + ExePath);
    Exit;
  end;

  Log('Restarting Landdive via /RESTARTLANDDIVE=1: ' + ExePath);
  if not Exec(ExePath, '', ExpandConstant('{app}'), SW_SHOWNORMAL, ewNoWait, ResultCode) then
    Log(Format('Failed to relaunch Landdive (error code %d).', [ResultCode]));
end;

function InitializeSetup(): Boolean;
begin
  WaitForTargetPidIfSpecified();
  Result := True;
end;

procedure GetEnvKey(var RootKey: Integer; var SubKey: string);
begin
  if IsAdminInstallMode then
  begin
    RootKey := HKEY_LOCAL_MACHINE;
    SubKey := 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment';
  end
  else
  begin
    RootKey := HKEY_CURRENT_USER;
    SubKey := 'Environment';
  end;
end;

function NormalizePathEntry(const Value: string): string;
begin
  Result := Trim(Value);
  while (Length(Result) > 1) and (Result[Length(Result)] = '\') do
    Delete(Result, Length(Result), 1);
end;

procedure EnvAddPath(const Dir: string);
var
  RootKey: Integer;
  SubKey, Paths, Remaining, Entry, NormDir: string;
  SepPos: Integer;
begin
  GetEnvKey(RootKey, SubKey);
  if not RegQueryStringValue(RootKey, SubKey, 'Path', Paths) then
    Paths := '';

  NormDir := NormalizePathEntry(Dir);
  Remaining := Paths;
  while Remaining <> '' do
  begin
    SepPos := Pos(';', Remaining);
    if SepPos > 0 then
    begin
      Entry := Copy(Remaining, 1, SepPos - 1);
      Delete(Remaining, 1, SepPos);
    end
    else
    begin
      Entry := Remaining;
      Remaining := '';
    end;

    if CompareText(NormalizePathEntry(Entry), NormDir) = 0 then
      Exit;
  end;

  if (Paths <> '') and (Paths[Length(Paths)] <> ';') then
    Paths := Paths + ';';
  Paths := Paths + Dir;

  RegWriteExpandStringValue(RootKey, SubKey, 'Path', Paths);
end;

procedure EnvRemovePath(const Dir: string);
var
  RootKey: Integer;
  SubKey, Paths, Remaining, Entry, Updated, NormDir: string;
  SepPos: Integer;
  Changed: Boolean;
begin
  GetEnvKey(RootKey, SubKey);
  if not RegQueryStringValue(RootKey, SubKey, 'Path', Paths) then
    Exit;

  NormDir := NormalizePathEntry(Dir);
  Remaining := Paths;
  Updated := '';
  Changed := False;

  while Remaining <> '' do
  begin
    SepPos := Pos(';', Remaining);
    if SepPos > 0 then
    begin
      Entry := Copy(Remaining, 1, SepPos - 1);
      Delete(Remaining, 1, SepPos);
    end
    else
    begin
      Entry := Remaining;
      Remaining := '';
    end;

    if CompareText(NormalizePathEntry(Entry), NormDir) = 0 then
    begin
      Changed := True;
    end
    else if Entry <> '' then
    begin
      if Updated <> '' then
        Updated := Updated + ';';
      Updated := Updated + Entry;
    end;
  end;

  if Changed then
    RegWriteExpandStringValue(RootKey, SubKey, 'Path', Updated);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssInstall then
    WaitForTargetPidIfSpecified()
  else if (CurStep = ssPostInstall) and WizardIsTaskSelected('addtopath') then
    EnvAddPath(ExpandConstant('{app}'))
  else if CurStep = ssDone then
    RestartLanddiveIfRequested();
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then
    EnvRemovePath(ExpandConstant('{app}'));
end;
