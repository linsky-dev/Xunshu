# 寻枢 Windows GNU 锁定离线工具链辅助脚本
# 自动探测同时具备 dlltool.exe 与 as.exe 的完整 MinGW binutils（必要时回退 rustup self-contained），
# 并使用 PowerShell 原生 $args 避免 PowerShell 5.1 吞掉 `--` 参数（如 `cargo fmt -- --check`、`clippy -- -D warnings`）。

$ErrorActionPreference = 'Stop'
$toolchain = '1.99.1-x86_64-pc-windows-gnu'
$rustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $env:USERPROFILE '.rustup' }
$toolchainBin = Join-Path $rustupHome "toolchains\$toolchain\bin"
$selfContained = Join-Path $rustupHome "toolchains\$toolchain\lib\rustlib\x86_64-pc-windows-gnu\bin\self-contained"
$cargoExe = Join-Path $toolchainBin 'cargo.exe'

if (-not (Test-Path $cargoExe)) {
    Write-Error "未找到工具链 cargo.exe（期望位置：$cargoExe）。请先确认已安装 rustup 工具链 $toolchain。"
    exit 1
}

$mingwCandidates = @()
if ($env:XUNSHU_MINGW_BIN) { $mingwCandidates += $env:XUNSHU_MINGW_BIN }
$mingwCandidates += @(
    'C:\msys64\mingw64\bin',
    'C:\msys64\ucrt64\bin',
    'C:\Strawberry\c\bin',
    'C:\mingw64\bin'
)

$selectedMingw = $null
foreach ($cand in $mingwCandidates) {
    if ($cand -and (Test-Path (Join-Path $cand 'dlltool.exe')) -and (Test-Path (Join-Path $cand 'as.exe'))) {
        $selectedMingw = $cand
        break
    }
}

$prepend = @($toolchainBin)
if ($selectedMingw) {
    $prepend += $selectedMingw
}
if (Test-Path $selfContained) {
    $prepend += $selfContained
}
$env:PATH = ($prepend -join ';') + ';' + $env:PATH

$rustRoot = Split-Path -Parent $PSScriptRoot
Push-Location $rustRoot
try {
    & $cargoExe @args
    exit $LASTEXITCODE
} finally {
    Pop-Location
}
