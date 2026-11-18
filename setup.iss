; setup.iss
; Build with Inno Setup Compiler (or `ISCC.exe setup.iss` from CLI)
;
; Expects, relative to this file's directory:
;   target\release\pyn.exe      <- built by `cargo build --release`
;   target\release\pyn-gui.exe  <- built by `cargo build --release`
;   config.example.yaml         <- default config template
;   logo.ico                    <- application icon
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
SetupIconFile=logo.ico
Compression=lzma
SolidCompression=yes
ChangesEnvironment=yes
ArchitecturesInstallIn64BitMode=x64compatible
UninstallDisplayIcon={app}\data\logo.ico
UninstallDisplayName=PYN - Process You Need
UninstallFilesDir={app}\data

[Components]
Name: "full"; Description: "Full Installation (CLI, Daemon & Desktop GUI)"; Flags: exclusive
Name: "gui"; Description: "GUI only (PYN Desktop Manager)"; Flags: exclusive
Name: "cli"; Description: "CLI only (Command Line Interface)"; Flags: exclusive

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut for PYN Manager"; GroupDescription: "Shortcuts:"; Components: full gui
Name: "pscompletion"; Description: "Enable PowerShell tab completion (sets your PowerShell execution policy to RemoteSigned)"; GroupDescription: "Command line:"; Components: full cli; Flags: unchecked

[Files]
; Core CLI & Background Daemon (always installed for all editions)
Source: "target\release\pyn.exe"; DestDir: "{app}"; Flags: ignoreversion
; Desktop GUI Executable (only installed for Full or GUI)
Source: "target\release\pyn-gui.exe"; DestDir: "{app}"; Flags: ignoreversion; Components: full gui
; Application icon
Source: "logo.ico"; DestDir: "{app}\data"; Flags: ignoreversion

[Dirs]
Name: "{app}\logs"; Flags: uninsneveruninstall
Name: "{app}\data"; Flags: uninsneveruninstall

[Icons]
; Start Menu & Windows Search shortcut: Typing "pyn" matches and opens the GUI directly
Name: "{autoprograms}\PYN"; Filename: "{app}\{#MyGuiExeName}"; IconFilename: "{app}\data\logo.ico"; Components: full gui
Name: "{autodesktop}\PYN"; Filename: "{app}\{#MyGuiExeName}"; IconFilename: "{app}\data\logo.ico"; Components: full gui; Tasks: desktopicon

[Run]
; 1. Clean up any previous service instance. `net stop` waits until the service has really stopped
;    (it drains managed apps first); `sc delete` would otherwise leave it "marked for deletion".
Filename: "{sys}\net.exe"; Parameters: "stop pyn"; Flags: runhidden waituntilterminated
Filename: "{sys}\sc.exe"; Parameters: "delete pyn"; Flags: runhidden waituntilterminated

; 2. Register and start background Windows Service (zero terminal windows, starts on boot)
Filename: "{sys}\sc.exe"; Parameters: "create pyn binPath= ""{app}\{#MyAppExeName} service"" start= auto DisplayName= ""PYN - Process You Need"""; Flags: runhidden waituntilterminated
; Restart the service automatically if it crashes or exits with an error (5s, 30s, then every 60s; counter resets daily).
Filename: "{sys}\sc.exe"; Parameters: "failure pyn reset= 86400 actions= restart/5000/restart/30000/restart/60000"; Flags: runhidden waituntilterminated
Filename: "{sys}\sc.exe"; Parameters: "failureflag pyn 1"; Flags: runhidden waituntilterminated
Filename: "{sys}\sc.exe"; Parameters: "start pyn"; Flags: runhidden

; 3. PowerShell tab completion (only when the user ticked the task: it changes the execution policy)
Filename: "{app}\{#MyAppExeName}"; Parameters: "completion --install"; Flags: runhidden; Components: full cli; Tasks: pscompletion
Filename: "powershell.exe"; Parameters: "-NoProfile -ExecutionPolicy Bypass -Command ""Set-ExecutionPolicy -Scope CurrentUser -ExecutionPolicy RemoteSigned -Force; $paths = @(\""{userdocs}\WindowsPowerShell\Microsoft.PowerShell_profile.ps1\"", \""{userdocs}\PowerShell\Microsoft.PowerShell_profile.ps1\""); foreach ($p in $paths) {{ $dir = Split-Path $p; if (!(Test-Path $dir)) {{ New-Item -ItemType Directory -Force -Path $dir | Out-Null }}; if (!(Test-Path $p)) {{ New-Item -ItemType File -Force -Path $p | Out-Null }}; if ((Get-Content $p -Raw -ErrorAction SilentlyContinue) -notmatch 'pyn completion') {{ Add-Content -Path $p -Value '`nif (Get-Command pyn -ErrorAction SilentlyContinue) {{{{ pyn completion powershell | Out-String | Invoke-Expression }}}} elseif (Test-Path \""{app}\pyn.exe\"") {{{{ & \""{app}\pyn.exe\"" completion powershell | Out-String | Invoke-Expression }}}}' }} }}"""; Flags: runhidden; Components: full cli; Tasks: pscompletion

; 4. Launch the desktop GUI on wizard completion (for Full or GUI)
Filename: "{app}\{#MyGuiExeName}"; Description: "Launch PYN Manager"; Flags: nowait postinstall skipifsilent; Components: full gui

[UninstallRun]
; Stop and remove the Windows Service before files get deleted
Filename: "{sys}\net.exe"; Parameters: "stop pyn"; Flags: runhidden waituntilterminated; RunOnceId: "StopPynService"
Filename: "{sys}\sc.exe"; Parameters: "delete pyn"; Flags: runhidden waituntilterminated; RunOnceId: "DeletePynService"

[UninstallDelete]
Type: files; Name: "{app}\{#MyAppExeName}"
Type: files; Name: "{app}\{#MyGuiExeName}"

[Code]
const
  EnvironmentKey = 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment';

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
