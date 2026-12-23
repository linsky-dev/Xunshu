# 在工作区内打包，所有模板均校验固定发布摘要。不会安装应用或改动系统图形库。
param(
    [Parameter(Mandatory)][string]$WorkDir,
    [Parameter(Mandatory)][string]$BaseInstaller,
    [Parameter(Mandatory)][string]$MesaArchive,
    [Parameter(Mandatory)][string]$BinaryDir,
    [Parameter(Mandatory)][string]$Compiler,
    [switch]$Win7
)
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '..\..\..')).Path
$work = [IO.Path]::GetFullPath($WorkDir)
if (Test-Path -LiteralPath $work) { throw "请使用新的构建目录 $work" }
if ((Get-FileHash -LiteralPath $BaseInstaller).Hash -ne '54e2bf0a2948eafc194c1c0ba3cab44b745f07a521235a3914d3195ab27a9258') { throw '基线安装包摘要错误' }
if ((Get-FileHash -LiteralPath $MesaArchive).Hash -ne '7ebc711ad1896ac88ab21e142f1017f8ff035f0f342bdb72fbb5e2eb881ba363') { throw 'Mesa 压缩包摘要错误' }
$null = New-Item -ItemType Directory -Path $work,"$work\bin","$work\output"
$installer = (Resolve-Path -LiteralPath $BaseInstaller).Path
$extract = @('/PORTABLE=1','/VERYSILENT','/SUPPRESSMSGBOXES','/NOICONS','/NORESTART')
function Expand-XunshuCandidate([string]$file, [string]$dest) {
    $p = Start-Process -FilePath $file -ArgumentList ($extract + @('/DIR="' + $dest + '"')) -PassThru -Wait -WindowStyle Hidden
    if ($p.ExitCode -ne 0) { throw "无法解出安装包 $file" }
}
Expand-XunshuCandidate $installer "$work\base"
tar.exe -xf $MesaArchive -C $work x64/libglapi.dll x64/opengl32.dll x64/libgallium_wgl.dll
if ($LASTEXITCODE -ne 0) { throw '获取图形组件失败' }
# Win10/11 热修复仅替换窗口程序。Win7 必须全部使用专用标准库构建的原生程序。
foreach ($name in @('xs-ui.exe','xs-content-worker.exe','xs-model-worker.exe','xunshu.exe','xs-install.exe')) {
    $source = if ($Win7 -or $name -eq 'xs-ui.exe') { $BinaryDir } else { "$work\base" }
    Copy-Item -LiteralPath (Join-Path $source $name) -Destination "$work\bin"
}
& "$PSScriptRoot\package-verified.ps1" -CandidateRevision R30 -BinaryDir "$work\bin" -PayloadTemplate "$work\base" -OutputDir "$work\payload" -ArchivePath "$work\candidate.zip" -MesaDir "$work\x64" -Win7:$Win7
if ($Win7 -and (Test-Path "$work\payload\resources\onnxruntime.dll")) { throw 'Win7 包意外包含不兼容模型运行库' }
$flags = @('/Qp',"/O$work\output",'/DCandidateRevision=R30',"/DPayloadDir=$work\payload")
if ($Win7) { $flags += '/DLegacyWin7=1' }
& $Compiler @flags "$root\rust\scripts\xunshu-setup-r27.iss"
if ($LASTEXITCODE -ne 0) { throw '安装包编译失败' }
$setup = @(Get-ChildItem -LiteralPath "$work\output" -Filter '*.exe')
if ($setup.Count -ne 1) { throw '安装包数量异常' }
Expand-XunshuCandidate $setup[0].FullName "$work\verified"
$manifest = Get-Content -Raw -LiteralPath "$work\payload\release.json" | ConvertFrom-Json
foreach ($item in $manifest.files.PSObject.Properties) {
    if ((Get-FileHash -LiteralPath (Join-Path "$work\verified" $item.Name)).Hash -ne $item.Value.sha256) { throw "解包校验失败 $($item.Name)" }
}
$hash = (Get-FileHash $setup[0].FullName).Hash.ToLowerInvariant()
"$hash  $($setup[0].Name)" | Set-Content -Encoding ascii -LiteralPath "$work\output\SHA256SUMS"
Write-Output "已验证 $($manifest.files.PSObject.Properties.Name.Count) 项，$hash"
