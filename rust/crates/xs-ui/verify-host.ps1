#requires -Version 7.0
[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$Ui,
    [Parameter(Mandatory)][string]$Cli,
    [switch]$SkipContent,
    [switch]$CheckAccessibility,
    [switch]$CheckDiagnostics,
    [switch]$CheckWizard,
    [switch]$CheckCategoryFilters,
    [switch]$CheckFolderRefresh,
    [switch]$CheckPartialScan,
    [switch]$CheckVersionPaging,
    [switch]$MeasureWake,
    [string]$FixtureRoot = ''
)

$ErrorActionPreference = 'Stop'
if (!$IsWindows -or ![Environment]::UserInteractive) {
    throw '请在 Windows 交互桌面运行本验收。'
}
$uiPath = (Resolve-Path -LiteralPath $Ui).Path
$cliPath = (Resolve-Path -LiteralPath $Cli).Path
if ([IO.Path]::GetDirectoryName($uiPath) -ne [IO.Path]::GetDirectoryName($cliPath)) {
    throw 'xs-ui.exe 和 xunshu.exe 必须位于同一构建目录。'
}
if ($CheckAccessibility -or $CheckDiagnostics -or $CheckWizard -or $CheckCategoryFilters -or $CheckFolderRefresh -or $CheckPartialScan -or $CheckVersionPaging -or $MeasureWake) {
    Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
}

if (!('XunshuNativeFixture' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text;
using System.Threading;
public static class XunshuNativeFixture {
    [StructLayout(LayoutKind.Sequential)]
    private struct NotifyIconIdentifier {
        public uint cbSize;
        public IntPtr Window;
        public uint Id;
        public Guid Guid;
    }
    [StructLayout(LayoutKind.Sequential)]
    private struct Rect { public int Left, Top, Right, Bottom; }
    private delegate bool EnumProc(IntPtr window, IntPtr data);
    [DllImport("user32.dll")] private static extern bool EnumWindows(EnumProc callback, IntPtr data);
    [DllImport("user32.dll")] private static extern uint GetWindowThreadProcessId(IntPtr window, out uint pid);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] private static extern int GetWindowText(IntPtr window, StringBuilder text, int size);
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] private static extern int GetClassName(IntPtr window, StringBuilder text, int size);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr window, uint message, IntPtr wparam, IntPtr lparam);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr window);
    [DllImport("shell32.dll")] private static extern int Shell_NotifyIconGetRect(ref NotifyIconIdentifier icon, out Rect rect);
    public static bool HasTrayIcon(IntPtr window) {
        var id = new NotifyIconIdentifier { cbSize = (uint)Marshal.SizeOf<NotifyIconIdentifier>(), Window = window, Id = 1 };
        return Shell_NotifyIconGetRect(ref id, out _) == 0;
    }
    public static IntPtr Find(int process, string title, string className) {
        return FindWindow(process, title, className, false);
    }
    private static IntPtr FindWindow(int process, string title, string className, bool visible) {
        IntPtr match = IntPtr.Zero;
        EnumWindows(delegate(IntPtr window, IntPtr data) {
            uint owner;
            GetWindowThreadProcessId(window, out owner);
            if ((process != 0 && owner != (uint)process) || (visible && !IsWindowVisible(window))) return true;
            var value = new StringBuilder(256);
            if (!String.IsNullOrEmpty(className)) {
                GetClassName(window, value, value.Capacity);
                if (value.ToString() != className) return true;
            }
            if (!String.IsNullOrEmpty(title)) {
                value.Clear();
                GetWindowText(window, value, value.Capacity);
                if (value.ToString() != title) return true;
            }
            match = window;
            return false;
        }, IntPtr.Zero);
        return match;
    }
    public static double MeasureQuickVisible(IntPtr host, int expectedRenderer, out IntPtr shown) {
        const string quickTitle = "寻枢 · 快捷搜索";
        shown = IntPtr.Zero;
        if (FindWindow(expectedRenderer, quickTitle, null, true) != IntPtr.Zero)
            throw new InvalidOperationException("测量前快捷窗口必须隐藏。");
        var timer = Stopwatch.StartNew();
        if (!PostMessage(host, 0x8002, IntPtr.Zero, IntPtr.Zero))
            throw new InvalidOperationException("无法分派快搜热键消息。");
        while (timer.Elapsed.TotalSeconds < 8) {
            shown = FindWindow(expectedRenderer, quickTitle, null, true);
            if (shown != IntPtr.Zero) return timer.Elapsed.TotalMilliseconds;
            Thread.Sleep(1);
        }
        throw new TimeoutException("计时窗口内未观察到可见的快捷窗口。");
    }
}
'@
}

function Start-UiFixture([string[]]$Arguments, [string]$TestHome = '') {
    $start = [Diagnostics.ProcessStartInfo]::new($uiPath)
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    if ($TestHome) { $start.Environment['USERPROFILE'] = $TestHome }
    foreach ($argument in $Arguments) { $start.ArgumentList.Add($argument) }
    [Diagnostics.Process]::Start($start)
}

function Wait-Fixture([scriptblock]$Check, [string]$Description) {
    $deadline = [Diagnostics.Stopwatch]::StartNew()
    do {
        $value = & $Check
        if ($value) { return $value }
        Start-Sleep -Milliseconds 120
    } while ($deadline.Elapsed.TotalSeconds -lt 18)
    throw "等待超时：$Description"
}

function Find-AccessibleItem([IntPtr]$Window, [string]$Name) {
    $condition = [System.Windows.Automation.PropertyCondition]::new(
        [System.Windows.Automation.AutomationElement]::NameProperty, $Name)
    try {
        $root = [System.Windows.Automation.AutomationElement]::FromHandle($Window)
        if ($root) { $root.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $condition) }
    } catch [System.Windows.Automation.ElementNotAvailableException] { }
}

function Invoke-WizardButton([IntPtr]$Window, [string]$Label) {
    $item = Wait-Fixture { Find-AccessibleItem $Window $Label } "向导按钮 $Label"
    $item.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
}

function Test-Wizard([string]$Fixture) {
    $testHome = Join-Path $Fixture 'wizard-home'
    $docs = Join-Path $testHome 'Documents'
    $data = Join-Path $Fixture 'wizard-profile'
    $settings = Join-Path $data 'settings.json'
    [void][IO.Directory]::CreateDirectory($docs)
    [IO.File]::WriteAllText((Join-Path $docs '估算合成报告.txt'), '只用于向导验收。')
    $watch = [Diagnostics.Stopwatch]::StartNew()
    $process = Start-UiFixture @('--data-dir', $data) $testHome
    try {
        $renderer = Wait-Fixture { Find-Renderer $process.Id '寻枢 · 本地文件搜索' } '新配置向导窗口'
        $window = [XunshuNativeFixture]::Find($renderer.Id, '寻枢 · 本地文件搜索', $null)
        Invoke-WizardButton $window '一键使用常用目录直达确认'
        if (![XunshuNativeFixture]::PostMessage($window, 0x0112, [IntPtr]0xf020, [IntPtr]::Zero)) { throw '无法最小化向导。' }
        $null = Wait-Fixture { ![XunshuNativeFixture]::IsWindowVisible($window) } '隐藏未确认的向导'
        Invoke-Activation @('--data-dir', $data)
        $null = Wait-Fixture { [XunshuNativeFixture]::IsWindowVisible($window) } '恢复同一个向导窗口'
        # 首次展示向导可保存提醒次数。试扫不可修改配置或发布索引。
        $beforeEstimate = if (Test-Path -LiteralPath $settings) {
            $initial = Get-Content -LiteralPath $settings -Raw -Encoding UTF8 | ConvertFrom-Json
            if ($initial.setup_state -ne 'not_started' -or @($initial.roots).Count -ne 0) {
                throw '确认前已授权搜索范围。'
            }
            (Get-FileHash -LiteralPath $settings -Algorithm SHA256).Hash
        }
        Invoke-WizardButton $window '试扫并估算'
        $estimate = Wait-Fixture {
            try {
                $root = [System.Windows.Automation.AutomationElement]::FromHandle($window)
                $items = $root.FindAll([System.Windows.Automation.TreeScope]::Descendants,
                    [System.Windows.Automation.Condition]::TrueCondition)
                foreach ($item in $items) {
                    if ($item.Current.Name -like '试扫检查 *预计收录 *') { return $item.Current.Name }
                }
            } catch [System.Windows.Automation.ElementNotAvailableException] { }
        } '明确显示已估算条目与时间'
        $afterEstimate = if (Test-Path -LiteralPath $settings) {
            (Get-FileHash -LiteralPath $settings -Algorithm SHA256).Hash
        }
        if ($beforeEstimate -ne $afterEstimate -or
            (Test-Path -LiteralPath (Join-Path $data 'index/CURRENT.json'))) {
            throw '试扫提前保存了设置或发布了索引。'
        }
        Invoke-WizardButton $window '保存并开始扫描'
        $null = Wait-Fixture {
            if (Test-Path -LiteralPath (Join-Path $data 'index/CURRENT.json')) {
                $result = & $cliPath --data-dir $data search '估算合成报告' | ConvertFrom-Json
                $LASTEXITCODE -eq 0 -and $result.total -eq 1
            }
        } '确认后的首个合成命中'
        $saved = Get-Content -LiteralPath $settings -Raw -Encoding UTF8 | ConvertFrom-Json
        if ($saved.mode -ne 'standard' -or $saved.content_enabled -or
            @($saved.roots).Count -ne 1 -or $saved.roots[0].path -ne $docs) {
            throw '推荐设置偏离了显式确认的标准范围。'
        }
        [pscustomobject]@{ estimate = $estimate; synthetic_first_hit_ms = $watch.ElapsedMilliseconds; retained_on_minimize = $true }
    } finally {
        if (!$process.HasExited) { $process.Kill(); $process.WaitForExit() }
        $process.Dispose()
    }
}

function Find-Renderer([int]$HostId, [string]$Title) {
    $children = @(Get-CimInstance Win32_Process -Filter "ParentProcessId=$HostId" |
        Where-Object { $_.ExecutablePath -eq $uiPath -and $_.CommandLine -like '*--desktop-render*' })
    foreach ($child in $children) {
        $window = [XunshuNativeFixture]::Find($child.ProcessId, $Title, $null)
        if ($window -ne [IntPtr]::Zero) { return [pscustomobject]@{ Id = [int]$child.ProcessId; Window = $window } }
    }
}

function Invoke-Activation([string[]]$Arguments) {
    $activation = Start-UiFixture $Arguments
    try {
        if (!$activation.WaitForExit(7000) -or $activation.ExitCode -ne 0) { throw '同配置二次启动没有退出并移交请求。' }
    } finally {
        if (!$activation.HasExited) { $activation.Kill() }
        $activation.Dispose()
    }
}

function Invoke-UiDiagnostic([string[]]$Arguments, [string]$ExpectedTitle = '') {
    $start = [Diagnostics.ProcessStartInfo]::new($uiPath)
    $start.UseShellExecute = $false
    $start.CreateNoWindow = $true
    $start.RedirectStandardError = $true
    foreach ($argument in $Arguments) { $start.ArgumentList.Add($argument) }
    $process = [Diagnostics.Process]::Start($start)
    try {
        $stderr = $process.StandardError.ReadToEndAsync()
        if ($ExpectedTitle) {
            $null = Wait-Fixture {
                $window = [XunshuNativeFixture]::Find($process.Id, $ExpectedTitle, $null)
                if ($window -ne [IntPtr]::Zero) { $window }
            } $ExpectedTitle
        }
        if (!$process.WaitForExit(20000)) { throw '原生界面诊断未退出。' }
        [pscustomobject]@{ Exit = $process.ExitCode; ErrorText = $stderr.GetAwaiter().GetResult() }
    } finally {
        if (!$process.HasExited) { $process.Kill() }
        $process.Dispose()
    }
}

if (!$FixtureRoot) { $FixtureRoot = Join-Path $PSScriptRoot '../../test-tmp' }
$fixtureParent = Get-Item -LiteralPath (Resolve-Path -LiteralPath $FixtureRoot).Path -Force
if (!$fixtureParent.PSIsContainer -or $fixtureParent.FullName -notmatch '^[A-Za-z]:\\' -or
    [IO.DriveInfo]::new($fixtureParent.PSDrive.Root).DriveType -ne [IO.DriveType]::Fixed) {
    throw '验收样本父目录必须在本机固定磁盘上。'
}
for ($current = $fixtureParent; $null -ne $current; $current = $current.Parent) {
    if ($current.Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw '验收样本路径包含重解析点。'
    }
}
$fixture = Join-Path $fixtureParent.FullName ('ui-host-' + [Guid]::NewGuid().ToString('N'))
$documents = Join-Path $fixture 'documents'
$profile = Join-Path $fixture 'profile'
$null = New-Item -ItemType Directory -Path $documents, $profile
[IO.File]::WriteAllText((Join-Path $documents '合成报告.txt'), '只用于 Windows 原生界面回归。原生正文验收。')
if ($CheckVersionPaging) {
    $old = Join-Path $documents '合成报告.txt'
    $latest = Join-Path $documents '合成报告_终稿.txt'
    $stamp = [DateTime]::new(2025,1,1,0,0,0,[DateTimeKind]::Utc)
    [IO.File]::SetLastWriteTimeUtc($old, $stamp)
    foreach ($n in 1..200) {
        $filler = Join-Path $documents ("合成报告-档案{0:d3}.pdf" -f $n)
        [IO.File]::WriteAllText($filler, '合成样本')
        [IO.File]::SetLastWriteTimeUtc($filler, $stamp.AddDays($n))
    }
    [IO.File]::WriteAllText($latest, '终稿合成样本')
    [IO.File]::SetLastWriteTimeUtc($latest, $stamp.AddDays(201))
}
if ($CheckCategoryFilters) {
    foreach ($file in @('合成报告.md','合成报告.PNG','合成报告.mp3','合成报告.mp4','合成报告.tar.gz','合成报告-无扩展')) {
        [IO.File]::WriteAllText((Join-Path $documents $file), '仅用于文件名筛选验收。')
    }
    [void][IO.Directory]::CreateDirectory((Join-Path $documents '合成报告-目录.pdf'))
}
$init = @('--data-dir', $profile, 'init', '--root', $documents)
if ($CheckFolderRefresh -or $CheckPartialScan) {
    $sibling = Join-Path $fixture 'sibling'
    $null = New-Item -ItemType Directory -Path $sibling
    $init += @('--root', $sibling)
}
$null = & $cliPath @init
if ($LASTEXITCODE -ne 0) { throw '无法建立合成设置。' }
$seedScan = & $cliPath --data-dir $profile scan
if ($LASTEXITCODE -ne 0) { throw '无法建立合成文件名索引。' }

$hostProcess = Start-UiFixture @('--data-dir', $profile, '--quick', '--query', '合成')
try {
    $hostWindow = Wait-Fixture {
        $window = [XunshuNativeFixture]::Find($hostProcess.Id, $null, 'Xunshu.DesktopHost')
        if ($window -ne [IntPtr]::Zero) { $window }
    } 'Windows 托盘宿主'
    $null = Wait-Fixture { [XunshuNativeFixture]::HasTrayIcon($hostWindow) } 'Explorer 通知区域图标'
    $quick = Wait-Fixture { Find-Renderer $hostProcess.Id '寻枢 · 快捷搜索' } '快捷搜索原生窗口'
    Invoke-Activation @('--data-dir', $profile, '--query', '合成报告')
    $main = Wait-Fixture { Find-Renderer $hostProcess.Id '寻枢 · 本地文件搜索' } '现有进程切换到主窗口'
    if ($main.Id -ne $quick.Id) { throw '切换视图启动了重复渲染进程。' }
    $accessibility = $null
    if ($CheckAccessibility) {
        $resultLabel = '合成报告.txt，' + (Join-Path $documents '合成报告.txt')
        foreach ($name in @('本地文件搜索', $resultLabel)) {
            $null = Wait-Fixture { Find-AccessibleItem $main.Window $name } "可访问性节点 $name"
        }
        $accessibility = $true
    }
    $categoryFilters = $null
    if ($CheckCategoryFilters) {
        $categoryFilters = [ordered]@{}
        $report = '合成报告.txt'
        $image = '合成报告.PNG'
        foreach ($case in @(
            @{ Label='文档'; Expected=$report; Excluded=$image },
            @{ Label='图片'; Expected=$image; Excluded=$report },
            @{ Label='音频'; Expected='合成报告.mp3'; Excluded=$image },
            @{ Label='视频'; Expected='合成报告.mp4'; Excluded=$image },
            @{ Label='压缩包'; Expected='合成报告.tar.gz'; Excluded=$image },
            @{ Label='其他'; Expected='合成报告-无扩展'; Excluded=$image },
            @{ Label='文件夹'; Expected='合成报告-目录.pdf'; Excluded=$report },
            @{ Label='全部'; Expected=$image; Excluded=$null }
        )) {
            $button = Wait-Fixture { Find-AccessibleItem $main.Window $case.Label } "文件类型筛选 $($case.Label)"
            $button.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
            $expectedName = $case.Expected + '，' + (Join-Path $documents $case.Expected)
            $null = Wait-Fixture { Find-AccessibleItem $main.Window $expectedName } "筛选命中 $expectedName"
            if ($case.Excluded) {
                $excludedName = $case.Excluded + '，' + (Join-Path $documents $case.Excluded)
                if (Find-AccessibleItem $main.Window $excludedName) {
                    throw "筛选 $($case.Label) 显示了应排除的结果 $excludedName"
                }
            }
            $categoryFilters[$case.Label] = $true
        }
    }
    $versionPaging = $null
    if ($CheckVersionPaging) {
        $initialGeneration = ($seedScan | ConvertFrom-Json).generation
        $null = Wait-Fixture {
            $snapshot = & $cliPath --data-dir $profile search '合成报告' | ConvertFrom-Json
            $LASTEXITCODE -eq 0 -and $snapshot.generation -gt $initialGeneration
        } '等待后台监听发布首轮校准，避免翻页时切换代次'
        $sort = Wait-Fixture { Find-AccessibleItem $main.Window '修改时间' } '版本组全局排序入口'
        $sort.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
        $null = Wait-Fixture { Find-AccessibleItem $main.Window '第 1–200 组' } '首屏按版本组分页'
        $next = Wait-Fixture { Find-AccessibleItem $main.Window '下一页' } '版本组翻页按钮'
        $next.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
        $null = Wait-Fixture { Find-AccessibleItem $main.Window '第 201–201 组' } '次页只有最后一个版本组'
        $null = Wait-Fixture { Find-AccessibleItem $main.Window "合成报告_终稿.txt，$latest" } '次页显示最新版本'
        $version = Wait-Fixture { Find-AccessibleItem $main.Window '+1 个版本' } '显示一个旧版本'
        $version.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
        $null = Wait-Fixture { Find-AccessibleItem $main.Window "合成报告.txt，$old" } '展开找回旧版文件'
        $versionPaging = $true
    }
    $folderRefresh = $null
    if ($CheckFolderRefresh) {
        $entry = Wait-Fixture { Find-AccessibleItem $main.Window '补扫单个目录' } '指定目录补扫入口'
        $entry.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
        $folder = Wait-Fixture {
            $window = [System.Windows.Automation.AutomationElement]::FromHandle($main.Window)
            $criterion = [System.Windows.Automation.PropertyCondition]::new(
                [System.Windows.Automation.AutomationElement]::NameProperty, 'documents')
            $window.FindAll([System.Windows.Automation.TreeScope]::Descendants, $criterion) |
                Where-Object {
                    $_.Current.ControlType -in @(
                        [System.Windows.Automation.ControlType]::Button,
                        [System.Windows.Automation.ControlType]::MenuItem)
                } | Select-Object -First 1
        } '补扫菜单中的测试目录按钮'
        $folder.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
        $null = Wait-Fixture {
            $window = [System.Windows.Automation.AutomationElement]::FromHandle($main.Window)
            $window.FindAll(
                [System.Windows.Automation.TreeScope]::Descendants,
                [System.Windows.Automation.Condition]::TrueCondition
            ) | Where-Object { $_.Current.Name -like '指定目录已刷新：*' } | Select-Object -First 1
        } '托盘宿主完成并发布指定目录补扫'
        $folderRefresh = $true
    }
    $partialScan = $null
    if ($CheckPartialScan) {
        # 使已配置的合成根暂时不可用，保留其他位置的搜索能力。
        [IO.Directory]::Delete($sibling)
        try {
            $scan = Wait-Fixture { Find-AccessibleItem $main.Window '重新扫描范围' } '全范围扫描入口'
            $scan.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
            $null = Wait-Fixture { Find-AccessibleItem $main.Window '扫描详情 · 1 个读取问题' } '主窗口折叠显示扫描诊断'
            Invoke-Activation @('--data-dir', $profile, '--quick', '--query', '合成报告')
            $quickPartial = Wait-Fixture { Find-Renderer $hostProcess.Id '寻枢 · 快捷搜索' } '部分覆盖时切换快捷窗'
            $null = Wait-Fixture {
                $window = [System.Windows.Automation.AutomationElement]::FromHandle($quickPartial.Window)
                $window.FindAll([System.Windows.Automation.TreeScope]::Descendants, [System.Windows.Automation.Condition]::TrueCondition) |
                    Where-Object { $_.Current.Name -like '合成报告.txt*' } | Select-Object -First 1
            } '快捷窗照常显示文件命中'
            if (Find-AccessibleItem $quickPartial.Window '扫描详情 · 1 个读取问题') {
                throw '快捷窗显示了扫描诊断详情。'
            }
            Invoke-Activation @('--data-dir', $profile, '--query', '合成报告')
            $main = Wait-Fixture { Find-Renderer $hostProcess.Id '寻枢 · 本地文件搜索' } '返回主窗口'
            $partialScan = $true
        } finally {
            [void][IO.Directory]::CreateDirectory($sibling)
        }
    }
    $diagnosticsPanel = $null
    $diagnosticsCliExport = $null
    if ($CheckDiagnostics) {
        $openDiagnostics = Wait-Fixture { Find-AccessibleItem $main.Window '索引状态' } '索引状态入口'
        $openDiagnostics.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
        $null = Wait-Fixture { Find-AccessibleItem $main.Window '索引　可读' } '索引状态面板显示诊断结果'
        $null = Wait-Fixture { Find-AccessibleItem $main.Window '导出脱敏报告' } '诊断面板导出入口'
        $diagnosticsPanel = $true

        # 导出调用由 CLI 单独取证，UIA 只验证面板及其入口。
        $reportPath = Join-Path $fixture 'diagnostics-export.json'
        $null = & $cliPath --data-dir $profile doctor --json --export $reportPath
        if ($LASTEXITCODE -ne 0) { throw '无法导出本机诊断报告。' }
        $raw = [IO.File]::ReadAllText($reportPath)
        $report = $raw | ConvertFrom-Json
        if ($report.schema -ne 1 -or $report.network -ne $false -or $report.index.state -ne 'readable' -or
            $raw.Contains('合成报告') -or $raw.Contains((Split-Path -Leaf $fixture))) {
            throw '诊断报告状态或脱敏校验失败。'
        }
        $diagnosticsCliExport = $true
    }
    # 驱动已识别的热键消息，实体键盘的低级钩子仍需实机人工输入。
    if (![XunshuNativeFixture]::PostMessage($hostWindow, 0x8002, [IntPtr]::Zero, [IntPtr]::Zero)) { throw '无法发送快捷框切换消息。' }
    $quick = Wait-Fixture { Find-Renderer $hostProcess.Id '寻枢 · 快捷搜索' } '热键分派切回快捷框'
    if (![XunshuNativeFixture]::PostMessage($hostWindow, 0x8002, [IntPtr]::Zero, [IntPtr]::Zero)) { throw '无法发送快捷框隐藏消息。' }
    $null = Wait-Fixture { ![XunshuNativeFixture]::IsWindowVisible($quick.Window) } '热键隐藏快捷框'
    $watch = Wait-Fixture {
        Get-CimInstance Win32_Process -Filter "ParentProcessId=$($hostProcess.Id)" |
            Where-Object { $_.ExecutablePath -eq $cliPath -and $_.CommandLine -like '* watch' } |
            Select-Object -First 1
    } '隐藏时后台监听仍在运行'
    [IO.File]::WriteAllText((Join-Path $documents '隐藏新增合成条目.txt'), '本地监听回归。')
    $null = Wait-Fixture {
        $result = & $cliPath --data-dir $profile search '隐藏新增合成条目' | ConvertFrom-Json
        $LASTEXITCODE -eq 0 -and $result.total -eq 1
    } '隐藏期间新建文件已发布'
    $privateBytes = (Get-Process -Id $hostProcess.Id, $watch.ProcessId | Measure-Object -Sum PrivateMemorySize64).Sum
    $wake = $null
    if ($MeasureWake) {
        $warm = @()
        foreach ($sample in 1..5) {
            $shown = [IntPtr]::Zero
            $warm += [XunshuNativeFixture]::MeasureQuickVisible($hostWindow, $quick.Id, [ref]$shown)
            if ($quick.Window -ne $shown) { throw '热唤醒应恢复同一个原生窗口。' }
            if ($sample -eq 1) {
                $null = Wait-Fixture {
                    $focused = [System.Windows.Automation.AutomationElement]::FocusedElement
                    $focused -and $focused.Current.ProcessId -eq $quick.Id -and
                        $focused.Current.ControlType -eq [System.Windows.Automation.ControlType]::Edit
                } '快捷搜索输入框恢复键盘焦点'
                $hide = Wait-Fixture { Find-AccessibleItem $quick.Window '隐藏' } '快捷搜索隐藏按钮'
                $hide.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
            } elseif (![XunshuNativeFixture]::PostMessage($hostWindow, 0x8002, [IntPtr]::Zero, [IntPtr]::Zero)) {
                throw '无法隐藏计时窗口。'
            }
            $null = Wait-Fixture { ![XunshuNativeFixture]::IsWindowVisible($quick.Window) } '热唤醒后再次隐藏快捷框'
        }
        $parkedProcesses = Get-Process -Id $hostProcess.Id, $watch.ProcessId, $quick.Id
        $parkedBytes = ($parkedProcesses | Measure-Object -Sum PrivateMemorySize64).Sum
        $parkedWorkingSet = ($parkedProcesses | Measure-Object -Sum WorkingSet64).Sum
        $null = Wait-Fixture {
            !(Get-Process -Id $quick.Id -ErrorAction SilentlyContinue)
        } '保温到期后回收渲染进程'
        $sortedWarm = @($warm | Sort-Object)
        $shown = [IntPtr]::Zero
        $cold = [XunshuNativeFixture]::MeasureQuickVisible($hostWindow, 0, [ref]$shown)
        $afterExpiry = Wait-Fixture { Find-Renderer $hostProcess.Id '寻枢 · 快捷搜索' } '回收后重新创建快捷窗口'
        if ($afterExpiry.Window -ne $shown -or $afterExpiry.Id -eq $quick.Id) {
            throw '回收后应由测试宿主创建新窗口。'
        }
        $wake = [ordered]@{
            measurement = 'host_dispatch_to_visible_window'
            cold_after_expiry_ms = $cold
            parked_wake_ms = $warm
            parked_wake_median_ms = $sortedWarm[2]
            parked_private_bytes = $parkedBytes
            parked_working_set_bytes = $parkedWorkingSet
            editor_focus_observed = $true
            hide_button_reused_window = $true
        }
    }
    Invoke-Activation @('--data-dir', $profile, '--quick')
    $reopened = Wait-Fixture { Find-Renderer $hostProcess.Id '寻枢 · 快捷搜索' } '关闭后重新唤起'
    $null = Wait-Fixture { [XunshuNativeFixture]::IsWindowVisible($reopened.Window) } '重新唤起显示原生窗口'
    Invoke-Activation @('--data-dir', $profile)
    $minimized = Wait-Fixture { Find-Renderer $hostProcess.Id '寻枢 · 本地文件搜索' } '最小化测试主窗口'
    $mainWindow = [XunshuNativeFixture]::Find($minimized.Id, '寻枢 · 本地文件搜索', $null)
    if (![XunshuNativeFixture]::PostMessage($mainWindow, 0x0112, [IntPtr]0xf020, [IntPtr]::Zero)) { throw '无法发送系统最小化消息。' }
    $null = Wait-Fixture { !(Get-Process -Id $minimized.Id -ErrorAction SilentlyContinue) } '最小化后释放渲染进程'
    if ($hostProcess.HasExited -or ![XunshuNativeFixture]::HasTrayIcon($hostWindow)) { throw '最小化后托盘退出。' }
    if (![XunshuNativeFixture]::PostMessage($hostWindow, 0x8001, [IntPtr]::Zero, [IntPtr]0x0400)) { throw '无法分派通知区域激活消息。' }
    $reopened = Wait-Fixture { Find-Renderer $hostProcess.Id '寻枢 · 快捷搜索' } '托盘激活重新显示快捷框'
    if (![XunshuNativeFixture]::PostMessage($hostWindow, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)) { throw '无法退出托盘宿主。' }
    if (!$hostProcess.WaitForExit(7000) -or $hostProcess.ExitCode -ne 0) { throw '托盘宿主退出失败。' }
    $null = Wait-Fixture {
        !(Get-Process -Id $reopened.Id, $watch.ProcessId -ErrorAction SilentlyContinue)
    } '宿主退出回收渲染和监听进程'
    $contentPreview = $null
    $cjkFont = $null
    if (!$SkipContent) {
        $null = & $cliPath --data-dir $profile content-configure --root $documents
        if ($LASTEXITCODE -ne 0) { throw '无法为合成样本授权正文范围。' }
        $null = & $cliPath --data-dir $profile content-rebuild
        if ($LASTEXITCODE -ne 0) { throw '无法建立合成正文索引。' }
        $content = Invoke-UiDiagnostic @('--data-dir', $profile, '--content', '--smoke-test', '--query', '原生正文验收') '寻枢 · 本地文件搜索'
        if ($content.Exit -ne 0 -or $content.ErrorText -notmatch 'XS_UI_CONTENT_SMOKE_OK cjk_font=true') {
            throw "正文预览或中文字体校验失败：$($content.ErrorText)"
        }
        $badFont = Join-Path $fixture '损坏字体.otf'
        [IO.File]::WriteAllText($badFont, '合成损坏字体')
        $invalid = Invoke-UiDiagnostic @('--data-dir', $profile, '--smoke-test', '--font', $badFont)
        if ($invalid.Exit -eq 0 -or $invalid.ErrorText -notmatch '无法识别字体格式') { throw '损坏字体没有返回明确的中文错误。' }
        $contentPreview = $true
        $cjkFont = $true
    }
    $wizard = if ($CheckWizard) { Test-Wizard $fixture } else { $null }
    [pscustomobject]@{ result = '通过'; fixture = $fixture; hidden_private_bytes = $privateBytes; native_window = $true; single_instance = $true; tray_registered = $true; minimize_to_tray = $true; tray_activation_dispatch = $true; hotkey_dispatch = $true; physical_ctrl = $false; hidden_watch = $true; exit_cleanup = $true; wake_latency = $wake; content_preview = $contentPreview; cjk_font = $cjkFont; windows_uia = $accessibility; filename_category_filters = $categoryFilters; version_paging_uia = $versionPaging; targeted_folder_refresh = $folderRefresh; partial_scan_uia = $partialScan; diagnostics_panel_uia = $diagnosticsPanel; diagnostics_cli_export = $diagnosticsCliExport; synthetic_wizard = $wizard } | ConvertTo-Json
} finally {
    if (!$hostProcess.HasExited) { $hostProcess.Kill(); $hostProcess.WaitForExit() }
    $hostProcess.Dispose()
}
