[Setup]
AppId={{019EB36D-2D44-7A10-A0D3-1DA29AA7865C}}
AppName=DataTree
AppVersion={#AppVersion}
AppPublisher=DataTree
AppPublisherURL=https://github.com/msandroid/DataTree
AppSupportURL=https://github.com/msandroid/DataTree/issues
AppUpdatesURL=https://github.com/msandroid/DataTree/releases
DefaultDirName={autopf}\DataTree
DefaultGroupName=DataTree
DisableProgramGroupPage=yes
LicenseFile=LICENSE
OutputDir=staging
OutputBaseFilename=datatree-setup-x86_64
SetupIconFile=assets\img\icon.ico
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
PrivilegesRequired=admin
ChangesEnvironment=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "contextmenu"; Description: "Add ""Scan with DataTree"" to Windows Explorer folder and drive context menus"; GroupDescription: "Windows Explorer Integration:"
Name: "addpath"; Description: "Add DataTree (datatree & datatree-mcp) to PATH for CLI and AI MCP servers"; GroupDescription: "Command Line & AI Integration:"

[Files]
Source: "target\release\datatree.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "target\release\edirstat.exe"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "target\release\datatree-mcp.exe"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist

[Icons]
Name: "{group}\DataTree"; Filename: "{app}\datatree.exe"; IconFilename: "{app}\datatree.exe"
Name: "{autodesktop}\DataTree"; Filename: "{app}\datatree.exe"; Tasks: desktopicon

[Registry]
Root: HKCR; Subkey: "Directory\shell\DataTree"; ValueType: string; ValueName: ""; ValueData: "Scan with DataTree"; Flags: uninsdeletekey; Tasks: contextmenu
Root: HKCR; Subkey: "Directory\shell\DataTree"; ValueType: string; ValueName: "Icon"; ValueData: """{app}\datatree.exe"",0"; Tasks: contextmenu
Root: HKCR; Subkey: "Directory\shell\DataTree\command"; ValueType: string; ValueName: ""; ValueData: """{app}\datatree.exe"" ""%V\."""; Tasks: contextmenu
Root: HKCR; Subkey: "Directory\Background\shell\DataTree"; ValueType: string; ValueName: ""; ValueData: "Scan with DataTree"; Flags: uninsdeletekey; Tasks: contextmenu
Root: HKCR; Subkey: "Directory\Background\shell\DataTree"; ValueType: string; ValueName: "Icon"; ValueData: """{app}\datatree.exe"",0"; Tasks: contextmenu
Root: HKCR; Subkey: "Directory\Background\shell\DataTree\command"; ValueType: string; ValueName: ""; ValueData: """{app}\datatree.exe"" ""%V\."""; Tasks: contextmenu
Root: HKCR; Subkey: "Drive\shell\DataTree"; ValueType: string; ValueName: ""; ValueData: "Scan with DataTree"; Flags: uninsdeletekey; Tasks: contextmenu
Root: HKCR; Subkey: "Drive\shell\DataTree"; ValueType: string; ValueName: "Icon"; ValueData: """{app}\datatree.exe"",0"; Tasks: contextmenu
Root: HKCR; Subkey: "Drive\shell\DataTree\command"; ValueType: string; ValueName: ""; ValueData: """{app}\datatree.exe"" ""%V\."""; Tasks: contextmenu

[Run]
Filename: "{app}\datatree.exe"; Description: "{cm:LaunchProgram,DataTree}"; Flags: nowait postinstall skipifsilent

[Code]
const
  EnvKey = 'SYSTEM\CurrentControlSet\Control\Session Manager\Environment';

procedure AddDirToPath(Dir: string);
var
  Paths: string;
begin
  if not RegQueryStringValue(HKLM, EnvKey, 'Path', Paths) then
    Paths := '';
  if Pos(';' + Uppercase(Dir) + ';', ';' + Uppercase(Paths) + ';') > 0 then
    Exit;
  if (Paths <> '') and (Paths[Length(Paths)] <> ';') then
    Paths := Paths + ';';
  Paths := Paths + Dir;
  RegWriteExpandStringValue(HKLM, EnvKey, 'Path', Paths);
end;

procedure RemoveDirFromPath(Dir: string);
var
  Paths, UpperPaths, Target: string;
  P: Integer;
begin
  if not RegQueryStringValue(HKLM, EnvKey, 'Path', Paths) then
    Exit;
  UpperPaths := ';' + Uppercase(Paths) + ';';
  Target := ';' + Uppercase(Dir) + ';';
  P := Pos(Target, UpperPaths);
  if P = 0 then
    Exit;
  Delete(Paths, P, Length(Dir) + 1);
  if (Length(Paths) > 0) and (Paths[1] = ';') then
    Delete(Paths, 1, 1);
  RegWriteExpandStringValue(HKLM, EnvKey, 'Path', Paths);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if (CurStep = ssPostInstall) and WizardIsTaskSelected('addpath') then
    AddDirToPath(ExpandConstant('{app}'));
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then
    RemoveDirFromPath(ExpandConstant('{app}'));
end;
