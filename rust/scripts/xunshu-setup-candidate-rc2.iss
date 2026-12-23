; 寻枢（Xunshu）0.19.1-rc.2 独立候选版 Windows 安装脚本（Inno Setup 6）
; 注意：本脚本仅打包独立候选目录 dist\candidate-0.19.1-rc2-r7，不覆盖 rc.1 或正式安装产物。
; 已补齐与 release.json 一致的 self-test 子目录与 SHA256SUMS.txt。

#define AppName "寻枢 (Xunshu)"
#define AppVersion "0.19.1-rc.2"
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
OutputDir=..\..\dist\installer-rc2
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
Name: "autostart"; Description: "开机自动启动寻枢常驻托盘（极低内存，支持双击 Ctrl 唤起）"; GroupDescription: "启动与系统集成："
Name: "explorermenu"; Description: "注册资源管理器右键菜单“使用寻枢搜索此目录”（免提权）"; GroupDescription: "启动与系统集成："
Name: "fastservice"; Description: "安装只读极速索引服务（需管理员权限，支持 NTFS 卷只读加速）"; GroupDescription: "高级加速与合规选项："; Flags: unchecked
Name: "offlinefw"; Description: "写入 Windows 防火墙出站阻断规则（纯本地零联网，需管理员权限）"; GroupDescription: "高级加速与合规选项："; Flags: unchecked

[Files]
Source: "..\..\dist\candidate-0.19.1-rc2-r7\xunshu.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\dist\candidate-0.19.1-rc2-r7\xs-ui.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\dist\candidate-0.19.1-rc2-r7\xs-content-worker.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\dist\candidate-0.19.1-rc2-r7\xs-model-worker.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\dist\candidate-0.19.1-rc2-r7\xs-install.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\dist\candidate-0.19.1-rc2-r7\msvcp140.dll"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\..\dist\candidate-0.19.1-rc2-r7\msvcp140_1.dll"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\..\dist\candidate-0.19.1-rc2-r7\vcruntime140.dll"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\..\dist\candidate-0.19.1-rc2-r7\vcruntime140_1.dll"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\..\dist\candidate-0.19.1-rc2-r7\release.json"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\dist\candidate-0.19.1-rc2-r7\SHA256SUMS.txt"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "..\..\dist\candidate-0.19.1-rc2-r7\xunshu.ico"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\dist\candidate-0.19.1-rc2-r7\resources\*"; DestDir: "{app}\resources"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "..\..\dist\candidate-0.19.1-rc2-r7\self-test\*"; DestDir: "{app}\self-test"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{group}\寻枢"; Filename: "{app}\{#AppExeName}"; IconFilename: "{app}\xunshu.ico"
Name: "{group}\卸载寻枢"; Filename: "{uninstallexe}"
Name: "{autodesktop}\寻枢"; Filename: "{app}\{#AppExeName}"; IconFilename: "{app}\xunshu.ico"; Tasks: desktopicon

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "Xunshu.Desktop"; ValueData: """{app}\{#AppExeName}"" --background"; Flags: uninsdeletevalue; Tasks: autostart
Root: HKCU; Subkey: "Software\Classes\Directory\shell\XunshuSearch"; ValueType: string; ValueName: ""; ValueData: "使用寻枢搜索此目录"; Flags: uninsdeletekey; Tasks: explorermenu
Root: HKCU; Subkey: "Software\Classes\Directory\shell\XunshuSearch"; ValueType: string; ValueName: "Icon"; ValueData: """{app}\{#AppExeName}"",0"; Tasks: explorermenu
Root: HKCU; Subkey: "Software\Classes\Directory\shell\XunshuSearch\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExeName}"" --query ""ancestor:\""%V\"" """; Tasks: explorermenu
Root: HKCU; Subkey: "Software\Classes\Directory\Background\shell\XunshuSearch"; ValueType: string; ValueName: ""; ValueData: "使用寻枢搜索此目录"; Flags: uninsdeletekey; Tasks: explorermenu
Root: HKCU; Subkey: "Software\Classes\Directory\Background\shell\XunshuSearch"; ValueType: string; ValueName: "Icon"; ValueData: """{app}\{#AppExeName}"",0"; Tasks: explorermenu
Root: HKCU; Subkey: "Software\Classes\Directory\Background\shell\XunshuSearch\command"; ValueType: string; ValueName: ""; ValueData: """{app}\{#AppExeName}"" --query ""ancestor:\""%V\"" """; Tasks: explorermenu

[Run]
Filename: "{app}\xunshu.exe"; Parameters: "service install --exe ""{app}\xunshu.exe"""; StatusMsg: "正在注册寻枢只读极速索引服务..."; Flags: runhidden waituntilterminated; Tasks: fastservice; Check: IsAdminInstallMode
Filename: "netsh.exe"; Parameters: "advfirewall firewall add rule name=""Xunshu Offline - xunshu"" dir=out action=block program=""{app}\xunshu.exe"" enable=yes"; StatusMsg: "正在配置纯本地零联网防火墙策略..."; Flags: runhidden waituntilterminated; Tasks: offlinefw; Check: IsAdminInstallMode
Filename: "netsh.exe"; Parameters: "advfirewall firewall add rule name=""Xunshu Offline - xs-ui"" dir=out action=block program=""{app}\xs-ui.exe"" enable=yes"; StatusMsg: "正在配置纯本地零联网防火墙策略..."; Flags: runhidden waituntilterminated; Tasks: offlinefw; Check: IsAdminInstallMode
Filename: "netsh.exe"; Parameters: "advfirewall firewall add rule name=""Xunshu Offline - xs-content-worker"" dir=out action=block program=""{app}\xs-content-worker.exe"" enable=yes"; StatusMsg: "正在配置纯本地零联网防火墙策略..."; Flags: runhidden waituntilterminated; Tasks: offlinefw; Check: IsAdminInstallMode
Filename: "netsh.exe"; Parameters: "advfirewall firewall add rule name=""Xunshu Offline - xs-model-worker"" dir=out action=block program=""{app}\xs-model-worker.exe"" enable=yes"; StatusMsg: "正在配置纯本地零联网防火墙策略..."; Flags: runhidden waituntilterminated; Tasks: offlinefw; Check: IsAdminInstallMode
Filename: "{app}\{#AppExeName}"; Description: "立即启动寻枢并开始首次设置"; Flags: nowait postinstall skipifsilent

[UninstallRun]
Filename: "{app}\xunshu.exe"; Parameters: "service uninstall"; Flags: runhidden waituntilterminated; Check: IsAdminInstallMode
Filename: "netsh.exe"; Parameters: "advfirewall firewall delete rule name=""Xunshu Offline - xunshu"""; Flags: runhidden waituntilterminated; Check: IsAdminInstallMode
Filename: "netsh.exe"; Parameters: "advfirewall firewall delete rule name=""Xunshu Offline - xs-ui"""; Flags: runhidden waituntilterminated; Check: IsAdminInstallMode
Filename: "netsh.exe"; Parameters: "advfirewall firewall delete rule name=""Xunshu Offline - xs-content-worker"""; Flags: runhidden waituntilterminated; Check: IsAdminInstallMode
Filename: "netsh.exe"; Parameters: "advfirewall firewall delete rule name=""Xunshu Offline - xs-model-worker"""; Flags: runhidden waituntilterminated; Check: IsAdminInstallMode
