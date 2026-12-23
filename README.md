# 寻枢

寻枢是一款本地文件名与办公正文搜索工具。可查询文件、目录、压缩包成员及已收录的办公正文。OCR 需要在设置中启用。索引进度、读取权限、加密文件和格式支持会影响命中结果。

## 下载 0.20.0-rc.1 R29 候选版

| 平台 | 安装包 | 验证范围 |
| --- | --- | --- |
| Windows 64 位 | [下载 EXE](https://github.com/linsky-dev/Xunshu/releases/download/v0.20.0-rc.1-r29/Xunshu-Setup-0.20.0-rc.1-R29-win64.exe) | 已复核安装载荷 |
| 统信 UOS x86-64 | [下载 AMD64 DEB](https://github.com/linsky-dev/Xunshu/releases/download/v0.20.0-rc.1-r29/Xunshu-UOS-0.20.0-rc.1-R29-amd64.deb) | Debian 下通过原生窗口、正文与 OCR 测试，待统信实机验证 |
| 统信 UOS ARM64 | [下载 ARM64 DEB](https://github.com/linsky-dev/Xunshu/releases/download/v0.20.0-rc.1-r29/Xunshu-UOS-0.20.0-rc.1-R29-arm64.deb) | 仅完成架构、载荷与链接检查，启动和 OCR 待真机验证 |

[发布说明与 SHA-256](https://github.com/linsky-dev/Xunshu/releases/tag/v0.20.0-rc.1-r29) · [构建方法](rust/README.md) · [验证范围](rust/VALIDATION.md) · [许可证](rust/LICENSE)

在统信终端执行 `dpkg --print-architecture`，选择与输出一致的安装包。可用系统安装器打开文件。安装完成后从应用菜单启动“寻枢测试候选版”。本版沿用 `xunshu-test` 包名，安装会升级同名旧包。升级前请退出旧版并备份设置和数据。龙芯 LoongArch64 需要单独构建。

应用源码位于 `rust/crates`。早期版本的工程记录仅供追溯，当前版本以本页和对应标签为准。
