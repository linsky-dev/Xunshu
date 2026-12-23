# 寻枢构建说明

## Windows R30 兼容构建

Windows 10/11 x64 版复用 R29 已校验的后台程序和模型资源，只替换窗口程序并加入独立软件渲染组件。Win7 SP1 x64 预览版重新构建全部五个 EXE，使用独立安装目录及数据目录。两个版本共用的打包脚本会检查发布包、Mesa 和 PDFium 的摘要，再解包新安装程序，逐项复核载荷。

从仓库根目录运行以下 PowerShell 命令。指定的工作目录需要尚不存在。预先准备 [R29 Windows x64 基线包](https://github.com/linsky-dev/Xunshu/releases/tag/v0.20.0-rc.1-r29)、[Mesa 的 release-msvc 压缩包](https://github.com/pal1000/mesa-dist-win/releases/tag/24.3.4)、Inno Setup 6、完整的 MinGW 工具链及 Cargo 离线依赖。将 Mesa 归档放在 `dist/resources`，安装程序放在 `dist/installer`。

```powershell
./rust/scripts/cargo-gnu.ps1 build -p xs-ui --release --locked --offline --bin xs-ui
./rust/scripts/acceptance/build-compatible.ps1 -WorkDir "$PWD/dist/build-r30" -BinaryDir rust/target/release -BaseInstaller dist/installer/Xunshu-Setup-0.20.0-rc.1-R29-win64.exe -MesaArchive dist/resources/mesa3d-24.3.4-release-msvc.7z -Compiler (Get-Command ISCC.exe).Source
python -X utf8 rust/scripts/verify-windows-compatible.py dist/build-r30/verified
```

Win7 专用构建请使用 [Windows 7 x64 兼容构建](https://github.com/linsky-dev/Xunshu/actions/workflows/windows7.yml) 的 Run workflow。它在一次性检出目录中为 `x86_64-win7-windows-msvc` 重建标准库，检查已知不兼容的导入，再在 Windows 运行器上打包。请下载包含安装程序和摘要的 `Xunshu-Win7-SP1-x64-preview`，中间制品 `win7-bin` 不含资源。不要在日常开发目录直接运行 prepare-win7.py，它会调整构建副本中的 Cargo.toml 和 Cargo.lock。运行器测试不替代 Windows 7 实机验证。

## R29 基线

使用 Rust 1.99.1 和本目录 Cargo.lock。首次离线构建前需在开发机准备好锁定依赖、对应平台工具链和资源。发布安装包及 SHA256SUMS 见 [R29 发布页](https://github.com/linsky-dev/Xunshu/releases/tag/v0.20.0-rc.1-r29)。

## Windows x64

在本目录使用 PowerShell 7、MinGW 和 Inno Setup。自定义工具链通过 XUNSHU_MINGW_BIN 指定。复用经校验的 R29 离线资源时，先将下载的 Windows 安装包放在仓库根的 dist/installer 下。先在独立输出目录完成编译与载荷核对。重建安装包要指定新输出目录，避免覆盖模板。

```powershell
./scripts/cargo-gnu.ps1 build --release --workspace --bins --locked --offline
./scripts/acceptance/package-verified.ps1 -CandidateRevision R29
iscc /O"..\dist\rebuilt" /DAppVersion=0.20.0-rc.1 /DCandidateRevision=R29 /DPayloadDir="$((Resolve-Path ..\dist\candidate-r29).Path)" scripts\xunshu-setup-r27.iss
```

## 统信 UOS R31

以下为 Linux Bash 命令，在本目录执行。使用 Python 3.11 以上、binutils、dpkg-deb。按架构提供兼容 GLIBC 2.28 的工具链及目标标准库。交叉编译时需为目标配置 Cargo linker、CC 和 AR。R31 的 x86_64 使用 Zig 0.15.2 的 x86_64-linux-gnu.2.28 目标，aarch64 使用原生 ARM64 运行器和固定镜像的 manylinux_2_28 工具链。保留 vendor/glutin-winit 的 ARM64 EGL 补丁。具体编译参数和资源校验见[工作流](../.github/workflows/uos.yml)。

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

R29 在统信 V20 专业版 1070 AMD64 默认策略下因缺少有效签名被拒绝。在放宽策略的测试虚拟机上已确认安装目录为 /opt/xunshu-test。升级前退出所有旧进程并备份完整数据目录。需要回退时退出新版、恢复上一版包和与其匹配的数据备份。请勿让两个版本同时写入一个索引。

历史构建脚本及旧版验证记录不作为本次发布依据。当前状态见 [验证说明](VALIDATION.md)。


## 送签与回签核验

[统信官方说明](https://faq.uniontech.com/desktop/app/133f) 区分本机使用和多机分发。仓库中的[申请函](docs/UOS_SIGNING_R31.md)是项目方准备的技术材料，送件人另行提供申请主体、授权证明和联系方式。工具不联网、不签发证书、不提交工单。

在仓库根目录，将发布页的两个原始 DEB 放入 `dist/installer`，使用 Python 3.7 或以上版本执行下列命令。脚本核对固定摘要、生成并复读 `dist/Xunshu-UOS-R31-signing-request.zip`。压缩包只包含两个 DEB、申请函和 SHA256SUMS。需要复核旧版时，给 prepare 附加 `--revision R29`。

```sh
python3 rust/scripts/uos-signing.py prepare
```

收到回签文件后，保留原包。在对应架构的统信系统上，分别将 ORIGINAL、SIGNED 和 RETURNED_SHA256 设为送签原件路径、回签包路径和从受理渠道独立取得的回签摘要，再运行以下命令。

```sh
python3 rust/scripts/uos-signing.py verify --original "$ORIGINAL" --signed "$SIGNED" --sha256 "$RETURNED_SHA256"
```

核验包括原件身份、回签摘要、系统 deepin-deb-verify 验签、包名、版本、架构和完整控制归档及数据归档的比对。任何变化（含时间戳、重新归档或 ELF 签名）都会暂停自动放行，需向签名方核实。通过后仍须在默认策略下分别验证图形安装、菜单启动、受信旧版升级、启动监听后检索和卸载。没有受信旧版时，升级项应标为待验。验证通过前不要覆盖现有发布包。

## GitHub Actions

进入 [统信 UOS 双架构打包与验收](https://github.com/linsky-dev/Xunshu/actions/workflows/uos.yml)，点击 Run workflow，分支选 main。工作流仅接受手动触发，只读仓库和构建制品。各模式使用独立的并发分组。

- `build` 在 AMD64 和 ARM64 原生运行器编译，核验资源与 GLIBC 要求，再做应用回归。各架构通过后上传一个包含 DEB 与 SHA256SUMS 的制品，保留 7 天。工作流不会自动发布或替换 Release。
- `artifact` 输入已成功的主分支 UOS 构建编号，在制品留存期内直接复测 R31 两个 DEB。与 build 模式一样，会从 R29 原索引复现旧配置错误，并检查新程序的窗口、检索及保存设置行为。
- `release-r29` 直接从 Release 下载两个已发布的 DEB，核对固定的摘要、版本、架构及 ELF 依赖，然后测试其中的程序。该模式不生成新包。

三种模式都会运行 scripts/verify-uos-office.py、crates/xs-ui/verify-xvfb.sh、scripts/verify-install.py 和 scripts/verify-uos-upgrade.py。最后一项从已校验的 Alpha 11 升级，检测监听回填、恢复旧数据回退及卸载保留数据。ARM64 还会验证关闭 GLX 时的 EGL 窗口启动。运行器使用 Linux，验收覆盖应用载荷与内置安装管理器。统信系统签名校验、菜单集成及系统级升级需另行验收。
