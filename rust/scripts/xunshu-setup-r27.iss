; 独立候选版（R27+ 参数化脚本，保留 xunshu-setup-r21.iss 供历史基线复核）。
; 构建时只读取复核过的载荷目录，完整收录运行库、离线模型与许可通知，绝不收录项目内试用数据。
#ifndef PayloadDir
  #define PayloadDir "..\..\dist\candidate-rebuild"
#endif
#ifndef AppVersion
  #define AppVersion "0.20.0-rc.1"
#endif
#ifndef CandidateRevision
  #define CandidateRevision "R27"
#endif

[Setup]
AppId=Xunshu.Candidate.020
AppName=寻枢（候选版）
AppVersion={#AppVersion} {#CandidateRevision}
AppPublisher=Xunshu Local Search
DefaultDirName={localappdata}\Programs\Xunshu-Candidate-020
DefaultGroupName=寻枢（候选版）
PrivilegesRequired=lowest
Uninstallable=not ExtractOnly
UsePreviousAppDir=no
UsePreviousTasks=no
OutputDir=..\..\dist\installer
OutputBaseFilename=Xunshu-Setup-{#AppVersion}-{#CandidateRevision}-win64
Compression=lzma2/normal
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
SetupIconFile=..\assets\xunshu.ico
UninstallDisplayIcon={app}\xs-ui.exe
CloseApplications=no
RestartApplications=no

[Tasks]
Name: "desktopicon"; Description: "创建桌面快捷方式"; Check: not ExtractOnly

[Files]
; 完整打包经过 package-verified.ps1 校验的载荷（含可执行文件、内置模型、PDFium 及全部许可通知）。
Source: "{#PayloadDir}\*"; DestDir: "{app}"; Flags: ignoreversion recursesubdirs createallsubdirs

[Icons]
Name: "{group}\寻枢（候选版）"; Filename: "{app}\xs-ui.exe"; Parameters: "--data-dir ""{localappdata}\Xunshu-Candidate-020"""; IconFilename: "{app}\xunshu.ico"; Check: not ExtractOnly
Name: "{autodesktop}\寻枢（候选版）"; Filename: "{app}\xs-ui.exe"; Parameters: "--data-dir ""{localappdata}\Xunshu-Candidate-020"""; IconFilename: "{app}\xunshu.ico"; Tasks: desktopicon; Check: not ExtractOnly

[Run]
Filename: "{app}\xs-ui.exe"; Parameters: "--data-dir ""{localappdata}\Xunshu-Candidate-020"""; Description: "启动寻枢（候选版）"; Flags: nowait postinstall skipifsilent; Check: not ExtractOnly

[Code]
// 只解包用于校验和离线重建，不创建快捷方式、卸载项或运行应用。
function ExtractOnly: Boolean;
begin
  Result := ExpandConstant('{param:portable|0}') = '1';
end;
