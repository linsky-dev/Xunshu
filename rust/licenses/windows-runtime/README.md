# Windows 静态运行库版权与许可证

本目录随寻枢 Rust M1 `0.18.0-alpha.1` 的 Windows GNU 构建交付，保存本次使用的 MinGW-w64 与 GCC 目标运行库、启动文件和头文件的包级通知，以及其中引用的许可证全文。

应用交付范围是应用 EXE 与相关通知；不随应用捆绑 GCC/MinGW 编译器、binutils 工具、整个交叉工具链或 GNU 运行时 DLL。完整包级 copyright 可能还描述编译器、测试、文档或未链接的库；保留这些原文不表示这些组件都包含在应用中。本记录没有进行逐个目标文件的链接归属鉴定。

## 已验证的包来源

原始 `.deb` 来自 Debian 官方分发站。准备工具链时已验证 InRelease 签名、Packages 索引摘要和各包大小/SHA256；制作本目录时再次核对了下列原始包摘要，并从包 control 字段读取包名、版本及源包。每个包的确切下载 URL、摘要和 control 信息见 [sources.json](sources.json)。

| Debian 二进制包 | 确切版本 | Debian 源包 | 对应通知 |
|---|---|---|---|
| gcc-mingw-w64-base | 14.2.0-19+27+b1 | gcc-mingw-w64 (27) | gcc-mingw-w64-base-copyright.txt |
| gcc-mingw-w64-x86-64-posix | 14.2.0-19+27+b1 | gcc-mingw-w64 (27) | 原包文档目录链接至 gcc-mingw-w64-base |
| gcc-mingw-w64-x86-64-posix-runtime | 14.2.0-19+27+b1 | gcc-mingw-w64 (27) | 原包文档目录链接至 gcc-mingw-w64-base |
| mingw-w64-common | 12.0.0-5 | mingw-w64 | mingw-w64-common-copyright.txt |
| mingw-w64-x86-64-dev | 12.0.0-5 | mingw-w64 | mingw-w64-x86-64-dev-copyright.txt |

GCC 包内的 copyright 文件包含 `gcc-9-source` 等历史说明。这是上述已验证 14.2.0 包附带的原文，本目录没有自行替换版本号、年份或版权所有者。实际构建包版本以表格及原包 control 为准。两个 MinGW-w64 copyright 文件的字节内容相同，分别保留以对应两个包的原始路径。

## 文件清单与复制方式

| 文件 | 来源与处理 |
|---|---|
| [gcc-mingw-w64-base-copyright.txt](gcc-mingw-w64-base-copyright.txt) | 工具链 `usr/share/doc/gcc-mingw-w64-base/copyright`，完整逐字节复制 |
| [mingw-w64-common-copyright.txt](mingw-w64-common-copyright.txt) | 工具链 `usr/share/doc/mingw-w64-common/copyright`，完整逐字节复制；包含 CRT、头文件及 winpthreads 等部分的版权与条款 |
| [mingw-w64-x86-64-dev-copyright.txt](mingw-w64-x86-64-dev-copyright.txt) | 工具链 `usr/share/doc/mingw-w64-x86-64-dev/copyright`，完整逐字节复制 |
| [GCC-Runtime-Library-Exception-3.1.txt](GCC-Runtime-Library-Exception-3.1.txt) | 从上述 GCC copyright 原样提取完整 Exception 3.1 段，包含定义、附加许可和不削弱 GCC copyleft 三部分；原始字节范围记录在 sources.json |
| `common-licenses/*.txt` | 从构建环境 `/usr/share/common-licenses/` 逐字节复制被引用的公共许可证；源路径与解析后的实际文件记录在 sources.json |
| [sources.json](sources.json) | 包来源、版本、摘要、原路径、复制方式及 13 份通知/许可证文件的校验值 |
| [SHA256SUMS](SHA256SUMS) | 本目录文件摘要清单，供核对；不包含清单自身 |

公共许可证目录包含 `Artistic.txt`、`GFDL-1.2.txt`、`GPL.txt`、`GPL-2.txt`、`GPL-3.txt`、`LGPL.txt`、`LGPL-2.txt`、`LGPL-2.1.txt`、`LGPL-3.txt`。其中 `GPL` 原为指向 `GPL-3` 的链接，`LGPL` 原为指向 `LGPL-3` 的链接；这里解引用为普通文本文件。保留所有被包级通知引用的全文，避免引用路径在 Windows 交付物中失效。公共许可证来自受管构建镜像的现有文件；该镜像未提供可查询的 `base-files` 包记录，因此不推断其安装包版本。

## GCC Runtime Library Exception

GCC 包内的通知将 libgcc 等指定运行库列为 GPL 第 3 版或更高版本，并附 GCC Runtime Library Exception 3.1。完整 GPL 文本与完整 Exception 均在本目录，具体适用范围、定义和条件以这些原文为准。本记录不把“静态链接”简化为自动免除全部许可条件，也不把工具链整包的许可描述直接当作本项目的许可。

本目录是来源与通知记录，不是法律意见，也不作整体许可证兼容性或合规保证。

## 对应构建证据

最终构建使用 `-Ctarget-feature=+crt-static -Clink-arg=-static-libgcc`。最终两个 EXE 的直接导入表没有 `libwinpthread-1.dll`、`libgcc_s_seh-1.dll` 或 `libstdc++` DLL；仍使用 Windows 系统 DLL。直接导入表本身不能证明哪些静态库对象最终被链接，因此这里保守保留所用目标工具链的完整包级通知。

- [最终 EXE 摘要与直接 DLL 导入表](../../evidence/windows-binaries.json)
- [构建环境、工具版本与命令](../../evidence/windows-build-environment.json)
- [构建及验证说明](../../evidence/windows-build-notes.md)
- [工具链下载包来源与摘要](../../evidence/windows-toolchain-downloads.json)
- [Debian 签名验证日志](../../evidence/windows-debian-signature.log)

本目录不包含 Microsoft 系统 DLL，且不以交叉构建检查替代 Windows 实机验收。
