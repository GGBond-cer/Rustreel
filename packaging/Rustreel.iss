; Rustreel Inno Setup 6 安装脚本
; 用法：先用 scripts\package-portable.ps1 生成 dist\Rustreel-<版本>\，再 ISCC packaging\Rustreel.iss
; 不做代码签名，不启用 UPX 压缩。

#define MyAppName "Rustreel"
#define MyAppVersion "1.1.16"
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
Type: files; Name: "{app}\Rustreel.log"
Type: files; Name: "{app}\Rustreel.log.prev"
Type: files; Name: "{app}\douyin-rs.log"
Type: files; Name: "{app}\douyin-rs.log.prev"

#ifndef MyDataDirName
  #define MyDataDirName "Rustreel"
#endif
#ifndef MyLegacyDataDirName
  #define MyLegacyDataDirName "douyin-rs"
#endif

[Code]
function InitializeSetup(): Boolean;
begin
  { 安装/更新期间持有该互斥量：若旧卸载器被 Setup 触发，它能据此识别为更新并跳过用户数据清理 }
  CreateMutex('RustreelSetupInProgress');
  Result := True;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  DataDir: String;
begin
  if CurUninstallStep = usUninstall then
  begin
    { 更新/覆盖安装过程中不清理数据目录，保留登录态与设置；仅在用户独立卸载时全清 }
    if CheckForMutexes('RustreelSetupInProgress') then
      exit;
    { 卸载时清除应用运行期在本地生成的全部用户数据（登录态、设置、缓存、更新下载缓存）；目录不存在则无操作，失败不弹窗不报错 }
    DataDir := ExpandConstant('{localappdata}\{#MyDataDirName}');
    DelTree(DataDir, True, True, True);
    { 同时清理旧版数据目录名 douyin-rs（新版本首次启动会自动改名迁移，这里兜底未启动过就卸载的情况） }
    DataDir := ExpandConstant('{localappdata}\{#MyLegacyDataDirName}');
    DelTree(DataDir, True, True, True);
  end;
end;
