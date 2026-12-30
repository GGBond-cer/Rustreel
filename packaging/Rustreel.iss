; Rustreel Inno Setup 6 安装脚本
; 用法：先用 scripts\package-portable.ps1 生成 dist\Rustreel-<版本>\，再 ISCC packaging\Rustreel.iss
; 不做代码签名，不启用 UPX 压缩。

#define MyAppName "Rustreel"
#define MyAppVersion "1.1.27"
#define MyAppExeName "Rustreel.exe"

[Setup]
AppId={{8E3B2C51-6F4D-4A0E-9C7B-2D5E1F0A9B3C}
AppName={#MyAppName}
AppVersion={#MyAppVersion}
AppVerName={#MyAppName} {#MyAppVersion}
DefaultDirName={autopf}\{#MyAppName}
DefaultGroupName={#MyAppName}
DisableProgramGroupPage=yes
DisableDirPage=no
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
; 桌面快捷方式：勾选安装任务时创建；覆盖安装/自动更新时若桌面已存在同名快捷方式，也刷新其目标为安装目录
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Check: ShouldCreateDesktopIcon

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
function RegisterWindowMessageW(lpString: String): UINT; external 'RegisterWindowMessageW@user32.dll stdcall';

const
  WM_CLOSE = 16;
  INSTALLER_QUIT_MESSAGE = 'Rustreel.InstallerQuitForUpdate';
  APP_SINGLE_INSTANCE_MUTEX = 'Local\Rust-DY_SingleInstance';
  { 仅备份根目录下关键小状态文件白名单，禁止 /E 递归复制 image_cache / updates / webview2-profile 等可再生缓存与锁文件 }
  STATE_BACKUP_FILES =
    'login.json guard.json device.json prefs.json window.json ' +
    'search_history.json feed_cache.json feed_seen.json device_resume.json ' +
    'loudness_cache.json interp_flow_cache.json live_recent.json ' +
    'reply_verify_cooldown.json reports.jsonl ' +
    'im_chats_cache.json im_hist_cache.json im_users_cache.json im_emojis_cache.json ' +
    'update_api_cache.json';
  STATE_RESTORE_FAIL_EXIT_CODE = 1001;

var
  StateDir: String;
  StateBackupDir: String;
  StateBackupNewDir: String;
  StateBackupOldDir: String;
  StateBackupDone: Boolean;
  StateBackupCreatedThisRun: Boolean;
  StateRestoreAttempted: Boolean;
  StateRestoreDone: Boolean;
  StateRestoreFailed: Boolean;
  HadLoginBeforeBackup: Boolean;
  HadGuardBeforeBackup: Boolean;
  HadDeviceBeforeBackup: Boolean;
  HadPrefsBeforeBackup: Boolean;
  HadProfileBeforeBackup: Boolean;
  ClearUserData: Boolean;

function ProfileDirPresent(BaseDir: String): Boolean;
begin
  Result := DirExists(BaseDir + '\webview2-profile\EBWebView');
end;

{ 复制同源 WebView2 Profile（含 Cookies / Local Storage / 安全 SDK 素材）。
  仅复制 Profile 本身，不触碰 image_cache 等可再生缓存；旧实例已退出后再调用。 }
function CopyProfileDir(SrcBase, DstBase: String; NoOverwrite: Boolean): Boolean;
var
  RC: Integer;
  Params: String;
begin
  Result := True;
  if not ProfileDirPresent(SrcBase) then
    exit;
  Params := '"' + SrcBase + '\webview2-profile" "' + DstBase + '\webview2-profile" /E';
  if NoOverwrite then
    Params := Params + ' /XO';
  Params := Params + ' /COPY:DAT /R:2 /W:2 /XJ /NFL /NDL /NJH /NJS /NP';
  RC := -1;
  if not Exec('robocopy.exe', Params, '', SW_HIDE, ewWaitUntilTerminated, RC) then
  begin
    Log('ERROR: profile backup/restore robocopy could not start');
    Result := False;
    exit;
  end;
  Log('Profile robocopy: ' + SrcBase + '\webview2-profile -> ' + DstBase + '\webview2-profile exit=' + IntToStr(RC));
  Result := (RC >= 0) and (RC < 8) and ProfileDirPresent(DstBase);
end;

function ShouldCreateDesktopIcon(): Boolean;
begin
  { 安装向导勾选了桌面快捷方式任务，或桌面已存在同名快捷方式（更新时校正到安装目录） }
  Result := WizardIsTaskSelected('desktopicon') or FileExists(ExpandConstant('{autodesktop}\{#MyAppName}.lnk'));
end;

function RustreelRunning(): Boolean;
begin
  Result := CheckForMutexes(APP_SINGLE_INSTANCE_MUTEX);
end;

{ 优先向主窗口发送安装器专用注册消息，让开启「关闭到托盘」的旧实例也走 quit_window 正常退出；不做强杀。 }
procedure RequestRustreelClose();
var
  Wnd: HWND;
  MsgId: UINT;
begin
  Wnd := FindWindowByClassName('TTSpikeWnd');
  if Wnd <> 0 then
  begin
    MsgId := RegisterWindowMessageW(INSTALLER_QUIT_MESSAGE);
    if MsgId <> 0 then
    begin
      Log('Found Rustreel main window; posting installer quit message');
      PostMessage(Wnd, MsgId, 0, 0);
    end
    else
    begin
      Log('RegisterWindowMessage failed; falling back to WM_CLOSE');
      PostMessage(Wnd, WM_CLOSE, 0, 0);
    end;
  end
  else
    Log('Rustreel mutex exists but main window not found');
end;

{ 等待旧实例彻底退出、单实例 mutex 释放后再继续，避免覆盖正在运行的文件或旧实例退出时回写旧状态。 }
function WaitRustreelExit(MaxMs: Integer): Boolean;
var
  I: Integer;
  Wnd: HWND;
begin
  Result := not RustreelRunning();
  if Result then
    exit;
  RequestRustreelClose();
  for I := 1 to MaxMs div 200 do
  begin
    Sleep(200);
    if not RustreelRunning() then
    begin
      Log('Rustreel exited after ' + IntToStr(I * 200) + 'ms');
      Result := True;
      exit;
    end;
    { 新客户端收到注册消息后约 1 秒内已退出；届时 mutex 仍在说明可能是不认识该消息的旧客户端，
      补发一次普通 WM_CLOSE 兼容旧版退出（避免在 quit_window 前先触发隐藏分支）。 }
    if I = 5 then
    begin
      Wnd := FindWindowByClassName('TTSpikeWnd');
      if Wnd <> 0 then
      begin
        Log('Rustreel still running after installer quit message; posting fallback WM_CLOSE');
        PostMessage(Wnd, WM_CLOSE, 0, 0);
      end;
    end;
  end;
  Log('Rustreel still running after ' + IntToStr(MaxMs) + 'ms');
  Result := False;
end;

function StateDirDamaged(): Boolean;
begin
  Result := (not DirExists(StateDir))
    or (HadLoginBeforeBackup and (not FileExists(StateDir + '\login.json')))
    or (HadGuardBeforeBackup and (not FileExists(StateDir + '\guard.json')))
    or (HadDeviceBeforeBackup and (not FileExists(StateDir + '\device.json')))
    or (HadPrefsBeforeBackup and (not FileExists(StateDir + '\prefs.json')))
    or (HadProfileBeforeBackup and (not ProfileDirPresent(StateDir)));
end;

function BackupVerifiedIn(Dir: String): Boolean;
begin
  Result := DirExists(Dir)
    and ((not HadLoginBeforeBackup) or FileExists(Dir + '\login.json'))
    and ((not HadGuardBeforeBackup) or FileExists(Dir + '\guard.json'))
    and ((not HadDeviceBeforeBackup) or FileExists(Dir + '\device.json'))
    and ((not HadPrefsBeforeBackup) or FileExists(Dir + '\prefs.json'))
    and ((not HadProfileBeforeBackup) or ProfileDirPresent(Dir));
end;

function StateIntactRelativeToExistingBackup(): Boolean;
begin
  Result := DirExists(StateDir)
    and ((not FileExists(StateBackupDir + '\login.json')) or FileExists(StateDir + '\login.json'))
    and ((not FileExists(StateBackupDir + '\guard.json')) or FileExists(StateDir + '\guard.json'))
    and ((not FileExists(StateBackupDir + '\device.json')) or FileExists(StateDir + '\device.json'))
    and ((not FileExists(StateBackupDir + '\prefs.json')) or FileExists(StateDir + '\prefs.json'))
    and ((not ProfileDirPresent(StateBackupDir)) or ProfileDirPresent(StateDir));
end;

{ 更新前仅把关键小状态文件白名单备份到同级临时目录再原子轮转，避免缓存/锁文件触发失败或破坏上一份救命备份；
  备份失败不中止安装，降级为 RustreelSetupInProgress 互斥保护并明确记录日志。 }
procedure BackupStateDirIfNeeded();
var
  RC: Integer;
  Params: String;
  HadOldBackup: Boolean;
begin
  if StateBackupDone then
    exit;
  StateDir := ExpandConstant('{localappdata}\{#MyDataDirName}');
  StateBackupDir := ExpandConstant('{localappdata}\{#MyDataDirName}-update-backup');
  StateBackupNewDir := StateBackupDir + '.new';
  StateBackupOldDir := StateBackupDir + '.old';
  if not DirExists(StateDir) then
  begin
    Log('State backup skipped: state dir not present: ' + StateDir);
    exit;
  end;
  HadLoginBeforeBackup := FileExists(StateDir + '\login.json');
  HadGuardBeforeBackup := FileExists(StateDir + '\guard.json');
  HadDeviceBeforeBackup := FileExists(StateDir + '\device.json');
  HadPrefsBeforeBackup := FileExists(StateDir + '\prefs.json');
  HadProfileBeforeBackup := ProfileDirPresent(StateDir);
  HadOldBackup := DirExists(StateBackupDir);
  if HadOldBackup and (not StateIntactRelativeToExistingBackup()) then
  begin
    Log('WARNING: Existing backup preserved because state dir appears incomplete relative to ' + StateBackupDir + '; skipping overwrite and degrading to mutex protection');
    exit;
  end;
  if DirExists(StateBackupNewDir) then
    DelTree(StateBackupNewDir, True, True, True);
  Log('State backup: copying whitelist files and webview2-profile ' + StateDir + ' -> ' + StateBackupNewDir);
  Params := '"' + StateDir + '" "' + StateBackupNewDir + '" ' + STATE_BACKUP_FILES + ' /COPY:DAT /R:1 /W:1 /NFL /NDL /NJH /NJS /NP';
  RC := -1;
  if (not Exec('robocopy.exe', Params, '', SW_HIDE, ewWaitUntilTerminated, RC)) or (RC < 0) or (RC >= 8) or (not CopyProfileDir(StateDir, StateBackupNewDir, False)) or (not BackupVerifiedIn(StateBackupNewDir)) then
  begin
    Log('WARNING: State backup failed (robocopy exit=' + IntToStr(RC) + '); degrading to mutex protection (RustreelSetupInProgress) and continuing install');
    if DirExists(StateBackupNewDir) then
      DelTree(StateBackupNewDir, True, True, True);
    exit;
  end;
  if not HadOldBackup then
  begin
    if not RenameFile(StateBackupNewDir, StateBackupDir) then
    begin
      Log('WARNING: State backup rename failed; degrading to mutex protection (RustreelSetupInProgress) and continuing install');
      DelTree(StateBackupNewDir, True, True, True);
      exit;
    end;
  end
  else
  begin
    { 确认状态目录完好后再轮转旧备份；若新备份切换失败则立即回滚恢复上一份救命备份。 }
    if DirExists(StateBackupOldDir) then
      DelTree(StateBackupOldDir, True, True, True);
    if not RenameFile(StateBackupDir, StateBackupOldDir) then
    begin
      Log('WARNING: Could not rotate existing backup ' + StateBackupDir + '; keeping previous backup and degrading to mutex protection');
      DelTree(StateBackupNewDir, True, True, True);
      exit;
    end;
    if not RenameFile(StateBackupNewDir, StateBackupDir) then
    begin
      Log('WARNING: Could not activate new backup; restoring previous backup from ' + StateBackupOldDir);
      RenameFile(StateBackupOldDir, StateBackupDir);
      DelTree(StateBackupNewDir, True, True, True);
      exit;
    end;
    DelTree(StateBackupOldDir, True, True, True);
  end;
  StateBackupDone := True;
  StateBackupCreatedThisRun := True;
  Log('State backup completed: ' + StateBackupDir + ' (robocopy exit=' + IntToStr(RC) + ')');
end;

{ 仅在状态目录缺失或关键文件受损时从备份恢复，最多尝试一次；
  使用 /XO 避免旧备份覆盖目标处更新的文件；恢复失败保留备份并置非零退出码。 }
procedure RestoreStateBackupIfNeeded(Context: String);
var
  RC: Integer;
  Params: String;
  Restored: Boolean;
begin
  if (not StateBackupDone) or StateRestoreAttempted then
    exit;
  StateRestoreAttempted := True;
  if not StateDirDamaged() then
  begin
    Log('State dir intact (' + Context + '); skipping restore (no overwrite)');
    if StateBackupCreatedThisRun and DirExists(StateBackupDir) then
    begin
      DelTree(StateBackupDir, True, True, True);
      Log('State backup cleanup completed: ' + StateBackupDir);
    end;
    StateRestoreDone := True;
    exit;
  end;
  if not DirExists(StateBackupDir) then
  begin
    StateRestoreFailed := True;
    Log('ERROR: State dir damaged (' + Context + ') but backup dir missing: ' + StateBackupDir);
    if not WizardSilent() then
      MsgBox('检测到用户状态目录受损，且未找到备份目录：' + StateBackupDir, mbError, MB_OK);
    exit;
  end;
  if not DirExists(StateDir) then
    ForceDirectories(StateDir);
  Log('State restore (' + Context + '): copying whitelist files and webview2-profile ' + StateBackupDir + ' -> ' + StateDir);
  Params := '"' + StateBackupDir + '" "' + StateDir + '" ' + STATE_BACKUP_FILES + ' /XO /COPY:DAT /R:1 /W:1 /NFL /NDL /NJH /NJS /NP';
  RC := -1;
  Restored := Exec('robocopy.exe', Params, '', SW_HIDE, ewWaitUntilTerminated, RC) and (RC >= 0) and (RC < 8);
  if Restored and ProfileDirPresent(StateBackupDir) then
    Restored := CopyProfileDir(StateBackupDir, StateDir, True);
  if Restored and (not StateDirDamaged()) then
  begin
    StateRestoreDone := True;
    Log('State restore completed: ' + StateDir + ' (robocopy exit=' + IntToStr(RC) + ')');
    if StateBackupCreatedThisRun and DirExists(StateBackupDir) then
    begin
      DelTree(StateBackupDir, True, True, True);
      Log('State backup cleanup completed: ' + StateBackupDir);
    end;
  end
  else
  begin
    StateRestoreFailed := True;
    Log('ERROR: State restore FAILED (robocopy exit=' + IntToStr(RC) + '); backup kept at ' + StateBackupDir);
    if not WizardSilent() then
      MsgBox('用户状态目录自动恢复失败，请从备份目录恢复：' + StateBackupDir, mbError, MB_OK);
  end;
end;

function InitializeSetup(): Boolean;
begin
  { 安装/更新期间持有该互斥量：若旧卸载器被 Setup 触发，它能据此识别为更新并跳过用户数据清理 }
  CreateMutex('RustreelSetupInProgress');
  Log('Setup mutex RustreelSetupInProgress created');
  Result := True;
end;

{ 文件替换与旧卸载流程开始前确保旧实例已经彻底退出、并尝试备份关键状态文件；更新/覆盖安装不删除用户数据目录。 }
function PrepareToInstall(var NeedsRestart: Boolean): String;
begin
  Result := '';
  if not RustreelRunning() then
  begin
    Log('PrepareToInstall: no running Rustreel instance');
  end
  else
  begin
    Log('PrepareToInstall: detected running Rustreel instance');
    if not WizardSilent() then
    begin
      if MsgBox('检测到 Rustreel 正在运行。安装前需要退出当前实例，是否自动关闭并继续？', mbConfirmation, MB_OKCANCEL) <> IDOK then
      begin
        Result := '请先退出 Rustreel 后再继续安装。';
        exit;
      end;
    end;
    if not WaitRustreelExit(15000) then
    begin
      Result := 'Rustreel 仍在运行，无法安全覆盖安装文件。请先退出 Rustreel 后重试。';
      exit;
    end;
    Log('PrepareToInstall: old Rustreel instance exited; safe to install');
  end;
  BackupStateDirIfNeeded();
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
    RestoreStateBackupIfNeeded('post-install');
end;

procedure DeinitializeSetup();
begin
  { 取消/中止时绝不把备份覆盖回完好的状态目录；仅在目录确实受损时执行一次恢复。 }
  RestoreStateBackupIfNeeded('deinit');
end;

function GetCustomSetupExitCode(): Integer;
begin
  if StateRestoreFailed then
    Result := STATE_RESTORE_FAIL_EXIT_CODE
  else
    Result := 0;
end;

function HasClearDataArg(): Boolean;
var
  I: Integer;
begin
  Result := False;
  for I := 1 to ParamCount do
    if CompareText(ParamStr(I), '/CLEARDATA') = 0 then
    begin
      Result := True;
      exit;
    end;
end;

{ 卸载默认保留登录态和设置，不再自动删除用户状态目录：
  - 交互卸载明确询问，默认「否」；
  - 静默卸载（/SILENT、/VERYSILENT）保留，仅显式传 /CLEARDATA 才清理；
  - 覆盖安装/升级期间即使旧卸载器被触发也跳过清理。 }
function InitializeUninstall(): Boolean;
begin
  Result := True;
  if HasClearDataArg() then
  begin
    ClearUserData := True;
    exit;
  end;
  if UninstallSilent() then
  begin
    ClearUserData := False;
    exit;
  end;
  ClearUserData := MsgBox('是否同时删除 Rustreel 的登录态和个人设置？' + #13#10 + '选择「否」将保留登录态和设置，方便以后重新安装。', mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  DataDir: String;
begin
  if CurUninstallStep = usUninstall then
  begin
    { 更新/覆盖安装过程中不清理数据目录，保留登录态与设置。 }
    if CheckForMutexes('RustreelSetupInProgress') then
    begin
      Log('Uninstall cleanup skipped: setup/update in progress');
      exit;
    end;
    if not ClearUserData then
    begin
      Log('Uninstall cleanup skipped: user data retained (pass /CLEARDATA to remove login state and settings)');
      exit;
    end;
    { 仅显式要求清理时清除本地用户数据（登录态、设置、缓存、更新下载缓存）；目录不存在则无操作，失败不弹窗不报错 }
    DataDir := ExpandConstant('{localappdata}\{#MyDataDirName}');
    DelTree(DataDir, True, True, True);
    { 同时清理旧版数据目录名 douyin-rs（新版本首次启动会自动改名迁移，这里兜底未启动过就卸载的情况） }
    DataDir := ExpandConstant('{localappdata}\{#MyLegacyDataDirName}');
    DelTree(DataDir, True, True, True);
    Log('Uninstall cleanup deleted Rustreel user data dirs');
  end;
end;
