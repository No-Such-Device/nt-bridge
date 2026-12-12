[Setup]
AppId=NoSuchDevice.NTBridge
AppName=NT Bridge
AppVersion={#Version}
AppPublisher=No Such Device
AppPublisherURL=https://github.com/No-Such-Device/nt-bridge
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=lowest
DefaultDirName={localappdata}\Programs\NT Bridge
DisableProgramGroupPage=yes
WizardStyle=modern
SetupIconFile=nt-bridge.ico
UninstallDisplayIcon={app}\NT Bridge.exe
AppMutex=Local\NoSuchDevice.NTBridge
OutputDir=..\..\dist
OutputBaseFilename=nt-bridge-v{#Version}-windows-x86_64-setup
Compression=lzma2

[Files]
Source: "..\..\target\release\NT Bridge.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\target\release\nt-bridge.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"
Source: "..\..\README.md"; DestDir: "{app}"

[Icons]
Name: "{userprograms}\NT Bridge"; Filename: "{app}\NT Bridge.exe"

[Run]
Filename: "{app}\NT Bridge.exe"; Description: "Start NT Bridge"; Flags: nowait postinstall skipifsilent

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueName: "NT Bridge"; ValueType: none; Flags: uninsdeletevalue
Root: HKCU; Subkey: "Software\NoSuchDevice\NT Bridge"; Flags: uninsdeletekey
