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
; Output directory and name
OutputDir=staging
OutputBaseFilename=datatree-setup-x86_64
SetupIconFile=assets\img\icon.ico
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
PrivilegesRequired=admin

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "contextmenu"; Description: "Add ""Scan with DataTree"" to Windows Explorer folder and drive context menus"; GroupDescription: "Windows Explorer Integration:"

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
