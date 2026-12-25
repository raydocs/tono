; Test installer of the light client for Windows, built with Inno Setup:
;   ISCC /DVersion=0.0.1 /DSource=<folder> /DOutput=<folder> windows.iss
; <Source> holds TonoLite.exe, tono-lite-helper.exe and tono-lite-core.exe.
; It shares no file, service, setting or adapter name with the released app.

#ifndef Version
  #error Version must be defined
#endif

[Setup]
AppId=TonoLite
AppName=Tono Lite
AppVersion={#Version}
AppVerName=Tono Lite {#Version}（测试版）
AppPublisher=Tono
DefaultDirName={commonpf64}\Tono Lite
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableReadyPage=no
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0.17763
; [Code] ends the app and the service itself.
CloseApplications=no
Compression=lzma2/max
SolidCompression=yes
SetupIconFile=..\..\windows\app\src-tauri\icons\icon.ico
UninstallDisplayIcon={app}\TonoLite.ico
OutputDir={#Output}
OutputBaseFilename=TonoLite-test-{#Version}-setup

[Messages]
ButtonInstall=安装(&I)
ButtonNext=下一步(&N) >
ButtonBack=< 上一步(&B)
ButtonCancel=取消
ButtonFinish=完成(&F)
SetupAppTitle=安装
SetupWindowTitle=安装 - %1
UninstallAppTitle=卸载
UninstallAppFullTitle=卸载 %1
WizardReady=准备安装
ReadyLabel1=即将安装 [name]。
ReadyLabel2b=旧版 Tono 不受影响，可以同时保留。两个客户端不能同时连接。
WizardPreparing=准备安装
PreparingDesc=正在准备安装 [name]。
WizardInstalling=正在安装
InstallingLabel=正在安装 [name]，请稍候。
FinishedHeadingLabel=[name] 已安装
FinishedLabel=后台服务已经启动，以后随 Windows 自动启动。
FinishedLabelNoIcons=后台服务已经启动，以后随 Windows 自动启动。
ClickFinish=点“完成”退出。
StatusExtractFiles=正在解压文件...
StatusUninstalling=正在卸载 %1...
ConfirmUninstall=要完全卸载 %1 吗？会先断开连接并退出登录。
UninstallStatusLabel=正在卸载 %1，请稍候。
UninstalledAll=%1 已卸载。

[Files]
Source: "{#Source}\TonoLite.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Source}\tono-lite-helper.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Source}\tono-lite-core.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\windows\app\src-tauri\icons\icon.ico"; DestDir: "{app}"; DestName: "TonoLite.ico"

[Icons]
Name: "{commonprograms}\Tono Lite"; Filename: "{app}\TonoLite.exe"; IconFilename: "{app}\TonoLite.ico"

[Run]
Filename: "{app}\TonoLite.exe"; Description: "打开 Tono Lite"; Flags: postinstall nowait skipifsilent runasoriginaluser

[Code]
var
  ServiceFailed: Boolean;

function Run(FileName, Parameters: String): Integer;
begin
  if not Exec(FileName, Parameters, '', SW_HIDE, ewWaitUntilTerminated, Result) then
    Result := -1;
end;

procedure EndApp;
begin
  Run(ExpandConstant('{sys}\taskkill.exe'), '/F /IM TonoLite.exe');
end;

function InitializeSetup: Boolean;
begin
  { Segue holds its lock under the same firewall and DNS keys. }
  Result := not RegKeyExists(HKLM64, 'SYSTEM\CurrentControlSet\Services\SegueService');
  if not Result then
    SuppressibleMsgBox('这台电脑装了 Segue。两者共用同一把 AI 锁，请先卸载 Segue 再安装 Tono Lite。',
      mbCriticalError, MB_OK, IDOK);
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  Helper: String;
begin
  EndApp;
  Helper := ExpandConstant('{app}\tono-lite-helper.exe');
  if FileExists(Helper) and (Run(Helper, 'stop') <> 0) then
    Result := '后台服务没有停下来，请重启电脑后再试。';
end;

procedure CurStepChanged(CurStep: TSetupStep);
var
  Owner: String;
begin
  if CurStep <> ssPostInstall then
    exit;
  { /OWNER=S-1-... when an administrator installs for another user. }
  Owner := ExpandConstant('{param:OWNER|}');
  if Owner <> '' then
    Owner := ' --owner ' + Owner;
  ServiceFailed := Run(ExpandConstant('{app}\tono-lite-helper.exe'), 'install' + Owner) <> 0;
  if ServiceFailed then
    SuppressibleMsgBox('后台服务没有启动，请卸载后重试。', mbCriticalError, MB_OK, IDOK);
end;

function GetCustomSetupExitCode: Integer;
begin
  if ServiceFailed then
    Result := 10
  else
    Result := 0;
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  App: String;
begin
  if CurUninstallStep <> usUninstall then
    exit;
  App := ExpandConstant('{app}\');
  EndApp;
  { Best effort: the account server may be out of reach. }
  Run(App + 'TonoLite.exe', 'forget "' + ExpandConstant('{tmp}\forget.json') + '"');
  if Run(App + 'tono-lite-helper.exe', 'uninstall') <> 0 then
  begin
    { The program files stay, or nothing could open the lock. }
    SuppressibleMsgBox('AI 锁还没有解开，卸载已停止。请再试一次。', mbCriticalError, MB_OK, IDOK);
    Abort;
  end;
end;
