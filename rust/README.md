# 寻枢 R29 构建说明

使用 Rust 1.99.1 和本目录 Cargo.lock。首次离线构建前需在开发机准备好锁定依赖、对应平台工具链和资源。发布安装包及 SHA256SUMS 见 [R29 发布页](https://github.com/linsky-dev/Xunshu/releases/tag/v0.20.0-rc.1-r29)。

## Windows x64

在本目录使用 PowerShell 7、MinGW 和 Inno Setup。自定义工具链通过 XUNSHU_MINGW_BIN 指定。复用经校验的 R29 离线资源时，先将下载的 Windows 安装包放在仓库根的 dist/installer 下。先在独立输出目录完成编译与载荷核对。重建安装包要指定新输出目录，避免覆盖模板。

```powershell
./scripts/cargo-gnu.ps1 build --release --workspace --bins --locked --offline
./scripts/acceptance/package-verified.ps1 -CandidateRevision R29
iscc /O"..\dist\rebuilt" /DAppVersion=0.20.0-rc.1 /DCandidateRevision=R29 /DPayloadDir="$((Resolve-Path ..\dist\candidate-r29).Path)" scripts\xunshu-setup-r27.iss
```

## 统信 UOS

以下为 Linux Bash 命令，在本目录执行。使用 Python 3.11 以上、binutils、dpkg-deb。按架构提供兼容 GLIBC 2.28 的工具链及目标标准库。交叉编译时需为目标配置 Cargo linker、CC 和 AR。本次 x86_64 使用 Zig 0.15.2 的 x86_64-linux-gnu.2.28 目标，aarch64 使用 Arm GNU 8.3 及 GLIBC 2.28 目标库。保留 vendor/glutin-winit 的 ARM64 EGL 补丁。

从 [历史发布页](https://github.com/linsky-dev/Xunshu/releases/tag/v0.18.0-alpha.11) 下载对应架构的 Xunshu-UOS-ARCH-Test.deb，放入仓库根目录的 dist/resources。打包脚本按固定摘要验证后仅取 resources 和 self-test。五个原生程序均从本轮编译目录读取。以下示例构建 AMD64，ARM64 请改用 arch=arm64 及 target=aarch64-unknown-linux-gnu。

```bash
set -eu
arch=amd64
target=x86_64-unknown-linux-gnu
export CARGO_PROFILE_RELEASE_LTO=false CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16
cargo build --release --workspace --bins --offline --locked --target "$target"
cargo metadata --offline --locked --format-version 1 > target/metadata.json
python3 scripts/collect_licenses.py target/metadata.json --output target/notices
python3 scripts/package-uos.py --arch "$arch" --bins "target/$target/release" --base "../dist/resources/Xunshu-UOS-$arch-Test.deb" --notices target/notices --out ../dist/installer
```

目标机使用系统应用安装器打开对应 .deb。候选版安装到 /opt/xunshu-test。升级前退出所有旧进程并备份数据。需要回退时退出新版、恢复上一版包和与其匹配的数据备份。请勿让两个版本同时写入一个索引。

历史构建脚本及旧版验证记录不作为本次发布依据。当前状态见 [验证说明](VALIDATION.md)。
