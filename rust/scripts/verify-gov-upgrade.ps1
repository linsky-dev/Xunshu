#requires -Version 5.1
<#
.SYNOPSIS
寻枢（Xunshu）专业化升级与政务特性端到端本地实机验收脚本（纯离线合成语料）。
.DESCRIPTION
绝不扫描真实用户磁盘。在独立随机临时目录下生成真实 OFD/DOCX/RTF/EML/ZIP/涉密样本/坏文件/重复文件/模拟U盘载体，
依次验证 M2–M5 全部核心功能并输出量化验收证据 JSON。
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$BinDir,
    [string]$TempRoot = ''
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$utf8 = [System.Text.UTF8Encoding]::new($false)
[Console]::OutputEncoding = $utf8
$OutputEncoding = $utf8

Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem

function Require([bool]$Condition, [string]$Message) {
    if (-not $Condition) { throw "ACCEPTANCE FAILED: $Message" }
}

function Write-ZipFromMap([string]$ZipPath, [hashtable]$Entries) {
    if (Test-Path -LiteralPath $ZipPath) { Remove-Item -LiteralPath $ZipPath -Force }
    $fs = [System.IO.File]::Open($ZipPath, [System.IO.FileMode]::CreateNew)
    try {
        $zip = [System.IO.Compression.ZipArchive]::new($fs, [System.IO.Compression.ZipArchiveMode]::Create, $false)
        try {
            foreach ($key in $Entries.Keys) {
                $entry = $zip.CreateEntry($key)
                $stream = $entry.Open()
                try {
                    $val = $Entries[$key]
                    if ($val -is [byte[]]) {
                        $stream.Write($val, 0, $val.Length)
                    } else {
                        $bytes = $utf8.GetBytes([string]$val)
                        $stream.Write($bytes, 0, $bytes.Length)
                    }
                } finally { $stream.Dispose() }
            }
        } finally { $zip.Dispose() }
    } finally { $fs.Dispose() }
}

function New-SyntheticDocx([string]$Path, [string[]]$Paragraphs) {
    $bodyXml = ($Paragraphs | ForEach-Object {
        $escaped = [System.Security.SecurityElement]::Escape($_)
        "<w:p><w:r><w:t>$escaped</w:t></w:r></w:p>"
    }) -join ''
    $docXml = @"
<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main">
  <w:body>$bodyXml</w:body>
</w:document>
"@
    Write-ZipFromMap $Path @{
        '[Content_Types].xml' = '<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="xml" ContentType="application/xml"/></Types>'
        'word/document.xml'   = $docXml
    }
}

function New-SyntheticOfd([string]$Path, [string]$Title, [string[]]$Lines) {
    $textObjects = for ($i = 0; $i -lt $Lines.Count; $i++) {
        $escaped = [System.Security.SecurityElement]::Escape($Lines[$i])
        $y = 20 + ($i * 10)
        "<ofd:TextObject ID=`"$($i + 10)`" Boundary=`"10 $y 180 8`" Font=`"1`" Size=`"4`"><ofd:TextCode X=`"0`" Y=`"0`">$escaped</ofd:TextCode></ofd:TextObject>"
    }
    $ofdXml = @"
<?xml version="1.0" encoding="UTF-8"?>
<ofd:OFD xmlns:ofd="http://www.ofdspec.org/2016" DocType="OFD" Version="1.1">
  <ofd:DocBody>
    <ofd:DocInfo>
      <ofd:DocID>xunshu-gov-test-001</ofd:DocID>
      <ofd:Title>$([System.Security.SecurityElement]::Escape($Title))</ofd:Title>
      <ofd:Author>国务院办公厅</ofd:Author>
    </ofd:DocInfo>
    <ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot>
  </ofd:DocBody>
</ofd:OFD>
"@
    $docXml = @"
<?xml version="1.0" encoding="UTF-8"?>
<ofd:Document xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Pages>
    <ofd:Page ID="1" BaseLoc="Pages/Page_0/Content.xml"/>
  </ofd:Pages>
</ofd:Document>
"@
    $pageXml = @"
<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Content>
    <ofd:Layer ID="1">
      $($textObjects -join "`n")
    </ofd:Layer>
  </ofd:Content>
</ofd:Page>
"@
    Write-ZipFromMap $Path @{
        'OFD.xml'                      = $ofdXml
        'Doc_0/Document.xml'           = $docXml
        'Doc_0/Pages/Page_0/Content.xml' = $pageXml
    }
}

function Invoke-XunshuJson([string]$Cli, [string[]]$CliArgs) {
    $raw = @(& $Cli @CliArgs)
    if ($LASTEXITCODE -ne 0) {
        throw "xunshu failed ($LASTEXITCODE): $($CliArgs -join ' ')`n$($raw -join "`n")"
    }
    $text = $raw -join [Environment]::NewLine
    return ($text | ConvertFrom-Json -ErrorAction Stop)
}

$cli = Join-Path $BinDir 'xunshu.exe'
$ui  = Join-Path $BinDir 'xs-ui.exe'
Require (Test-Path -LiteralPath $cli -PathType Leaf) "Missing xunshu.exe in $BinDir"
Require (Test-Path -LiteralPath $ui -PathType Leaf) "Missing xs-ui.exe in $BinDir"

if ([string]::IsNullOrEmpty($TempRoot)) {
    $TempRoot = Join-Path $env:TEMP ('xunshu-gov-verify-' + [Guid]::NewGuid().ToString('N'))
}
[void](New-Item -ItemType Directory -Path $TempRoot -Force)

try {
    $corpus = Join-Path $TempRoot 'gov-corpus'
    $data   = Join-Path $TempRoot 'data'
    $usb    = Join-Path $TempRoot 'mock-usb-drive'
    [void](New-Item -ItemType Directory -Path $corpus -Force)
    [void](New-Item -ItemType Directory -Path $usb -Force)

    # 1. 构造真实国标 OFD 红头公文
    $ofdPath = Join-Path $corpus '国发2026-15号-专项资金管理办法.ofd'
    New-SyntheticOfd $ofdPath '关于加强乡村振兴专项资金管理的通知' @(
        '特急',
        '国务院办公厅文件',
        '国发[2026]15号',
        '关于加强乡村振兴专项资金管理的通知',
        '各省、自治区、直辖市人民政府：',
        '为进一步规范财政专项资金使用效益，严禁截留挪用补贴经费，现就申领条件与审计核查要求通知如下。',
        '2026年5月8日'
    )

    # 2. 构造两份相似公文 DOCX（用于 SimHash 版本聚类 + 段落 Diff）
    $docV1 = Join-Path $corpus '财政补贴汇报材料-初稿.docx'
    $docV2 = Join-Path $corpus '财政补贴汇报材料-领导审定定稿.docx'
    New-SyntheticDocx $docV1 @(
        '省财政厅文件',
        '财预〔2026〕8号',
        '关于2026年民生补贴预算执行情况的报告',
        '第一条 截至本季度末，全省共拨付专项补贴资金3.2亿元，覆盖12个重点县区。',
        '第二条 下一步将继续加快预算执行进度，确保资金安全规范使用。',
        '二〇二六年五月九日'
    )
    New-SyntheticDocx $docV2 @(
        '省财政厅文件',
        '财预〔2026〕8号',
        '关于2026年民生补贴预算执行情况的报告',
        '第一条 截至本季度末，全省共拨付专项补贴资金3.8亿元，覆盖15个重点县区。',
        '第二条 下一步将继续加快预算执行进度，强化全流程绩效评价，确保资金安全规范使用。',
        '二〇二六年五月十日'
    )

    # 3. 构造涉密红线测试文档
    $secretDoc = Join-Path $corpus '内部核查通报.txt'
    [System.IO.File]::WriteAllText($secretDoc, "机密 ★ 10年`n关于某专项督查组暗访情况的内部通报`n涉密补贴数据严禁外传。", $utf8)

    # 4. 构造 EML 邮件 + ZIP 嵌套报送包 + RTF 纪要
    $emlPath = Join-Path $corpus '报送通知.eml'
    [System.IO.File]::WriteAllText($emlPath, "From: office@gov.local`r`nTo: finance@gov.local`r`nSubject: 2026年度预算报送提醒`r`nContent-Type: text/plain; charset=UTF-8`r`n`r`n请各处室于周五前通过内网报送碳达峰专项资金明细表。", $utf8)

    $zipPath = Join-Path $corpus '打包报送材料.zip'
    Write-ZipFromMap $zipPath @{
        '附件1-政策摘要.txt' = "关于低空经济示范区财政扶持政策的实施细则（打包压缩内嵌测试正文）"
    }

    $rtfPath = Join-Path $corpus '会议纪要.rtf'
    [System.IO.File]::WriteAllText($rtfPath, '{\rtf1\ansi {\pard Government budget review minutes 2026.\par}}', $utf8)

    # 5. 构造 1 个损坏 DOCX（验证容错建库死信隔离不拖垮全库）
    $brokenDocx = Join-Path $corpus '损坏的附件.docx'
    [System.IO.File]::WriteAllText($brokenDocx, 'NOT_A_VALID_ZIP_DOCX_CONTENT', $utf8)

    # 6. 构造重复文件（2份真重复 + 1份同大小不同内容）
    $dupA = Join-Path $corpus '重复样本A.txt'
    $dupB = Join-Path $corpus '重复样本B-副本.txt'
    $sameSizeDiff = Join-Path $corpus '同大小不同内容.txt'
    [System.IO.File]::WriteAllText($dupA, 'DUPLICATE_PAYLOAD_2026_XUNSHU_CHECK_0001', $utf8)
    [System.IO.File]::WriteAllText($dupB, 'DUPLICATE_PAYLOAD_2026_XUNSHU_CHECK_0001', $utf8)
    [System.IO.File]::WriteAllText($sameSizeDiff, 'DIFFERENT_PAYLOAD_2026_XUNSHU_CHECK_9999', $utf8)

    # 7. 构造模拟政务 U 盘载体
    [System.IO.File]::WriteAllText((Join-Path $usb '2026财政归档清册-国发〔2026〕99号.txt'), 'offline usb content', $utf8)

    Write-Host '[1/8] 初始化文件名与正文授权范围并扫描...'
    $init = Invoke-XunshuJson $cli @('--data-dir', $data, 'init', '--root', $corpus)
    Require ($init.ok -eq $true) 'init ok'
    $scan = Invoke-XunshuJson $cli @('--data-dir', $data, 'scan')
    Require ($scan.published -eq $true) 'filename scan published'

    $cc = Invoke-XunshuJson $cli @('--data-dir', $data, 'content-configure', '--root', $corpus)
    Require ($cc.ok -eq $true) 'content-configure ok'

    Write-Host '[2/8] 容错重建正文库（含 OFD/DOCX/EML/ZIP/RTF/涉密 + 坏 DOCX 死信隔离）...'
    $rebuild = Invoke-XunshuJson $cli @('--data-dir', $data, 'content-rebuild', '--resilient')
    Require ($rebuild.published -eq $true) 'resilient rebuild published despite broken docx'
    Require ($rebuild.failed -ge 1) 'broken docx recorded as failure'
    Require ($rebuild.documents -ge 6) "expected >= 6 indexed docs, got $($rebuild.documents)"

    $dead = Invoke-XunshuJson $cli @('--data-dir', $data, 'content-dead-letters')
    Require (@($dead.dead_letters).Count -ge 1) 'dead letters table populated'

    Write-Host '[3/8] 验证 OFD / ZIP / EML / 公文字号 / NEAR / 涉密过滤正文查询...'
    $ofdHit = Invoke-XunshuJson $cli @('--data-dir', $data, 'content-search', 'docno:国发〔2026〕15号 乡村振兴')
    Require ($ofdHit.indexed_total -ge 1) 'OFD docno + body search hit'

    $zipHit = Invoke-XunshuJson $cli @('--data-dir', $data, 'content-search', '低空经济示范区')
    Require ($zipHit.indexed_total -ge 1) 'ZIP nested file content hit'

    $emlHit = Invoke-XunshuJson $cli @('--data-dir', $data, 'content-search', '碳达峰专项资金')
    Require ($emlHit.indexed_total -ge 1) 'EML email content hit'

    $nearHit = Invoke-XunshuJson $cli @('--data-dir', $data, 'content-search', '补贴 NEAR/20 申领')
    Require ($nearHit.indexed_total -ge 1) 'NEAR proximity query hit'

    $secHidden = Invoke-XunshuJson $cli @('--data-dir', $data, 'content-search', '涉密补贴数据', '--exclude-sensitive')
    Require ($secHidden.indexed_total -eq 0) 'exclude-sensitive must hide secret document'

    Write-Host '[4/8] 验证公文分面、涉密红线自查清单、SimHash 相似版本与本地段落 Diff...'
    $facets = Invoke-XunshuJson $cli @('--data-dir', $data, 'content-gov-facets')
    Require ($facets.total_documents -ge 6) 'gov facets populated'

    $audit = Invoke-XunshuJson $cli @('--data-dir', $data, 'content-gov-audit')
    Require (@($audit.documents).Count -ge 1) 'sensitive audit caught secret document'

    $similar = Invoke-XunshuJson $cli @('--data-dir', $data, 'content-similar', $docV1, '--max-distance', '24')
    Require (@($similar.similar).Count -ge 1) 'SimHash found similar version family'

    $diff = Invoke-XunshuJson $cli @('--data-dir', $data, 'content-diff', $docV1, $docV2)
    Require (@($diff.ops).Count -ge 3) 'paragraph diff returned operations'

    Write-Host '[5/8] 验证单文件实时增量 upsert...'
    $newDoc = Join-Path $corpus '新发文增量测试.txt'
    [System.IO.File]::WriteAllText($newDoc, "关于量子计算政务专网试点工作的补充通知`n2026年5月12日", $utf8)
    $up = Invoke-XunshuJson $cli @('--data-dir', $data, 'content-upsert', $newDoc)
    Require ($up.published -eq $true) 'incremental upsert published'
    $upHit = Invoke-XunshuJson $cli @('--data-dir', $data, 'content-search', '量子计算政务专网')
    Require ($upHit.indexed_total -ge 1) 'incremental upsert immediately searchable'

    Write-Host '[6/8] 验证三阶段惰性查重 (dupe:sha256)...'
    $dupe = Invoke-XunshuJson $cli @('--data-dir', $data, 'dupe', '--by', 'sha256')
    Require (@($dupe.groups).Count -eq 1 -and @($dupe.groups[0].files).Count -eq 2) 'sha256 dupe found exact 2-file duplicate group without false positive'

    Write-Host '[7/8] 验证离线物理载体 EFU 2.0（登记 -> 拔盘删除原目录 -> 主索引依然秒搜）...'
    $reg = Invoke-XunshuJson $cli @('--data-dir', $data, 'carrier-register', $usb, '--label', '3号政务U盘', '--kind', 'usb', '--notes', '2026归档测试')
    Require ($reg.ok -eq $true) 'carrier registered'
    Remove-Item -LiteralPath $usb -Recurse -Force
    $usbHit = Invoke-XunshuJson $cli @('--data-dir', $data, 'search', '财政归档清册')
    Require ($usbHit.total -ge 1 -and $usbHit.results[0].source.Contains('3号政务U盘')) 'offline carrier searchable after unplugging'

    Write-Host '[8/8] 验证《零联网合规自检报告》与安全擦除（Shred）...'
    $compFile = Join-Path $TempRoot 'compliance.md'
    $comp = Invoke-XunshuJson $cli @('--data-dir', $data, 'compliance-report', '--markdown', '--export', $compFile)
    Require (Test-Path -LiteralPath $compFile -PathType Leaf) 'compliance markdown exported'
    $compText = [System.IO.File]::ReadAllText($compFile, $utf8)
    Require ($compText.Contains('寻枢') -and $compText.Contains('SHA-256')) 'compliance report contains SHA-256 manifest'

    $shred = Invoke-XunshuJson $cli @('--data-dir', $data, 'content-shred')
    Require ($shred.ok -eq $true) 'content-shred succeeded'

    Write-Host 'ALL 8 GOV-UPGRADE E2E ACCEPTANCE GATES PASSED!' -ForegroundColor Green
} finally {
    if (Test-Path -LiteralPath $TempRoot) {
        Remove-Item -LiteralPath $TempRoot -Recurse -Force -ErrorAction SilentlyContinue
    }
}
