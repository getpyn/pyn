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
#define MyAppVersion "1.0.0"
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
Filename: "{sys}\sc.exe"; Parameters: "create pyn binPath= ""{app}\{#MyAppExeName} service"" start= auto DisplayName= ""PYN - Process You Need"""; StatusMsg: "Registering the PYN service..."; Flags: runhidden waituntilterminated
Filename: "{sys}\sc.exe"; Parameters: "config pyn binPath= ""{app}\{#MyAppExeName} service"" start= auto DisplayName= ""PYN - Process You Need"""; StatusMsg: "Registering the PYN service..."; Flags: runhidden waituntilterminated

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
  if not ForceDirectories(AppDir) then
  begin
    Result := 'Could not create ' + AppDir + '.';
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
