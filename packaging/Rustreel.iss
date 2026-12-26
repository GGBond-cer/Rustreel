; Rustreel Inno Setup 6 安装脚本
; 用法：先用 scripts\package-portable.ps1 生成 dist\Rustreel-<版本>\，再 ISCC packaging\Rustreel.iss
; 不做代码签名，不启用 UPX 压缩。

#define MyAppName "Rustreel"
#define MyAppVersion "1.1.15"
#define MyAppExeName "Rustreel.exe"

[Setup]
AppId={{8E3B2C51-6F4D-4A0E-9C7B-2D5E1F0A9B3C}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
OutputDir=..\dist
OutputBaseFilename=Rustreel-Setup-{#MyAppVersion}
Compression=lzma2
SolidCompression=yes
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=lowest
WizardStyle=modern
SetupIconFile=..\icons\rustreel.ico
UninstallDisplayName={#MyAppName}
UninstallDisplayIcon={app}\Rustreel.exe

[Languages]
Name: "chinesesimp"; MessagesFile: "ChineseSimplified.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "创建桌面快捷方式"; GroupDescription: "附加入口:"; Flags: unchecked

[Files]
Source: "..\dist\Rustreel-{#MyAppVersion}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{autoprograms}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "启动 {#MyAppName}"; Flags: nowait postinstall skipifsilent

[UninstallDelete]
Type: files; Name: "{app}\douyin-rs.log"
Type: files; Name: "{app}\douyin-rs.log.prev"