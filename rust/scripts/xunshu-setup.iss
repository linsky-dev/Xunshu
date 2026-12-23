; 寻枢（Xunshu）Windows 正式安装脚本（Inno Setup 6）
; 支持：
;   1. 默认普通用户免提权安装 / 可选管理员安装只读极速索引服务（xs-service）
;   2. 可选注册资源管理器右键菜单“使用寻枢搜索此目录”
;   3. 可选写入 Windows 防火墙出站阻断规则（纯本地零联网保障）
;   4. 政企信息中心静默批量下发参数：/VERYSILENT /SUPPRESSMSGBOXES /NORESTART
;   5. 卸载保留独立用户数据目录（%LOCALAPPDATA%\XunshuRustV2）

#define AppName "寻枢 (Xunshu)"
#define AppVersion "0.19.0"
#define AppPublisher "Xunshu Local Search"
#define AppExeName "xs-ui.exe"

[Setup]
AppId={{7E8A2B4C-9D31-4F6E-B521-8A4C9E7D2026}
AppName={#AppName}
AppVersion={#AppVersion}
AppPublisher={#AppPublisher}
DefaultDirName={autopf}\Xunshu
DefaultGroupName=寻枢
AllowNoIcons=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog commandline
OutputDir=..\..\dist\installer
OutputBaseFilename=Xunshu-Setup-{#AppVersion}-win64
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
SetupIconFile=..\assets\xunshu.ico
UninstallDisplayIcon={app}\{#AppExeName}
CloseApplications=yes
RestartApplications=no

[Languages]
Name: "chinesesimplified"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "创建桌面快捷方式"; GroupDescription: "快捷方式："
Name: "autostart"; Description: "开机自动启动寻枢常驻托盘（极低内存约 3 MiB，支持双击 Ctrl 唤起）"; GroupDescription: "启动与系统集成："
Name: "explorermenu"; Description: "注册资源管理器右键菜单“使用寻枢搜索此目录”（免提权）"; GroupDescription: "启动与系统集成："
Name: "fastservice"; Description: "安装只读极速索引服务（需管理员权限，多卷 NTFS 秒级就绪）"; GroupDescription: "高级加速与合规选项："; Flags: unchecked
Name: "offlinefw"; Description: "写入 Windows 防火墙出站阻断规则（强制纯本地零联网，需管理员权限）"; GroupDescription: "高级加速与合规选项："; Flags: unchecked

[Files]
Source: "..\..\dist\payload-win64\xunshu.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\dist\payload-win64\xs-ui.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\dist\payload-win64\xs-content-worker.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\dist\payload-win64\xs-model-worker.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\dist\payload-win64\xs-install.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\dist\payload-win64\msvcp140.dll"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\..\dist\payload-win64\msvcp140_1.dll"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\..\dist\payload-win64\vcruntime140.dll"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\..\dist\payload-win64\vcruntime140_1.dll"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\..\dist\payload-win64\release.json"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\assets\xunshu.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\dist\payload-win64\resources\*"; DestDir: "{app}\resources"; Flags: ignoreversion recursesubdirs createallsubdirs skipifsourcedoesntexist

[Icons]
Name: "{group}\寻枢"; Filename: "{app}\{#AppExeName}"; IconFilename: "{app}\xunshu.ico"
Name: "{group}\卸载寻枢"; Filename: "{uninstallexe}"
Name: "{autodesktop}\寻枢"; Filename: "{app}\{#AppExeName}"; IconFilename: "{app}\xunshu.ico"; Tasks: desktopicon

[Registry]
; 开机自启（当前用户，隐藏后台托盘模式）
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "Xunshu.Desktop"; ValueData: """{app}\{#AppExeName}"" --background"; Flags: uninsdeletevalue; Tasks: autostart
; 资源管理器目录右键菜单（HKCU 免提权）
Root: HKCU; Subkey: "Software\Classes\Directory\shell\XunshuSearch"; ValueType: string; ValueName: ""; ValueData: "使用寻枢搜索此目录"; Flags: uninsdeletekey; Tasks: explorermenu
Root: HKCU; Subkey: "Software\Classes\Directory\shell\XunshuSearch"; ValueType: string; ValueName: "Icon"; ValueData: """{app}\{#AppExeName}"",0"; Tasks: explorermenu
Root: HKCU; Subkey: "Software\Classes\Directory\shell\XunshuSearch\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExeName}"" --query ""ancestor:\""%V\"" """; Tasks: explorermenu
Root: HKCU; Subkey: "Software\Classes\Directory\Background\shell\XunshuSearch"; ValueType: string; ValueName: ""; ValueData: "使用寻枢搜索此目录"; Flags: uninsdeletekey; Tasks: explorermenu
Root: HKCU; Subkey: "Software\Classes\Directory\Background\shell\XunshuSearch"; ValueType: string; ValueName: "Icon"; ValueData: """{app}\{#AppExeName}"",0"; Tasks: explorermenu
Root: HKCU; Subkey: "Software\Classes\Directory\Background\shell\XunshuSearch\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExeName}"" --query ""ancestor:\""%V\"" """; Tasks: explorermenu

[Run]
; 可选安装只读极速索引服务
Filename: "{app}\xunshu.exe"; Parameters: "service install --exe ""{app}\xunshu.exe"""; StatusMsg: "正在注册寻枢只读极速索引服务..."; Flags: runhidden waituntilterminated; Tasks: fastservice; Check: IsAdminInstallMode
; 可选写入 Windows 防火墙出站阻断规则（全部 4 个核心程序）
Filename: "netsh.exe"; Parameters: "advfirewall firewall add rule name=""Xunshu Offline - xunshu"" dir=out action=block program=""{app}\xunshu.exe"" enable=yes"; StatusMsg: "正在配置纯本地零联网防火墙策略..."; Flags: runhidden waituntilterminated; Tasks: offlinefw; Check: IsAdminInstallMode
Filename: "netsh.exe"; Parameters: "advfirewall firewall add rule name=""Xunshu Offline - xs-ui"" dir=out action=block program=""{app}\xs-ui.exe"" enable=yes"; Flags: runhidden waituntilterminated; Tasks: offlinefw; Check: IsAdminInstallMode
Filename: "netsh.exe"; Parameters: "advfirewall firewall add rule name=""Xunshu Offline - xs-content-worker"" dir=out action=block program=""{app}\xs-content-worker.exe"" enable=yes"; Flags: runhidden waituntilterminated; Tasks: offlinefw; Check: IsAdminInstallMode
Filename: "netsh.exe"; Parameters: "advfirewall firewall add rule name=""Xunshu Offline - xs-model-worker"" dir=out action=block program=""{app}\xs-model-worker.exe"" enable=yes"; Flags: runhidden waituntilterminated; Tasks: offlinefw; Check: IsAdminInstallMode
; 安装完成立即启动并进入首次 60 秒引导
Filename: "{app}\{#AppExeName}"; Description: "立即启动寻枢并开始首次设置"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{app}\xunshu.exe"; Parameters: "service uninstall"; Flags: runhidden waituntilterminated; Check: IsAdminInstallMode
Filename: "netsh.exe"; Parameters: "advfirewall firewall delete rule name=""Xunshu Offline - xunshu"""; Flags: runhidden waituntilterminated; Check: IsAdminInstallMode
Filename: "netsh.exe"; Parameters: "advfirewall firewall delete rule name=""Xunshu Offline - xs-ui"""; Flags: runhidden waituntilterminated; Check: IsAdminInstallMode
Filename: "netsh.exe"; Parameters: "advfirewall firewall delete rule name=""Xunshu Offline - xs-content-worker"""; Flags: runhidden waituntilterminated; Check: IsAdminInstallMode
Filename: "netsh.exe"; Parameters: "advfirewall firewall delete rule name=""Xunshu Offline - xs-model-worker"""; Flags: runhidden waituntilterminated; Check: IsAdminInstallMode
