; setup.iss
; Build with Inno Setup Compiler (or `ISCC.exe setup.iss` from CLI)
;
; Expects, relative to this file's directory:
;   target\release\pyn.exe      <- built by `cargo build --release`
;   target\release\pyn-gui.exe  <- built by `cargo build --release`
;   assets\logo.ico             <- application icon
;
; Produces: Output\pyn-setup.exe

#define MyAppName "PYN"
; CI passes /DMyAppVersion=<tag version>; local builds fall back to this value.
#ifndef MyAppVersion
  #define MyAppVersion "1.0.0"
#endif
#define MyAppPublisher "PYN Contributors"
#define MyAppExeName "pyn.exe"
#define MyGuiExeName "pyn-gui.exe"
#define MyInstallDir "C:\pyn"

; Constant GUID across all releases of PYN
#define MyAppId "{{C8E2F1B0-7B7B-4C9C-9C2E-PYN000000001}"

[Setup]
AppId={#MyAppId}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppPublisher={#MyAppPublisher}
DefaultDirName={#MyInstallDir}
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableWelcomePage=no
WizardStyle=modern
PrivilegesRequired=admin
OutputDir=Output
OutputBaseFilename=pyn-setup
SetupIconFile=assets\logo.ico
Compression=lzma
SolidCompression=yes
ChangesEnvironment=yes
; pyn.exe is a 64-bit binary: refuse to install on 32-bit Windows instead of installing something that can't start.
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
; Icons come from the logo embedded in the executables (build.rs). Never point an icon at {app}\data: that
; folder is Administrators-only, so Explorer, Start and Settings (running as the user) would show a blank icon.
UninstallDisplayIcon={app}\{#MyAppExeName}
UninstallDisplayName=PYN - Process You Need
UninstallFilesDir={app}\data

[Components]
Name: "full"; Description: "Full Installation (CLI, Daemon & Desktop GUI)"; Flags: exclusive
Name: "gui"; Description: "GUI only (PYN Desktop Manager)"; Flags: exclusive
Name: "cli"; Description: "CLI only (Command Line Interface)"; Flags: exclusive

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut for PYN Manager"; GroupDescription: "Shortcuts:"; Components: full gui

[Files]
; Core CLI & Background Daemon (always installed for all editions)
Source: "target\release\pyn.exe"; DestDir: "{app}"; Flags: ignoreversion
; Desktop GUI Executable (only installed for Full or GUI)
Source: "target\release\pyn-gui.exe"; DestDir: "{app}"; Flags: ignoreversion; Components: full gui
; Upgrades from older versions left the icon in the Administrators-only data folder; it is no longer used.
[InstallDelete]
Type: files; Name: "{app}\data\logo.ico"

[Dirs]
Name: "{app}\logs"; Flags: uninsneveruninstall
Name: "{app}\data"; Flags: uninsneveruninstall

[Icons]
; Start Menu & Windows Search shortcut: Typing "pyn" matches and opens the GUI directly
Name: "{autoprograms}\PYN"; Filename: "{app}\{#MyGuiExeName}"; Components: full gui
Name: "{autodesktop}\PYN"; Filename: "{app}\{#MyGuiExeName}"; Components: full gui; Tasks: desktopicon

[Run]
; The service was already stopped in PrepareToInstall (before pyn.exe was replaced).

; 1. Register the Windows Service, or update an existing one in place. `create` fails harmlessly when it already
;    exists; `config` then always applies the current settings. Never delete + re-create: a service still open
;    somewhere (e.g. services.msc) stays "marked for deletion", the re-create fails and PYN is left without one.
;    The executable is quoted inside binPath (\"...\"), so a path with spaces can never be an unquoted service path.
Filename: "{sys}\sc.exe"; Parameters: "create pyn binPath= ""\""{app}\{#MyAppExeName}\"" service"" start= auto DisplayName= ""PYN - Process You Need"""; StatusMsg: "Registering the PYN service..."; Flags: runhidden waituntilterminated
Filename: "{sys}\sc.exe"; Parameters: "config pyn binPath= ""\""{app}\{#MyAppExeName}\"" service"" start= auto DisplayName= ""PYN - Process You Need"""; StatusMsg: "Registering the PYN service..."; Flags: runhidden waituntilterminated

; 2. Restart the service automatically if it crashes or exits with an error (5s, 30s, then every 60s; the counter
;    resets daily), then start it (it also starts on boot, with no terminal window).
Filename: "{sys}\sc.exe"; Parameters: "failure pyn reset= 86400 actions= restart/5000/restart/30000/restart/60000"; StatusMsg: "Setting up automatic restart..."; Flags: runhidden waituntilterminated
Filename: "{sys}\sc.exe"; Parameters: "failureflag pyn 1"; StatusMsg: "Setting up automatic restart..."; Flags: runhidden waituntilterminated
Filename: "{sys}\sc.exe"; Parameters: "start pyn"; StatusMsg: "Starting the PYN service..."; Flags: runhidden

; 3. PowerShell tab completion, always on for CLI installs. Adds a hook to the PowerShell profile of the account
;    running setup (idempotent); it never changes the execution policy.
Filename: "{app}\{#MyAppExeName}"; Parameters: "completion --install"; StatusMsg: "Installing PowerShell tab completion..."; Flags: runhidden waituntilterminated; Components: full cli

; 4. Launch the desktop GUI on wizard completion (for Full or GUI). Post-install entries run as the signed-in
;    user, not elevated; pyn-gui.exe's manifest is asInvoker, so no UAC prompt either way.
Filename: "{app}\{#MyGuiExeName}"; Description: "Launch PYN Manager"; Flags: nowait postinstall skipifsilent shellexec; Components: full gui

[UninstallRun]
; Stop and remove the Windows Service before files get deleted
Filename: "{sys}\net.exe"; Parameters: "stop pyn"; Flags: runhidden waituntilterminated; RunOnceId: "StopPynService"
Filename: "{sys}\sc.exe"; Parameters: "delete pyn"; Flags: runhidden waituntilterminated; RunOnceId: "DeletePynService"
; config.yaml is kept (like the data folder, so a reinstall keeps the projects); its grant for the group goes,
; before the group is deleted, while the name still resolves.
Filename: "{sys}\icacls.exe"; Parameters: """{app}\config.yaml"" /remove:g ""PYN Operators"""; Flags: runhidden waituntilterminated; RunOnceId: "RevokeOperatorsConfig"
; The group only exists for PYN.
Filename: "{sys}\net.exe"; Parameters: "localgroup ""PYN Operators"" /delete"; Flags: runhidden waituntilterminated; RunOnceId: "DeleteOperatorsGroup"

[UninstallDelete]
Type: files; Name: "{app}\{#MyAppExeName}"
Type: files; Name: "{app}\{#MyGuiExeName}"

[Code]
const
  EnvironmentKey = 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment';
  ServiceName = 'pyn';
  OperatorsGroup = 'PYN Operators';

function RunHidden(const Filename, Params: string): Integer;
var
  ResultCode: Integer;
begin
  if Exec(Filename, Params, '', SW_HIDE, ewWaitUntilTerminated, ResultCode) then
    Result := ResultCode
  else
    Result := -1;
end;

{ Folders at the root of C: let every signed-in user modify them. The install folder holds pyn.exe and
  config.yaml, and both decide what the SYSTEM service runs, so only SYSTEM and Administrators may change it;
  Users may read and execute. SIDs keep this independent of the Windows display language. The data folder
  keeps its own stricter permissions (set by the daemon, not inherited). }
function LockDownInstallDir(const Dir: string): Boolean;
begin
  Result := RunHidden(ExpandConstant('{sys}\icacls.exe'),
    '"' + Dir + '" /inheritance:r /grant:r *S-1-5-18:(OI)(CI)F *S-1-5-32-544:(OI)(CI)F *S-1-5-32-545:(OI)(CI)RX') = 0;
end;

function PowerShellExe: string;
begin
  Result := ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe');
end;

{ For a PowerShell single-quoted string. }
function PsQuote(const S: string): string;
begin
  Result := S;
  StringChangeEx(Result, '''', '''''', True);
  Result := '''' + Result + '''';
end;

{ A folder's owner can always rewrite its permissions, and folders at the root of C: can be created by any
  signed-in user. If someone other than SYSTEM, Administrators or TrustedInstaller owns the existing install
  folder or a file PYN runs or reads from it (pyn.exe, config.yaml, docker.yaml), or a link was planted there
  (a junction for logs or data redirects what the SYSTEM service writes), setup stops: that account could
  already have changed what PYN runs as SYSTEM. Returns '' when the folder is safe, else the reason. }
function CheckExistingInstallDir(const Dir: string): string;
var
  Script, ReportFile: string;
  Report: AnsiString;
  Code: Integer;
begin
  Result := '';
  ReportFile := ExpandConstant('{tmp}\pyn-owner-check.txt');
  DeleteFile(ReportFile);
  Script :=
    '$ErrorActionPreference = ''Stop''; $d = ' + PsQuote(Dir) + '; $out = ' + PsQuote(ReportFile) + '; ' +
    '$t = @(''S-1-5-18'', ''S-1-5-32-544'', ''S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464''); ' +
    '$bad = @(); ' +
    '$items = @($d) + @(@(''pyn.exe'', ''pyn-gui.exe'', ''config.yaml'', ''docker.yaml'', ''docker-compose.yml'', ''docker-compose.yaml'') | ' +
    'ForEach-Object { Join-Path $d $_ } | Where-Object { Test-Path -LiteralPath $_ }); ' +
    'foreach ($i in $items) { $o = (Get-Acl -LiteralPath $i).GetOwner([Security.Principal.SecurityIdentifier]).Value; ' +
    'if ($t -notcontains $o) { $bad += ($i + '' is owned by '' + $o) } }; ' +
    'foreach ($p in @($d, (Join-Path $d ''logs''), (Join-Path $d ''data''))) { if (Test-Path -LiteralPath $p) { ' +
    'Get-ChildItem -LiteralPath $p -Force | Where-Object { $_.Attributes -band [IO.FileAttributes]::ReparsePoint } | ' +
    'ForEach-Object { $bad += ($_.FullName + '' is a link'') } } }; ' +
    'if ($bad.Count -gt 0) { Set-Content -LiteralPath $out -Value ($bad -join [Environment]::NewLine); exit 3 }; exit 0';
  Code := RunHidden(PowerShellExe, '-NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "' + Script + '"');
  if Code = 0 then
    exit;
  if (Code = 3) and LoadStringFromFile(ReportFile, Report) then
    Result := 'Setup stopped: ' + Dir + ' already exists and is not controlled by Administrators only:' + #13#10 +
      Trim(Report) + #13#10#13#10 +
      'That account may already have changed what PYN would run as SYSTEM. Check the folder''s contents, ' +
      'then delete it (or make Administrators its owner) and run setup again.'
  else
    Result := 'Setup stopped: could not verify who owns ' + Dir + ' (check exit code ' + IntToStr(Code) + '). ' +
      'Make sure it is owned by Administrators, then run setup again.';
end;

{ Makes Administrators the owner of the install folder and of the files PYN runs or reads there, and drops every
  explicit permission entry on them, so no earlier owner keeps the implicit right to change permissions. The
  folder's whole permission list is replaced in one step (protected: SYSTEM and Administrators full, Users read
  and execute), so it is never open to other users in between. The data folder is left alone: the daemon sets its
  private permissions at every start (resetting it here would briefly let every user read the auth token). }
function TakeOverFile(const Item: string): Boolean;
var
  Icacls: string;
begin
  Icacls := ExpandConstant('{sys}\icacls.exe');
  Result := True;
  if FileExists(Item) then
    Result := (RunHidden(Icacls, '"' + Item + '" /setowner *S-1-5-32-544 /C') = 0) and
      (RunHidden(Icacls, '"' + Item + '" /reset /C') = 0);
end;

function TakeOverInstallDir(const Dir: string): Boolean;
var
  Icacls, Item, Script: string;
begin
  Icacls := ExpandConstant('{sys}\icacls.exe');
  Script :=
    '$ErrorActionPreference = ''Stop''; $a = Get-Acl -LiteralPath ' + PsQuote(Dir) + '; ' +
    '$a.SetSecurityDescriptorSddlForm(''D:PAI(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)'', ' +
    '[Security.AccessControl.AccessControlSections]::Access); Set-Acl -LiteralPath ' + PsQuote(Dir) + ' -AclObject $a';
  Result := (RunHidden(Icacls, '"' + Dir + '" /setowner *S-1-5-32-544 /C') = 0) and
    (RunHidden(PowerShellExe, '-NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "' + Script + '"') = 0);
  if not Result then
    exit;
  Result := TakeOverFile(AddBackslash(Dir) + 'pyn.exe') and TakeOverFile(AddBackslash(Dir) + 'pyn-gui.exe') and
    TakeOverFile(AddBackslash(Dir) + 'config.yaml') and TakeOverFile(AddBackslash(Dir) + 'docker.yaml') and
    TakeOverFile(AddBackslash(Dir) + 'docker-compose.yml') and TakeOverFile(AddBackslash(Dir) + 'docker-compose.yaml');
  Item := AddBackslash(Dir) + 'logs';
  if DirExists(Item) then
    Result := Result and (RunHidden(Icacls, '"' + Item + '" /setowner *S-1-5-32-544 /T /C') = 0);
end;

{ Windows can't replace a file a program is running from. Closes every PYN Manager (pyn-gui; closing one is
  harmless, and the path of an elevated GUI may be unreadable) and any pyn CLI (e.g. `pyn logs -f`) started from
  the install folder - a developer's pyn.exe elsewhere is left alone. The GUI is asked to close first; whatever
  still runs after 5 seconds is ended. The script uses only single quotes, so it fits in one double-quoted argument. }
procedure CloseRunningPyn(const Dir: string);
var
  Script: string;
begin
  Script :=
    '$d = ''' + AddBackslash(Dir) + '''; ' +
    'Get-Process -Name pyn-gui, pyn -ErrorAction SilentlyContinue | ' +
    'Where-Object { $_.ProcessName -eq ''pyn-gui'' -or ($_.Path -and $_.Path.StartsWith($d, [StringComparison]::OrdinalIgnoreCase)) } | ' +
    'ForEach-Object { if ($_.ProcessName -eq ''pyn-gui'') { [void]$_.CloseMainWindow() }; ' +
    'if (-not $_.WaitForExit(5000)) { Stop-Process -Id $_.Id -Force } }';
  RunHidden(ExpandConstant('{sys}\WindowsPowerShell\v1.0\powershell.exe'),
    '-NoProfile -NonInteractive -ExecutionPolicy Bypass -Command "' + Script + '"');
end;

{ Members of this local group control PYN without a UAC prompt: PYN Manager, the pyn CLI in a normal terminal,
  CI accounts. The daemon (pyn-core path.rs, pyn-daemon windows_service.rs) grants the group access to the data
  folder and to the service whenever it starts. Members can make the SYSTEM service run any program, so the
  group is as powerful as Administrators: only the installing account is added here; CI accounts are added on
  purpose by an administrator (net localgroup "PYN Operators" <account> /add). }
procedure SetupOperatorsGroup(const Dir: string);
var
  NetExe, Account, Config: string;
begin
  NetExe := ExpandConstant('{sys}\net.exe');
  { Fails harmlessly when the group already exists. }
  RunHidden(NetExe, 'localgroup "' + OperatorsGroup + '" /add /comment:"Can control PYN without administrator rights. Members can run programs as SYSTEM through PYN."');
  Account := ExpandConstant('{username}');
  if GetEnv('USERDOMAIN') <> '' then
    Account := GetEnv('USERDOMAIN') + '\' + Account;
  { Fails harmlessly when the account is already a member. }
  RunHidden(NetExe, 'localgroup "' + OperatorsGroup + '" "' + Account + '" /add');

  { Settings > Defaults writes config.yaml; everything else in the PYN folder stays Administrators-only. }
  Config := AddBackslash(Dir) + 'config.yaml';
  if not FileExists(Config) then
    SaveStringToFile(Config, '', False);
  RunHidden(ExpandConstant('{sys}\icacls.exe'), '"' + Config + '" /grant "' + OperatorsGroup + ':(M)"');
end;

var
  PreparePage: TOutputMarqueeProgressWizardPage;
  PrepareDone: Boolean;
  PrepareError: string;

procedure ShowPrepareStep(const Text: string);
begin
  if PreparePage <> nil then
  begin
    PreparePage.SetText(Text, '');
    PreparePage.Animate;
  end;
end;

{ Everything that must happen before files are copied. Runs once: from the Install click (with the progress
  page) or, when no page was shown (silent installs), from PrepareToInstall. Returns an error message or ''. }
function PrepareSystem: string;
var
  AppDir: string;
begin
  Result := '';
  AppDir := ExpandConstant('{app}');

  { An upgrade replaces pyn.exe, which the running service holds open. net stop waits while the service drains
    its apps (they come back when it starts again); on a first install there is no service and it just fails. }
  ShowPrepareStep('Stopping the PYN service (running apps are given time to finish)...');
  RunHidden(ExpandConstant('{sys}\net.exe'), 'stop ' + ServiceName);

  ShowPrepareStep('Closing PYN Manager and pyn commands...');
  CloseRunningPyn(AppDir);

  { Lock the folder before the files land in it, so they are never writable by other users, not even briefly. }
  ShowPrepareStep('Securing ' + AppDir + '...');
  if DirExists(AppDir) then
  begin
    Result := CheckExistingInstallDir(AppDir);
    if Result <> '' then
      exit;
  end;
  if not ForceDirectories(AppDir) then
  begin
    Result := 'Could not create ' + AppDir + '.';
    exit;
  end;
  if not TakeOverInstallDir(AppDir) then
  begin
    Result := 'Could not make Administrators the owner of ' + AppDir + ' and its files (icacls failed). ' +
      'Setup stopped so that PYN, which runs as SYSTEM, is never installed in a folder another account controls.';
    exit;
  end;
  if not LockDownInstallDir(AppDir) then
  begin
    Result := 'Could not restrict the permissions of ' + AppDir + ' (icacls failed). ' +
      'Setup stopped so that PYN, which runs as SYSTEM, is never installed in a folder other users can modify.';
    exit;
  end;

  ShowPrepareStep('Adding your account to "' + OperatorsGroup + '"...');
  SetupOperatorsGroup(AppDir);
end;

procedure RunPrepareOnce;
begin
  if not PrepareDone then
  begin
    PrepareError := PrepareSystem;
    PrepareDone := True;
  end;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  RunPrepareOnce;
  Result := PrepareError;
end;

procedure EnvAddPath(Path: string);
var
  Paths: string;
begin
  if not RegQueryStringValue(HKEY_LOCAL_MACHINE, EnvironmentKey, 'Path', Paths) then
    Paths := '';

  if Pos(';' + Uppercase(Path) + ';', ';' + Uppercase(Paths) + ';') > 0 then
    exit;

  if (Paths <> '') and (Paths[Length(Paths)] <> ';') then
    Paths := Paths + ';';
  Paths := Paths + Path;

  if not RegWriteStringValue(HKEY_LOCAL_MACHINE, EnvironmentKey, 'Path', Paths) then
    MsgBox('Could not update PATH automatically. Add "' + Path + '" to your system PATH manually.', mbInformation, MB_OK);
end;

procedure EnvRemovePath(Path: string);
var
  Paths: string;
  P: Integer;
begin
  if not RegQueryStringValue(HKEY_LOCAL_MACHINE, EnvironmentKey, 'Path', Paths) then
    exit;

  P := Pos(';' + Uppercase(Path) + ';', ';' + Uppercase(Paths) + ';');
  if P = 0 then
    exit;

  Delete(Paths, P, Length(Path) + 1);
  RegWriteStringValue(HKEY_LOCAL_MACHINE, EnvironmentKey, 'Path', Paths);
end;

procedure InitializeWizard;
begin
  WizardForm.TypesCombo.Visible := False;
  WizardForm.ComponentsList.Top := WizardForm.TypesCombo.Top;
  WizardForm.ComponentsList.Height := WizardForm.ComponentsList.Height + WizardForm.TypesCombo.Height;
  PreparePage := CreateOutputMarqueeProgressPage('Preparing to Install', 'Getting this computer ready for PYN.');
end;

procedure ComponentsListClick(Sender: TObject);
begin
  WizardForm.NextButton.Enabled := WizardIsComponentSelected('full') or WizardIsComponentSelected('gui') or WizardIsComponentSelected('cli');
end;

procedure CurPageChanged(CurPageID: Integer);
begin
  if CurPageID = wpSelectComponents then
  begin
    WizardForm.ComponentsList.OnClick := @ComponentsListClick;
    WizardForm.NextButton.Enabled := WizardIsComponentSelected('full') or WizardIsComponentSelected('gui') or WizardIsComponentSelected('cli');
  end;
end;

function NextButtonClick(CurPageID: Integer): Boolean;
begin
  Result := True;
  if CurPageID = wpSelectComponents then
  begin
    if (not WizardIsComponentSelected('full')) and (not WizardIsComponentSelected('gui')) and (not WizardIsComponentSelected('cli')) then
    begin
      MsgBox('Please select an installation option to continue.', mbError, MB_OK);
      Result := False;
    end;
  end
  else if CurPageID = wpReady then
  begin
    { Shown instead of the blank "Preparing to Install" page; an error is reported by PrepareToInstall. }
    PreparePage.Show;
    try
      RunPrepareOnce;
    finally
      PreparePage.Hide;
    end;
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
  begin
    EnvAddPath(ExpandConstant('{app}'));
  end;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then
  begin
    EnvRemovePath(ExpandConstant('{app}'));
  end;
end;
