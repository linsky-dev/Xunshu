param(
    [string]$BinaryDir = (Join-Path (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path 'target\release'),
    [string]$PayloadTemplate = '',
    [string]$Version = '0.20.0-rc.1',
    [string]$TemplateVersion = '0.20.0-rc.1',
    [string]$OutputDir = (Join-Path (Resolve-Path (Join-Path $PSScriptRoot '..\..\..')).Path 'dist\candidate-rebuild'),
    [string]$ArchivePath = (Join-Path (Resolve-Path (Join-Path $PSScriptRoot '..\..\..')).Path 'dist\Xunshu-Candidate-rebuild-win64.zip'),
    [string]$CandidateRevision = '',
    [string]$MesaDir = '',
    [switch]$Win7
)

$ErrorActionPreference = 'Stop'
if ($CandidateRevision) {
    if ($CandidateRevision -notmatch '^[A-Za-z0-9._-]+$') {
        throw "非法候选修订号：$CandidateRevision（仅允许字母、数字、点、下划线与短横线）"
    }
    $repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..\..')).Path
    if (-not $PSBoundParameters.ContainsKey('OutputDir')) {
        $OutputDir = Join-Path $repoRoot ("dist\candidate-" + $CandidateRevision.ToLowerInvariant())
    }
    if (-not $PSBoundParameters.ContainsKey('ArchivePath')) {
        $ArchivePath = Join-Path $repoRoot ("dist\Xunshu-Candidate-$CandidateRevision-win64.zip")
    }
}
function Get-Sha256Hex([string]$Path) {
    $sha = [Security.Cryptography.SHA256]::Create()
    $stream = [IO.File]::OpenRead($Path)
    try {
        return -join ($sha.ComputeHash($stream) | ForEach-Object { $_.ToString('x2') })
    } finally {
        $stream.Dispose()
        $sha.Dispose()
    }
}

function Expand-PortableInstaller([string]$InstallerPath, [string]$ExtractDir) {
    if (!(Test-Path -LiteralPath $ExtractDir)) {
        $process = Start-Process -FilePath $InstallerPath -ArgumentList '/PORTABLE=1','/VERYSILENT','/SUPPRESSMSGBOXES','/NORESTART','/NOICONS',('/DIR="' + $ExtractDir + '"') -Wait -PassThru -WindowStyle Hidden
        if ($process.ExitCode -ne 0) { throw "解包失败，退出码 $($process.ExitCode)" }
    }
}

$binaryPath = (Resolve-Path -LiteralPath $BinaryDir).Path
# 支持自定义目录或候选安装包（含 R26/R27）；未指定时优先复用已固定摘要校验的离线资源基线（R21 / R20 / R26）。只解包，不写入安装信息。
if ($PayloadTemplate -and (Test-Path -LiteralPath $PayloadTemplate -PathType Leaf) -and $PayloadTemplate.EndsWith('.exe', [StringComparison]::OrdinalIgnoreCase)) {
    $installer = (Resolve-Path -LiteralPath $PayloadTemplate).Path
    $installerHash = Get-Sha256Hex $installer
    $extractTag = $installerHash.Substring(0, 12)
    $PayloadTemplate = Join-Path (Split-Path -Parent $binaryPath) ("template-$extractTag-offline-resources")
    Expand-PortableInstaller $installer $PayloadTemplate
} elseif (!$PayloadTemplate) {
    $installerDir = Join-Path $PSScriptRoot '..\..\..\dist\installer'
    $r29Installer = Join-Path $installerDir 'Xunshu-Setup-0.20.0-rc.1-R29-win64.exe'
    $r21Installer = Join-Path $installerDir 'Xunshu-Setup-0.20.0-rc.1-R21-win64.exe'
    $r20Installer = Join-Path $installerDir 'Xunshu-Setup-0.20.0-rc.1-R20-win64.exe'
    $r26Installer = Join-Path $installerDir 'Xunshu-Setup-0.20.0-rc.1-R26-win64.exe'
    $expectedManifestHash = ''
    if (Test-Path -LiteralPath $r29Installer -PathType Leaf) {
        $installer = (Resolve-Path -LiteralPath $r29Installer).Path
        $expectedInstallerHash = '54e2bf0a2948eafc194c1c0ba3cab44b745f07a521235a3914d3195ab27a9258'
        $PayloadTemplate = Join-Path (Split-Path -Parent $binaryPath) 'r29-offline-resources'
    } elseif (Test-Path -LiteralPath $r21Installer -PathType Leaf) {
        $installer = (Resolve-Path -LiteralPath $r21Installer).Path
        $expectedInstallerHash = 'd8466368fe4a08f847871517a2604b0b768b69f18dbb8246bca6349312d0944a'
        $expectedManifestHash = 'ecee5199ccaf6d3988a0d60d605f71cfa337b69ae21ed1eecde0795d5860e37f'
        $PayloadTemplate = Join-Path (Split-Path -Parent $binaryPath) 'r21-offline-resources'
    } elseif (Test-Path -LiteralPath $r20Installer -PathType Leaf) {
        $installer = (Resolve-Path -LiteralPath $r20Installer).Path
        $expectedInstallerHash = 'e9053290f0f26adc78ad07d43681bb139b4f5bf9a8e33f6a8244c0f14c759150'
        $expectedManifestHash = 'd91cee26bce661ff67a7adb66277dcee5203fd5d34a863bff5d2b8e6a69b37eb'
        $PayloadTemplate = Join-Path (Split-Path -Parent $binaryPath) 'r20-offline-resources'
    } elseif (Test-Path -LiteralPath $r26Installer -PathType Leaf) {
        $installer = (Resolve-Path -LiteralPath $r26Installer).Path
        $expectedInstallerHash = '26a018c7ea91198efe3640c043427b4f490e1e82eaac6f481700e10775f4e066'
        $PayloadTemplate = Join-Path (Split-Path -Parent $binaryPath) 'r26-offline-resources'
    } else {
        throw '未找到离线资源安装包，请指定经过校验的 -PayloadTemplate 目录或候选安装包路径。'
    }
    if ((Get-Sha256Hex $installer) -ne $expectedInstallerHash) {
        throw '离线资源来源已变化，请指定经过校验的 -PayloadTemplate 目录。'
    }
    Expand-PortableInstaller $installer $PayloadTemplate
    if ($expectedManifestHash -and (Get-Sha256Hex (Join-Path $PayloadTemplate 'release.json')) -ne $expectedManifestHash) {
        throw '离线资源清单不符'
    }
}
$templatePath = (Resolve-Path -LiteralPath $PayloadTemplate).Path
$templateManifest = Get-Content -LiteralPath (Join-Path $templatePath 'release.json') -Raw -Encoding UTF8 | ConvertFrom-Json
if ($templateManifest.version -ne $TemplateVersion -or $templateManifest.platform -ne 'windows') {
    throw "载荷模板版本或平台不符，期望 $TemplateVersion/windows，实际 $($templateManifest.version)/$($templateManifest.platform)"
}
# 允许更新应用版本并沿用经过验证的离线资源，禁止将用户配置和未入清单的文件带入新包。
foreach ($entry in $templateManifest.files.PSObject.Properties) {
    $resource = Join-Path $templatePath $entry.Name
    if ((Get-Sha256Hex $resource) -ne $entry.Value.sha256) { throw "模板文件校验失败 $($entry.Name)" }
}

$outDir = [IO.Path]::GetFullPath($OutputDir)
$zipPath = [IO.Path]::GetFullPath($ArchivePath)
$resultPath = ($zipPath + '.json')
if (Test-Path -LiteralPath $outDir) { throw "目标目录已存在，不覆盖：$outDir" }
if (Test-Path -LiteralPath $zipPath) { throw "目标压缩包已存在，不覆盖：$zipPath" }

New-Item -ItemType Directory -Path $outDir | Out-Null
$zipTemp = "$zipPath.partial-$([Guid]::NewGuid().ToString('N'))"
try {
    foreach ($entry in $templateManifest.files.PSObject.Properties) {
        # Win7 的模型运行库静态依赖 Win8，兼容版只保留字体、PDFium 和普通正文提取。
        if ($Win7 -and $entry.Name -match '^resources/' -and $entry.Name -notmatch '^resources/(fonts/|pdfium\.dll$|PDFium-LICENSES/)') { continue }
        if ($Win7 -and $entry.Name -match '^(msvcp|vcruntime).*\.dll$') { continue }
        $destination = [IO.Path]::GetFullPath((Join-Path $outDir $entry.Name))
        if (-not $destination.StartsWith(($outDir.TrimEnd('\')+'\'), [StringComparison]::OrdinalIgnoreCase)) { throw '非法载荷路径' }
        [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($destination)) | Out-Null
        Copy-Item -LiteralPath (Join-Path $templatePath $entry.Name) -Destination $destination
    }

    $executables = @('xunshu.exe', 'xs-ui.exe', 'xs-content-worker.exe', 'xs-model-worker.exe', 'xs-install.exe')
    foreach ($name in $executables) {
        $built = Join-Path $binaryPath $name
        if (-not (Test-Path -LiteralPath $built -PathType Leaf)) { throw "新 Release 构建缺少 $built" }
        Copy-Item -LiteralPath $built -Destination (Join-Path $outDir $name) -Force
    }

    if ($MesaDir) {
        $compat = Join-Path $outDir 'software-gl'
        [void][IO.Directory]::CreateDirectory($compat)
        $expected = @{
            'opengl32.dll' = '419ab7c45f86300acef8eee53414c639a26893fbd7adb24ba9b8f7700855604c'
            'libglapi.dll' = '38c0c712138e313f72b9fa113e8bc00019915cedff5f0659471fdb63e9b3b392'
            'libgallium_wgl.dll' = '6ba1d46ae560f051a32b576c34e794a256df23572fdc82c602585d65cca69569'
        }
        foreach ($name in $expected.Keys) {
            $source = Join-Path $MesaDir $name
            if ((Get-Sha256Hex $source) -ne $expected[$name]) { throw "图形兼容库摘要错误 $name" }
            Copy-Item -LiteralPath $source -Destination $compat
        }
        Copy-Item -LiteralPath (Join-Path $outDir 'xs-ui.exe') -Destination (Join-Path $compat 'xs-software.exe')
        Copy-Item -LiteralPath (Join-Path $PSScriptRoot '..\..\licenses\mesa-win-24.3.4') -Destination (Join-Path $compat 'licenses') -Recurse
    } elseif ($Win7) {
        throw 'Win7 兼容版必须包含软件渲染组件'
    }

    # 随包提供与桌面版本相同的原生 PDF 解析器。缺组件时打包失败，避免静默退化。
    $pdfium = Join-Path $PSScriptRoot '..\..\assets\pdfium-win64'
    $dll = Join-Path $pdfium 'pdfium.dll'
    if ((Get-Sha256Hex $dll) -ne 'fb898a1f5ace57805834f390407500bdb6ef93eff326a252ad334a8aae809d8e') {
        throw 'PDFium 组件与固定摘要不符'
    }
    $notices = @(Get-ChildItem -LiteralPath (Join-Path $pdfium 'licenses') -File)
    if ($notices.Count -ne 16) { throw 'PDFium 许可通知不完整' }
    $noticeDir = Join-Path $outDir 'resources\PDFium-LICENSES'
    [void][IO.Directory]::CreateDirectory($noticeDir)
    Copy-Item -LiteralPath $dll -Destination (Join-Path $outDir 'resources\pdfium.dll') -Force
    Copy-Item -LiteralPath (Join-Path $pdfium 'version.json') -Destination (Join-Path $noticeDir 'version.json') -Force
    foreach ($notice in $notices) { Copy-Item -LiteralPath $notice.FullName -Destination $noticeDir -Force }

    $versionOutput = (& (Join-Path $outDir 'xunshu.exe') --version 2>&1 | Out-String).Trim()
    if ($LASTEXITCODE -ne 0 -or $versionOutput -notmatch [regex]::Escape($Version)) {
        throw "新 xunshu.exe 版本不符合预期：$versionOutput"
    }

    $manifestFiles = [ordered]@{}
    Get-ChildItem -LiteralPath $outDir -File -Recurse | Where-Object {
        $_.Name -notin @('release.json', 'SHA256SUMS.txt')
    } | Sort-Object { $_.FullName.Substring($outDir.Length + 1).Replace('\', '/') } | ForEach-Object {
        $relative = $_.FullName.Substring($outDir.Length + 1).Replace('\', '/')
        $manifestFiles[$relative] = [ordered]@{
            bytes = $_.Length
            sha256 = Get-Sha256Hex $_.FullName
        }
    }
    $manifest = [ordered]@{ schema = 1; version = $Version; platform = 'windows'; files = $manifestFiles }
    $releasePath = Join-Path $outDir 'release.json'
    $manifestJson = $manifest | ConvertTo-Json -Depth 8
    [IO.File]::WriteAllText($releasePath, $manifestJson + "`n", [Text.UTF8Encoding]::new($false))

    foreach ($relative in $manifestFiles.Keys) {
        $filePath = Join-Path $outDir ($relative.Replace('/', [IO.Path]::DirectorySeparatorChar))
        $actualHash = Get-Sha256Hex $filePath
        if ($actualHash -ne $manifestFiles[$relative].sha256) { throw "清单复核失败：$relative" }
    }

    $sumLines = foreach ($name in (@($executables) + @('xunshu.ico', 'release.json'))) {
        $hash = Get-Sha256Hex (Join-Path $outDir $name)
        "$hash  $name"
    }
    $sumPath = Join-Path $outDir 'SHA256SUMS.txt'
    $sumLines | Set-Content -LiteralPath $sumPath -Encoding ASCII

    Add-Type -AssemblyName System.IO.Compression.FileSystem
    [IO.Compression.ZipFile]::CreateFromDirectory($outDir, $zipTemp, [IO.Compression.CompressionLevel]::Optimal, $false)
    Move-Item -LiteralPath $zipTemp -Destination $zipPath

    $effectiveRevision = if ($CandidateRevision) { $CandidateRevision } else { 'R27' }
    $result = [ordered]@{
        version = $Version
        candidate_revision = $effectiveRevision
        source_binaries = $binaryPath
        payload_template = $templatePath
        package = $outDir
        archive = $zipPath
        xunshu_version_output = $versionOutput
        manifest_sha256 = Get-Sha256Hex $releasePath
        archive_sha256 = Get-Sha256Hex $zipPath
        manifested_files_verified = $manifestFiles.Count
        executable_sha256 = [ordered]@{}
        installer_script = 'rust/scripts/xunshu-setup-r27.iss'
        installer_compiler = "便携包内含 xs-install.exe，另可通过 Inno Setup 编译：iscc /DAppVersion=$Version /DCandidateRevision=$effectiveRevision /DPayloadDir=`"$outDir`" rust\scripts\xunshu-setup-r27.iss"
    }
    foreach ($name in $executables) {
        $result.executable_sha256[$name] = Get-Sha256Hex (Join-Path $outDir $name)
    }
    $result | ConvertTo-Json -Depth 8 | Set-Content -LiteralPath $resultPath -Encoding UTF8
} catch {
    if (Test-Path -LiteralPath $zipTemp) { Remove-Item -LiteralPath $zipTemp -Force }
    throw
}
