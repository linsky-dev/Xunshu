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

R29 的系统级安装在统信 V20 专业版 1070 AMD64 上因签名被拒绝。经目标系统认可的签名版本仍需另行复验。候选包计划安装到 /opt/xunshu-test。升级前退出所有旧进程并备份数据。需要回退时退出新版、恢复上一版包和与其匹配的数据备份。请勿让两个版本同时写入一个索引。

历史构建脚本及旧版验证记录不作为本次发布依据。当前状态见 [验证说明](VALIDATION.md)。


## GitHub Actions

进入 [统信 UOS 双架构打包与验收](https://github.com/linsky-dev/Xunshu/actions/workflows/uos.yml)，点击 Run workflow，分支选 main。工作流仅接受手动触发，仓库权限为 contents: read。两种模式使用独立的并发分组。

- `build` 在 AMD64 和 ARM64 原生运行器编译，核验资源与 GLIBC 要求，再做应用回归。各架构通过后上传一个包含 DEB 与 SHA256SUMS 的制品，保留 7 天。工作流不会自动发布或替换 Release。
- `release-r29` 直接从 Release 下载两个已发布的 DEB，核对固定的摘要、版本、架构及 ELF 依赖，然后测试其中的程序。该模式不生成新包。

两种模式都会运行 scripts/verify-uos-office.py、crates/xs-ui/verify-xvfb.sh 和 scripts/verify-install.py。ARM64 还会验证关闭 GLX 时的 EGL 窗口启动。运行器使用 Linux，验收覆盖应用载荷与内置安装管理器。统信系统签名校验、菜单集成及系统级升级需另行验收。
