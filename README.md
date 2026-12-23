# 寻枢

寻枢是一款本地文件名与办公正文搜索工具。可查询文件、目录、压缩包成员及已收录的办公正文。OCR 需要在设置中启用。索引进度、读取权限、加密文件和格式支持会影响命中结果。

## 下载 0.20.0-rc.1 R29 候选版

| 平台 | 安装包 | 验证范围 |
| --- | --- | --- |
| Windows 64 位 | [下载 EXE](https://github.com/linsky-dev/Xunshu/releases/download/v0.20.0-rc.1-r29/Xunshu-Setup-0.20.0-rc.1-R29-win64.exe) | 已复核安装载荷 |
| 统信 UOS x86-64 | [下载 AMD64 DEB](https://github.com/linsky-dev/Xunshu/releases/download/v0.20.0-rc.1-r29/Xunshu-UOS-0.20.0-rc.1-R29-amd64.deb) | 统信 V20 1070 虚拟机通过应用测试，系统安装受签名限制 |
| 统信 UOS ARM64 | [下载 ARM64 DEB](https://github.com/linsky-dev/Xunshu/releases/download/v0.20.0-rc.1-r29/Xunshu-UOS-0.20.0-rc.1-R29-arm64.deb) | 原生 ARM64 Linux 已通过窗口、正文和 OCR 测试，待统信 ARM64 验证 |

[发布说明与 SHA-256](https://github.com/linsky-dev/Xunshu/releases/tag/v0.20.0-rc.1-r29) · [构建方法](rust/README.md) · [验证范围](rust/VALIDATION.md) · [许可证](rust/LICENSE)

**统信安装限制**　R29 的 DEB 尚无本次测试系统认可的数字签名。在统信 V20 专业版 1070 AMD64 虚拟机上，桌面安装器完成用户认证后明确拒绝安装。需要受信任签名的设备，请等待签名版本。SHA-256 仅用于核对文件内容。

2026-12-23 在隔离的 AMD64 虚拟机中临时放宽应用策略后，图形安装器完成全新安装、旧版覆盖升级和卸载。恢复默认策略后同一包仍被拒绝。请勿为部署寻枢降低办公终端的安全策略。多机使用需由统信受理签名。[统信说明](https://faq.uniontech.com/desktop/app/133f) · [送签申请函](rust/docs/UOS_SIGNING_R29.md) · [送签与回签核验](rust/README.md#送签与回签核验)

在统信终端执行 `dpkg --print-architecture`，选择与输出一致的安装包。本版沿用 `xunshu-test` 包名，安装会升级同名旧包。升级前请退出旧版并备份设置和数据。由 Alpha 11 升级后需启动监听才能自动补建新版正文库，回退时要同时恢复原数据备份。龙芯 LoongArch64 需要单独构建。

应用源码位于 `rust/crates`。早期版本的工程记录仅供追溯，当前版本以本页和对应标签为准。

[GitHub Actions 双架构打包与复验](https://github.com/linsky-dev/Xunshu/actions/workflows/uos.yml) 支持手动选择从源码生成 DEB，或对已发布的 R29 安装包跑同一套回归。
