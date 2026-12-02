#requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Cli,
    [Parameter(Mandatory)][string]$FixtureRoot
)

$ErrorActionPreference = 'Stop'
$cliPath = (Resolve-Path -LiteralPath $Cli).Path
$parent = Get-Item -LiteralPath (Resolve-Path -LiteralPath $FixtureRoot).Path
if (!$IsWindows -or !$parent.PSIsContainer -or $parent.FullName -notmatch '^[A-Za-z]:\\' -or
    [IO.DriveInfo]::new([IO.Path]::GetPathRoot($parent.FullName)).DriveType -ne [IO.DriveType]::Fixed) {
    throw '需要 Windows 本机固定盘上的测试父目录。'
}
for ($path = $parent; $null -ne $path; $path = $path.Parent) {
    if ($path.Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw '测试目录路径不能包含重解析点。'
    }
}

$fixture = Join-Path $parent.FullName ('scan-' + [Guid]::NewGuid().ToString('N'))
$profile = Join-Path $fixture 'profile'
$disk = Join-Path $fixture 'disk'
$desktop = Join-Path $disk 'redirected/Desktop'
$restricted = Join-Path $disk 'restricted'
$protected = Join-Path $disk 'protected.exe'
$busy = Join-Path $disk 'occupied.tmp'
$oldDesktopFile = Join-Path $desktop '已删除的合成旧文件.txt'
$newDesktopFile = Join-Path $desktop '设计心理学.pdf'
$oldRestrictedFile = Join-Path $restricted '受限目录已知合成文件.txt'
$newRestrictedFile = Join-Path $restricted '受限目录新建合成文件.txt'
$null = New-Item -ItemType Directory -Path $desktop, $restricted, $profile
foreach ($file in @($oldDesktopFile, $oldRestrictedFile, $protected, $busy)) {
    [IO.File]::WriteAllText($file, 'synthetic')
}

function Invoke-FixtureCli {
    $output = & $cliPath --data-dir $profile @args
    if ($LASTEXITCODE -ne 0) { throw "寻枢命令 $($args[0]) 失败。" }
    $output | ConvertFrom-Json
}

$sid = [Security.Principal.WindowsIdentity]::GetCurrent().User
$originalFileAcl = Get-Acl -LiteralPath $protected
$originalDirAcl = Get-Acl -LiteralPath $restricted
$lock = $null
try {
    $truth = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
    for ($group = 0; $group -lt 16; $group++) {
        $folder = Join-Path $disk "合成目录$group"
        $null = New-Item -ItemType Directory -Path $folder
        for ($number = 0; $number -lt 256; $number++) {
            $file = Join-Path $folder ('覆盖样本-{0:D3}.txt' -f $number)
            [IO.File]::WriteAllText($file, 'synthetic')
            $null = $truth.Add($file)
        }
    }
    $null = Invoke-FixtureCli init --root $disk
    $first = Invoke-FixtureCli scan
    if (!$first.published -or !$first.report.complete) { throw '初次全量扫描未完成。' }

    [IO.File]::Delete($oldDesktopFile)
    [IO.File]::WriteAllText($newDesktopFile, 'synthetic')
    [IO.File]::WriteAllText($newRestrictedFile, 'synthetic')
    $fileAcl = Get-Acl -LiteralPath $protected
    $deny = [Security.AccessControl.AccessControlType]::Deny
    $fileAcl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($sid, 'ReadData, ReadAttributes', $deny))
    Set-Acl -LiteralPath $protected -AclObject $fileAcl
    $dirAcl = Get-Acl -LiteralPath $restricted
    $dirAcl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($sid, 'ListDirectory, ReadAttributes', $deny))
    Set-Acl -LiteralPath $restricted -AclObject $dirAcl
    $lock = [IO.File]::Open($busy, 'Open', 'ReadWrite', 'None')
    try {
        $read = [IO.File]::OpenRead($protected)
        $read.Dispose()
        throw '未能复现文件读取被拒绝。'
    } catch [UnauthorizedAccessException] {
        if (($_.Exception.HResult -band 0xffff) -ne 5) { throw }
    }
    try {
        $read = [IO.File]::OpenRead($busy)
        $read.Dispose()
        throw '未能复现文件共享冲突。'
    } catch [IO.IOException] {
        if (($_.Exception.HResult -band 0xffff) -ne 32) { throw }
    }

    $partial = Invoke-FixtureCli scan
    if (!$partial.published -or $partial.report.complete -or
        $partial.report.errors.Count -ne 1 -or $partial.report.errors[0].kind -ne 'PermissionDenied') {
        throw ("拒绝访问后的发布状态有误。 " + ($partial.report | ConvertTo-Json -Depth 5 -Compress))
    }
    foreach ($case in @(
        @{ Query = '设计心理学 pdf'; Hits = 1 },
        @{ Query = '已删除的合成旧文件'; Hits = 0 },
        @{ Query = '受限目录已知合成文件'; Hits = 1 },
        @{ Query = '受限目录新建合成文件'; Hits = 0 },
        @{ Query = 'name:restricted'; Hits = 1 },
        @{ Query = 'protected exe'; Hits = 1 },
        @{ Query = 'occupied tmp'; Hits = 1 }
    )) {
        $found = Invoke-FixtureCli search $case.Query
        if ($found.total -ne $case.Hits -or $found.coverage_complete) {
            throw "查询 $($case.Query) 的结果与预期不符。"
        }
    }

    $total = $truth.Count
    $queryMs = [Collections.Generic.List[double]]::new()
    for ($offset = 0; $offset -lt $total; $offset += 500) {
        $page = Invoke-FixtureCli search '覆盖样本' --limit 500 --offset $offset
        if ($page.total -ne $total) { throw '覆盖样本总数有遗漏。' }
        foreach ($result in $page.results) {
            if (!$truth.Remove($result.path)) { throw '发现重复或意外路径。' }
        }
        $queryMs.Add($page.elapsed_ms)
    }
    if ($truth.Count -ne 0) { throw '按完整路径核对发现遗漏。' }

    $lock.Dispose()
    $lock = $null
    Set-Acl -LiteralPath $protected -AclObject $originalFileAcl
    Set-Acl -LiteralPath $restricted -AclObject $originalDirAcl
    $recovered = Invoke-FixtureCli scan
    $added = Invoke-FixtureCli search '受限目录新建合成文件'
    if (!$recovered.published -or !$recovered.report.complete -or !$added.coverage_complete -or $added.total -ne 1) {
        throw '解除限制后未恢复完整覆盖。'
    }
    [pscustomobject]@{
        result = '通过'
        synthetic_paths_checked = $total
        actual_access_denied = $true
        actual_share_conflict = $true
        indexed_filename_only = [int]$partial.report.filename_only
        desktop_pdf = $true
        inaccessible_branch_retained = $true
        old_desktop_entry_removed = $true
        complete_after_restoring_access = $true
        first_scan_ms = $first.elapsed_ms
        partial_scan_ms = $partial.elapsed_ms
        recovered_scan_ms = $recovered.elapsed_ms
        max_paged_query_ms = ($queryMs | Measure-Object -Maximum).Maximum
    } | ConvertTo-Json
} finally {
    if ($null -ne $lock) { $lock.Dispose() }
    Set-Acl -LiteralPath $protected -AclObject $originalFileAcl
    Set-Acl -LiteralPath $restricted -AclObject $originalDirAcl
    # 只清理本进程创建且路径已确认的合成样本树。
    if ([IO.Path]::GetFullPath($fixture) -eq $fixture -and
        [IO.Path]::GetDirectoryName($fixture) -eq $parent.FullName) {
        Remove-Item -LiteralPath $fixture -Recurse
    }
}
