<p align="center">
  <img src="rust/assets/xunshu.png" width="80" height="80" alt="寻枢标志">
</p>

<h1 align="center">寻枢 · Xunshu</h1>

<p align="center"><strong>面向中文办公资料的本地文件与全文搜索工具</strong></p>

<p align="center">
  <a href="https://github.com/linsky-dev/Xunshu/releases/download/v0.20.0-rc.1-r30/Xunshu-Setup-0.20.0-rc.1-R30-win64.exe"><strong>下载 Windows 10 / 11 版</strong></a> ·
  <a href="#下载安装">Win7 预览版与统信 UOS</a> ·
  <a href="#快速开始">快速开始</a> ·
  <a href="rust/VALIDATION.md">验证记录</a> ·
  <a href="https://github.com/linsky-dev/Xunshu/issues">反馈问题</a>
</p>

**只记得一个人名、一句批复或一个项目名，也可以找到原文件。** 寻枢在电脑上建立索引，一次搜索就能查看文件名、办公文档正文和 ZIP 内的匹配结果。选中结果即可预览上下文，再决定是否打开原件。

### 文件名只写了“等同志”，怎么找到名单里的另一个人？

在下面这组示例资料里，搜索 `林知衡`，文件名命中 **0 项**，正文命中 **5 篇**。第一条就是《关于陈远等同志任职的通知》。右侧预览直接显示第 4 段，列表里还能看到 Excel 的 B2 单元格和 ZIP 里的分组安排。

![寻枢综合搜索实测。搜索林知衡，结果列表显示任职通知、工作进度表、压缩包内的分组安排、交接清单和会议纪要，右侧显示任职通知的命中段落。](rust/docs/xunshu-search.png)

<sub>R29 原生界面实拍 · 示例文件和人物均为虚构 · 图中耗时仅代表本次小样本查询</sub>

## 可以搜什么

| 手里的线索 | 在寻枢里怎么找 |
| --- | --- |
| 只记得文件名的一部分 | 输入中文、拼音首字母或文件名片段。用 `ext:pdf` 筛选 PDF，也可以按类型、大小或修改时间整理结果。 |
| 通知、合同或纪要中的一句话 | 搜索正文关键词，查看高亮段落。多个关键词可以要求出现在同一篇文档或同一段落中。 |
| Excel 台账里的项目或负责人 | 搜索单元格内容，从结果中查看工作表名称和单元格位置。 |
| 演示文稿里的一句话 | 检索已收录的幻灯片文字和演讲者备注。 |
| 打包归档的附件 | 查看 ZIP 内命中的文档及包内路径，无需先手动解压整个资料包。 |
| 扫描件或图片里的文字 | 启用离线 OCR，使用随包提供的 PP-OCRv5 模型识别图片和 PDF 扫描页。识别效果受原件清晰度、方向和版式影响。 |

**文件名和正文可以分别管理。** 文件名检索覆盖所选范围内已收录的各类文件。正文提取聚焦 Word、WPS、Excel、PowerPoint、PDF、OFD、TXT、CSV 等办公资料，默认不提取程序源代码正文。具体格式、读取权限和文件加密状态会影响收录。

## 快速开始

1. **选目录。** 首次打开时，可选择桌面、文档和下载等常用目录，也可指定工作文件夹或本地固定盘。建议先用一个熟悉的资料夹试搜。
2. **确认正文范围。** 保留默认的「跟随文件名范围」，后台会为支持的文档建立正文索引。需要搜索扫描件时，勾选「本地识别图片与 PDF 扫描页」。
3. **搜一条已知内容。** 在「综合搜索」输入一个只出现在正文里的词。选中结果查看摘要，按 `Space` 放大预览，或用「定位目录」回到原文件所在位置。

> **文件名能搜到，正文搜不到？** 两类索引的完成时间可能不同。先查看底部「覆盖明细」，再到「正文与公文」核对收录范围。如果 PDF 里的字无法选中，请检查是否启用了 OCR。加密、占用、读取失败或只收录了部分内容的文件可能漏检。

## 下载安装

请选择与操作系统匹配的 **64 位** 安装包。发布说明与 SHA-256 校验清单见 [Windows R30](https://github.com/linsky-dev/Xunshu/releases/tag/v0.20.0-rc.1-r30) 和 [统信 UOS R31](https://github.com/linsky-dev/Xunshu/releases/tag/v0.20.0-rc.1-r31)。

| 平台 | 安装包 | 使用前请注意 |
| --- | --- | --- |
| Windows 10 / 11 x64 | [下载标准版 EXE](https://github.com/linsky-dev/Xunshu/releases/download/v0.20.0-rc.1-r30/Xunshu-Setup-0.20.0-rc.1-R30-win64.exe) | 支持离线 OCR。遇到 OpenGL 初始化失败时会尝试软件渲染。 |
| Windows 7 SP1 x64 | [下载兼容预览版 EXE](https://github.com/linsky-dev/Xunshu/releases/download/v0.20.0-rc.1-r30/Xunshu-Setup-0.20.0-rc.1-R30-win7-x64.exe) | 文件名及常规办公正文检索。无 OCR 和语义检索，尚待原生 Win7 实机验证。 |
| 统信 UOS x86-64 | [下载 AMD64 DEB](https://github.com/linsky-dev/Xunshu/releases/download/v0.20.0-rc.1-r31/Xunshu-UOS-0.20.0-rc.1-R31-amd64.deb) | 仅供评估。待统信签名，需要受信签名的终端请等待回签。 |
| 统信 UOS ARM64 | [下载 ARM64 DEB](https://github.com/linsky-dev/Xunshu/releases/download/v0.20.0-rc.1-r31/Xunshu-UOS-0.20.0-rc.1-R31-arm64.deb) | 仅供评估。已在原生 ARM64 Linux 验证应用，尚未在统信 ARM64 上验证。 |

**Windows 升级提示**　如遇到“egui_glow requires opengl 2.0+”，请先从托盘退出旧版，再安装 R30 标准版。如 Win7 提示找不到 `GetSystemTimePreciseAsFileTime`，请选 Win7 SP1 x64 预览版。该版使用独立目录，需要重新选择收录范围。请勿自行替换系统 DLL。两个 EXE 暂无代码签名。[查看兼容性验证](rust/VALIDATION.md)

**统信升级提示**　启动时若出现“配置加载失败”并提到 `content_follows_roots`，请退出旧程序和监听进程，备份完整数据目录后覆盖安装 R31。可直接沿用旧目录和索引，无需删除配置。已经改用新版设置的用户也无需还原旧字段。[查看升级回归](https://github.com/linsky-dev/Xunshu/actions/runs/51363993937)

> **统信安装提示**　两份 DEB 均待受信任签名。需要签名的终端请等待签名版本，请勿降低办公终端安全策略。SHA-256 用于校验文件完整性，不能替代安装签名。[统信官方说明](https://faq.uniontech.com/desktop/app/133f)

<details>
<summary>统信架构选择、升级与回退</summary>

- 在终端执行 `dpkg --print-architecture`，按输出选择安装包。龙芯 LoongArch64 需要单独构建。
- R31 沿用 `xunshu-test` 包名，会升级同名旧包。升级前请退出程序并备份完整数据目录。由 Alpha 11 升级后，需启动监听服务才能自动补建新版正文库。回退时需同时恢复对应版本的数据备份。
- 旧版 R29 于 2026-12-23 在隔离的统信 AMD64 虚拟机中，临时放宽应用策略后完成安装、升级及卸载。恢复默认策略后原包仍被拒绝。[系统验收详情](rust/VALIDATION.md) · [送签材料](rust/docs/UOS_SIGNING_R31.md) · [回签核验](rust/README.md#送签与回签核验)

</details>

## 数据与隐私

文件索引、正文检索和 OCR 在本机完成，使用这些功能无需上传原文件。索引和搜索记录可能包含文件路径或正文片段，请像保护原件一样保护本地数据目录。提交问题时，请使用虚构样本复现，避免上传真实公文、个人信息或索引库。

## 开发与反馈

寻枢使用 Rust 开发，应用源码位于 [rust/crates](rust/crates)。项目采用 [MIT 许可证](rust/LICENSE)，随包模型及第三方组件遵循[各自的许可条款](rust/THIRD_PARTY.md)。

- [构建指南](rust/README.md) · [统信双架构打包与回归](https://github.com/linsky-dev/Xunshu/actions/workflows/uos.yml) · [验证范围与已知问题](rust/VALIDATION.md)
- [提交问题或建议](https://github.com/linsky-dev/Xunshu/issues/new)时，请附上系统版本、寻枢版本、文件类型、搜索词和预期结果。
